//! Download job: resolves a book's pages, fetches them in parallel and writes one PDF.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use serde_json::Value;

use crate::catalog::Textbook;
use crate::config;
use crate::i18n::Language;
use crate::pdf;

/// Upper bound used when a book's page count has to be probed.
const PAGE_PROBE_LIMIT: usize = 400;
/// Consecutive failed probes that prove the book has ended (the CDN answers 403 for both
/// "no such page" and rate limiting, so one failure is never enough).
const PROBE_MISSES_BEFORE_STOP: usize = 3;

/// Everything the job needs from the interface.
#[derive(Debug, Clone)]
pub struct GrabSettings {
    pub output_directory: PathBuf,
    pub threads: usize,
    pub skip_existing: bool,
    pub language: Language,
    /// Logged-in session token. With it the original, text-based PDF can be downloaded
    /// instead of stitching page images together.
    pub access_token: String,
    /// Try the original PDF first and fall back to images when it is unavailable.
    pub prefer_original_pdf: bool,
}

/// Progress messages the job sends back to the window.
#[derive(Debug, Clone)]
pub enum TaskEvent {
    Log(String),
    BookStarted {
        index: usize,
        total: usize,
        title: String,
    },
    PageProgress {
        done: usize,
        total: usize,
    },
    BookSkipped {
        title: String,
    },
    BookFinished {
        title: String,
        path: String,
        pages: usize,
        bytes: u64,
        /// True when the file is the platform's own PDF (real text layer), false when it
        /// was assembled from page images.
        original_pdf: bool,
    },
    BookFailed {
        title: String,
        error: String,
    },
    Finished {
        saved: usize,
        skipped: usize,
        failed: usize,
    },
}

/// Runs the whole batch. Owns its threads; returns when every book was handled.
pub fn run_grab_job(books: Vec<Textbook>, settings: GrabSettings, sender: Sender<TaskEvent>) {
    let language = settings.language;
    let client = match config::build_page_client() {
        Ok(client) => client,
        Err(error) => {
            let _ = sender.send(TaskEvent::Log(format!("HTTP client failed: {error}")));
            let _ = sender.send(TaskEvent::Finished {
                saved: 0,
                skipped: 0,
                failed: books.len(),
            });
            return;
        }
    };

    if let Err(error) = std::fs::create_dir_all(&settings.output_directory) {
        let _ = sender.send(TaskEvent::Log(format!(
            "{} {}",
            language.t("无法创建输出目录:", "cannot create output directory:"),
            error
        )));
    }

    let mut saved = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let total_books = books.len();

    for (index, book) in books.iter().enumerate() {
        let _ = sender.send(TaskEvent::BookStarted {
            index: index + 1,
            total: total_books,
            title: book.title.clone(),
        });

        let target = settings
            .output_directory
            .join(format!("{}.pdf", book.file_stem()));

        if settings.skip_existing && target.is_file() {
            skipped += 1;
            let _ = sender.send(TaskEvent::BookSkipped {
                title: book.title.clone(),
            });
            continue;
        }

        if book.image_base.is_none() {
            failed += 1;
            let _ = sender.send(TaskEvent::BookFailed {
                title: book.title.clone(),
                error: language
                    .t(
                        "目录条目没有页面坐标",
                        "catalog entry has no page coordinate",
                    )
                    .to_owned(),
            });
            continue;
        }

        match grab_one(&client, book, &target, &settings, &sender) {
            Ok(outcome) => {
                saved += 1;
                let _ = sender.send(TaskEvent::BookFinished {
                    title: book.title.clone(),
                    path: target.display().to_string(),
                    pages: outcome.pages,
                    bytes: outcome.bytes,
                    original_pdf: outcome.original_pdf,
                });
            }
            Err(error) => {
                failed += 1;
                let _ = sender.send(TaskEvent::BookFailed {
                    title: book.title.clone(),
                    error,
                });
            }
        }
    }

    let _ = sender.send(TaskEvent::Finished {
        saved,
        skipped,
        failed,
    });
}

/// Result of one book: how many pages landed in the file and where they came from.
struct GrabOutcome {
    pages: usize,
    bytes: u64,
    original_pdf: bool,
}

/// Downloads one book and writes its PDF.
///
/// When a login token is available we take the platform's own PDF first: it carries a real
/// text layer (selectable, searchable, crisp at any zoom) and is roughly a fifth of the
/// size. Stitching page images is the fallback for anonymous use.
fn grab_one(
    client: &reqwest::blocking::Client,
    book: &Textbook,
    target: &Path,
    settings: &GrabSettings,
    sender: &Sender<TaskEvent>,
) -> Result<GrabOutcome, String> {
    let language = settings.language;
    let metadata = fetch_metadata(client, book);

    if settings.prefer_original_pdf
        && !settings.access_token.trim().is_empty()
        && let Some(pdf_url) = metadata.pdf_url.as_deref()
    {
        match download_original_pdf(client, pdf_url, settings.access_token.trim()) {
            Ok(document) => {
                std::fs::write(target, &document).map_err(|error| error.to_string())?;
                return Ok(GrabOutcome {
                    pages: metadata.pages.unwrap_or(0),
                    bytes: document.len() as u64,
                    original_pdf: true,
                });
            }
            Err(reason) => {
                let _ = sender.send(TaskEvent::Log(format!(
                    "{} {reason}",
                    language.t(
                        "原版 PDF 获取失败,改用页图:",
                        "original PDF unavailable, falling back to page images:"
                    )
                )));
            }
        }
    }

    let page_count = match metadata.pages {
        Some(count) if count > 0 => count,
        _ => probe_page_count(client, book, sender),
    };

    if page_count == 0 {
        return Err(language
            .t("无法确定页数", "could not determine the page count")
            .to_owned());
    }

    let progress = AtomicUsize::new(0);
    let pages = download_pages(client, book, page_count, settings, &progress, sender);

    let pages: Vec<Vec<u8>> = pages.into_iter().flatten().collect();
    if pages.is_empty() {
        return Err(language
            .t("一页都没有下载成功", "no page could be downloaded")
            .to_owned());
    }

    let document = pdf::build_pdf(&pages);
    std::fs::write(target, &document).map_err(|error| error.to_string())?;
    Ok(GrabOutcome {
        pages: pages.len(),
        bytes: document.len() as u64,
        original_pdf: false,
    })
}

/// Metadata the download benefits from: the page count and the original PDF location.
#[derive(Debug, Default)]
struct BookMetadata {
    pages: Option<usize>,
    pdf_url: Option<String>,
}

fn fetch_metadata(client: &reqwest::blocking::Client, book: &Textbook) -> BookMetadata {
    let url = format!("{}/{}.json", config::BOOK_DETAILS_URL, book.id);
    let Some(document) = client
        .get(url)
        .header(reqwest::header::REFERER, config::PLATFORM_REFERER)
        .send()
        .ok()
        .and_then(|response| response.error_for_status().ok())
        .and_then(|response| response.json::<Value>().ok())
    else {
        return BookMetadata::default();
    };

    let Some(items) = document.get("ti_items").and_then(Value::as_array) else {
        return BookMetadata::default();
    };

    let pages = items
        .iter()
        .filter_map(|item| {
            item.get("custom_properties")?
                .get("requirements")?
                .as_array()
        })
        .flatten()
        .find(|requirement| requirement.get("name").and_then(Value::as_str) == Some("pagesize"))
        .and_then(|requirement| requirement.get("value"))
        .and_then(|value| {
            value
                .as_str()
                .and_then(|text| text.parse::<usize>().ok())
                .or_else(|| value.as_u64().map(|number| number as usize))
        });

    let pdf_url = items
        .iter()
        .filter(|item| {
            item.get("ti_file_flag").and_then(Value::as_str) == Some("source pdf")
                || item.get("ti_format").and_then(Value::as_str) == Some("pdf")
        })
        .filter_map(|item| item.get("ti_storages").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        .find(|url| url.ends_with(".pdf"))
        .map(str::to_owned);

    BookMetadata { pages, pdf_url }
}

/// Accepts a bare token, a full URL, a JSON blob or a cookie string and returns just the
/// token value.
fn normalize_token(raw: &str) -> String {
    let trimmed = raw.trim();

    // 1. JSON payloads: `{"access_token": "...", ...}` or a cookie holding one.
    if trimmed.contains("access_token")
        && let Some(value) = json_field(trimmed, "access_token")
    {
        return value;
    }

    // 2. URL query or form encoding.
    for marker in ["accessToken=", "access_token=", "\"access_token\":\""] {
        if let Some(index) = trimmed.find(marker) {
            let rest = &trimmed[index + marker.len()..];
            let value: String = rest
                .chars()
                .take_while(|character| !matches!(character, '&' | ';' | ' ' | '\n' | '"' | '}'))
                .collect();
            if !value.is_empty() {
                return value;
            }
        }
    }

    // 3. The platform stores some sessions as "<token>:<id>". Only split when the head
    //    cannot itself be JSON or a name=value pair.
    if !trimmed.contains('{')
        && let Some((head, _)) = trimmed.split_once(':')
        && head.len() > 24
        && !head.contains('=')
    {
        return head.to_owned();
    }

    trimmed.to_owned()
}

/// Pulls one string field out of a JSON document embedded anywhere in `text`.
fn json_field(text: &str, field: &str) -> Option<String> {
    let start = text.find('{')?;
    let document: Value = serde_json::from_str(&text[start..]).ok()?;
    find_field(&document, field)
}

/// Depth-first search for a string field, so nested payloads are handled too.
fn find_field(value: &Value, field: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(found)) = map.get(field) {
                return Some(found.clone());
            }
            map.values().find_map(|child| find_field(child, field))
        }
        Value::Array(items) => items.iter().find_map(|child| find_field(child, field)),
        _ => None,
    }
}

/// One way of presenting the session token to the private CDN:
/// the request URL, plus an optional header to send with it.
type AuthAttempt<'a> = (&'a str, &'a str, Option<(&'a str, String)>);

/// Fetches the platform's own PDF.
///
/// The private CDN does not document how it wants the session token, and the web viewer
/// uses both a query parameter and an `Authorization` header depending on the request.
/// Rather than guess, every plausible shape is tried once and the outcome is reported.
fn download_original_pdf(
    client: &reqwest::blocking::Client,
    pdf_url: &str,
    access_token: &str,
) -> Result<Vec<u8>, String> {
    let token = normalize_token(access_token);
    if token.is_empty() {
        return Err("empty access token".to_owned());
    }

    let mut report = Vec::new();

    for host in config::MIRROR_HOSTS {
        let base = pdf_url.replacen(config::MIRROR_HOSTS[0], host, 1);
        let separator = if base.contains('?') { '&' } else { '?' };
        let with_query = format!("{base}{separator}accessToken={token}");

        let attempts: [AuthAttempt<'_>; 4] = [
            ("query", with_query.as_str(), None),
            (
                "bearer",
                with_query.as_str(),
                Some(("Authorization", format!("Bearer {token}"))),
            ),
            (
                "auth",
                base.as_str(),
                Some(("Authorization", format!("Bearer {token}"))),
            ),
            ("nd", base.as_str(), Some(("X-ND-AUTH", token.clone()))),
        ];

        for (name, url, header) in attempts {
            let mut request = client
                .get(url)
                .header(reqwest::header::REFERER, config::PLATFORM_REFERER)
                .timeout(Duration::from_secs(300));
            if let Some((key, value)) = &header
                && let Ok(name) = reqwest::header::HeaderName::from_bytes(key.as_bytes())
                && let Ok(value) = reqwest::header::HeaderValue::from_str(value)
            {
                request = request.header(name, value);
            }

            match request.send() {
                Ok(response) if response.status().is_success() => {
                    let bytes = response.bytes().map_err(|error| error.to_string())?;
                    if bytes.starts_with(b"%PDF") {
                        return Ok(bytes.to_vec());
                    }
                    report.push(format!("{name}=not-a-pdf"));
                }
                Ok(response) => report.push(format!("{name}={}", response.status().as_u16())),
                Err(error) => report.push(format!("{name}={error}")),
            }
        }
    }

    Err(format!(
        "{} (token {} chars)",
        report.join(", "),
        token.len()
    ))
}

/// Walks the page sequence until the CDN stops answering.
fn probe_page_count(
    client: &reqwest::blocking::Client,
    book: &Textbook,
    sender: &Sender<TaskEvent>,
) -> usize {
    let mut misses = 0usize;
    let mut page = 1usize;

    while page <= PAGE_PROBE_LIMIT {
        if page_exists(client, book, page) {
            misses = 0;
            if page.is_multiple_of(20) {
                let _ = sender.send(TaskEvent::PageProgress {
                    done: page,
                    total: page,
                });
            }
            page += 1;
        } else {
            misses += 1;
            if misses >= PROBE_MISSES_BEFORE_STOP {
                break;
            }
            page += 1;
        }
    }

    page.saturating_sub(misses).saturating_sub(1)
}

/// Cheap existence check: ask for the first kilobyte only.
fn page_exists(client: &reqwest::blocking::Client, book: &Textbook, page: usize) -> bool {
    for mirror in 0..config::MIRROR_HOSTS.len() {
        let Some(url) = book.page_url(page, mirror) else {
            return false;
        };
        let response = client
            .get(url)
            .header(reqwest::header::REFERER, config::PLATFORM_REFERER)
            .header(reqwest::header::RANGE, "bytes=0-1023")
            .send();
        if let Ok(response) = response
            && response.status().is_success()
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    false
}

/// Fetches every page with a small worker pool, keeping the original order.
fn download_pages(
    client: &reqwest::blocking::Client,
    book: &Textbook,
    page_count: usize,
    settings: &GrabSettings,
    progress: &AtomicUsize,
    sender: &Sender<TaskEvent>,
) -> Vec<Option<Vec<u8>>> {
    let slots: Vec<Mutex<Option<Vec<u8>>>> = (0..page_count).map(|_| Mutex::new(None)).collect();
    let cursor = AtomicUsize::new(0);
    let workers = settings.threads.clamp(1, 16).min(page_count.max(1));

    let _ = sender.send(TaskEvent::PageProgress {
        done: 0,
        total: page_count,
    });

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = cursor.fetch_add(1, Ordering::SeqCst);
                    if index >= page_count {
                        break;
                    }

                    if let Some(bytes) = fetch_page(client, book, index + 1) {
                        *slots[index].lock().expect("page slot poisoned") = Some(bytes);
                    }

                    let done = progress.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = sender.send(TaskEvent::PageProgress {
                        done,
                        total: page_count,
                    });
                }
            });
        }
    });

    slots
        .into_iter()
        .map(|slot| slot.into_inner().ok().flatten())
        .collect()
}

/// Smoke test used by `TextbookGrab --selftest`: exercises the whole chain
/// (catalogue -> page count -> parallel page download -> PDF) without opening a window.
pub fn selftest() -> Result<String, String> {
    let client = config::build_page_client().map_err(|error| error.to_string())?;

    let catalog = crate::catalog::Catalog::load(
        &config::build_metadata_client().map_err(|error| error.to_string())?,
        true,
        |_| {},
    )
    .map_err(|error| format!("catalog: {error}"))?;

    // Prefer a known slim volume so the smoke test stays quick; fall back to whatever the
    // catalogue offers so the check keeps working if that title is ever removed.
    let book = catalog
        .books
        .iter()
        .find(|book| {
            book.image_base.is_some()
                && book.title.contains("2022年版")
                && book.title.contains("中国历史")
                && book.title.contains("八年级下册")
        })
        .or_else(|| catalog.books.iter().find(|book| book.image_base.is_some()))
        .ok_or_else(|| "no downloadable textbook in the catalog".to_owned())?;

    let output_directory = std::env::temp_dir().join("textbook-grab-selftest");
    std::fs::create_dir_all(&output_directory).map_err(|error| error.to_string())?;
    let target = output_directory.join(format!("{}.pdf", book.file_stem()));

    let settings = GrabSettings {
        output_directory,
        threads: 6,
        skip_existing: false,
        language: Language::Chinese,
        access_token: String::new(),
        prefer_original_pdf: false,
    };

    // The report channel is intentionally dropped: the selftest only needs the outcome.
    let (sender, _receiver) = std::sync::mpsc::channel();
    let started = std::time::Instant::now();
    let outcome = grab_one(&client, book, &target, &settings, &sender)?;

    Ok(format!(
        "catalog v{} ({} books) -> {} pages in {:?} -> {} ({} bytes, {})",
        catalog.version,
        catalog.books.len(),
        outcome.pages,
        started.elapsed(),
        target.display(),
        outcome.bytes,
        if outcome.original_pdf {
            "original PDF"
        } else {
            "assembled from page images"
        }
    ))
}

/// Downloads one page, rotating through the mirrors on failure.
fn fetch_page(client: &reqwest::blocking::Client, book: &Textbook, page: usize) -> Option<Vec<u8>> {
    for attempt in 0..(config::MIRROR_HOSTS.len() * 2) {
        let mirror = attempt % config::MIRROR_HOSTS.len();
        let url = book.page_url(page, mirror)?;

        let response = client
            .get(url)
            .header(reqwest::header::REFERER, config::PLATFORM_REFERER)
            .send();

        if let Ok(response) = response
            && response.status().is_success()
            && let Ok(bytes) = response.bytes()
            && bytes.starts_with(&[0xFF, 0xD8])
        {
            return Some(bytes.to_vec());
        }

        std::thread::sleep(Duration::from_millis(120 * (attempt as u64 + 1)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_extracted_from_a_pasted_url_or_cookie() {
        assert_eq!(
            normalize_token("https://r1-ndr-private/p.pdf?accessToken=abc.def&x=1"),
            "abc.def"
        );
        assert_eq!(normalize_token("   abc.def   "), "abc.def");
        assert_eq!(normalize_token("a=b; accessToken=zzz; c=d"), "zzz");
        assert_eq!(normalize_token(""), "");
    }

    #[test]
    fn token_is_extracted_from_json_and_session_cookie() {
        assert_eq!(
            normalize_token(r#"{"access_token":"tok123","refresh_token":"r"}"#),
            "tok123"
        );
        // Session cookies look like "<token>:<id>".
        assert_eq!(
            normalize_token("eyJhbGciOiJIUzI1NiJ9.payload.signature:abc123"),
            "eyJhbGciOiJIUzI1NiJ9.payload.signature"
        );
    }
}

//! Textbook catalogue: fetching, parsing, caching and the searchable book list.
//!
//! The platform publishes the catalogue as a small version document pointing at four
//! ~10 MB shards. Each shard entry describes one book, and the only usable image
//! coordinate lives in `custom_properties.preview` (a `SlideN -> url` map), so the
//! page-image prefix is recovered from any preview URL.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config;

/// Milestones reported while the catalogue is being prepared.
#[derive(Debug, Clone)]
pub enum CatalogStage {
    FetchingIndex,
    LoadedFromCache { books: usize },
    DownloadingShard { index: usize, total: usize },
}

#[derive(Debug, Deserialize)]
struct VersionDocument {
    module_version: u64,
    /// Comma separated shard URLs.
    urls: String,
}

#[derive(Debug, Deserialize)]
struct RawEntry {
    id: String,
    #[serde(default)]
    global_title: Option<LocalizedText>,
    #[serde(default)]
    tag_list: Vec<TagEntry>,
    #[serde(default)]
    provider_list: Vec<ProviderEntry>,
    #[serde(default)]
    custom_properties: Option<RawProperties>,
}

#[derive(Debug, Deserialize)]
struct LocalizedText {
    #[serde(rename = "zh-CN")]
    zh_cn: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TagEntry {
    tag_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProviderEntry {
    name: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RawProperties {
    /// `Slide1`, `Slide2`, ... mapped to page-image URLs.
    #[serde(default)]
    preview: HashMap<String, String>,
}

/// One downloadable textbook.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Textbook {
    pub id: String,
    pub title: String,
    pub stage: String,
    pub grade: String,
    pub subject: String,
    pub edition: String,
    pub volume: String,
    pub publisher: String,
    /// Page-image prefix without the trailing page number, e.g.
    /// `https://r1-ndr.ykt.cbern.com.cn/edu_product/esp/assets/<id>.t/zh-CN/<ts>/transcode/image`.
    pub image_base: Option<String>,
    /// How many page URLs the catalogue happens to expose. Not the page count.
    pub preview_pages: usize,
}

impl Textbook {
    /// URL of one-page image on the requested mirror.
    pub fn page_url(&self, page: usize, mirror: usize) -> Option<String> {
        let base = self.image_base.as_deref()?;
        let host = config::MIRROR_HOSTS.get(mirror % config::MIRROR_HOSTS.len())?;
        Some(format!("{}/{page}.jpg", retarget_mirror(base, host)))
    }

    /// Name used for the produced PDF.
    pub fn file_stem(&self) -> String {
        let cleaned: String = self
            .title
            .chars()
            .map(|character| match character {
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
                other => other,
            })
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            self.id.clone()
        } else {
            trimmed.to_owned()
        }
    }
}

/// The whole catalogue plus the module version it was read from.
#[derive(Debug, Clone)]
pub struct Catalog {
    pub version: u64,
    pub books: Vec<Textbook>,
}

impl Catalog {
    /// Loads the catalogue, reusing the on-disk cache unless a refresh is forced.
    pub fn load(
        client: &reqwest::blocking::Client,
        force_refresh: bool,
        mut on_stage: impl FnMut(CatalogStage),
    ) -> Result<Self, String> {
        on_stage(CatalogStage::FetchingIndex);
        let document: VersionDocument = client
            .get(config::CATALOG_VERSION_URL)
            .header(reqwest::header::REFERER, config::PLATFORM_REFERER)
            .send()
            .map_err(|error| format!("catalog index request failed: {error}"))?
            .error_for_status()
            .map_err(|error| format!("catalog index returned an error: {error}"))?
            .json()
            .map_err(|error| format!("catalog index is not valid JSON: {error}"))?;

        if !force_refresh && let Some(mut cached) = read_cache(document.module_version) {
            sort_books(&mut cached);
            on_stage(CatalogStage::LoadedFromCache {
                books: cached.len(),
            });
            return Ok(Self {
                version: document.module_version,
                books: cached,
            });
        }

        let shards: Vec<&str> = document
            .urls
            .split(',')
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .collect();
        let total_shards = shards.len();

        let mut books = Vec::new();
        for (index, url) in shards.iter().enumerate() {
            on_stage(CatalogStage::DownloadingShard {
                index: index + 1,
                total: total_shards,
            });
            let entries: Vec<RawEntry> = client
                .get(*url)
                .header(reqwest::header::REFERER, config::PLATFORM_REFERER)
                .send()
                .map_err(|error| format!("shard {url} request failed: {error}"))?
                .error_for_status()
                .map_err(|error| format!("shard {url} returned an error: {error}"))?
                .json()
                .map_err(|error| format!("shard {url} is not valid JSON: {error}"))?;

            books.extend(entries.into_iter().filter_map(Textbook::from_raw));
        }

        sort_books(&mut books);
        write_cache(document.module_version, &books);

        Ok(Self {
            version: document.module_version,
            books,
        })
    }
}

impl Textbook {
    fn from_raw(entry: RawEntry) -> Option<Self> {
        let title = entry
            .global_title
            .and_then(|title| title.zh_cn)
            .unwrap_or_default();
        if title.trim().is_empty() {
            return None;
        }

        let mut stage = String::new();
        let mut grade = String::new();
        let mut subject = String::new();
        let mut edition = String::new();
        let mut volume = String::new();

        for tag in &entry.tag_list {
            let Some(name) = tag.tag_name.as_deref().map(str::trim) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            if stage.is_empty() && is_stage(name) {
                stage = name.to_owned();
            } else if grade.is_empty() && is_grade(name) {
                grade = name.to_owned();
            } else if subject.is_empty() && is_subject(name) {
                subject = name.to_owned();
            } else if volume.is_empty() && is_volume(name) {
                volume = name.to_owned();
            } else if edition.is_empty() && is_edition(name) {
                edition = name.to_owned();
            }
        }

        let publisher = entry
            .provider_list
            .iter()
            .filter_map(|provider| provider.name.as_deref())
            .find(|name| !name.trim().is_empty())
            .unwrap_or_default()
            .to_owned();

        let preview = entry
            .custom_properties
            .map(|properties| properties.preview)
            .unwrap_or_default();

        let image_base = preview
            .values()
            .find_map(|url| {
                url.find("/transcode/image")
                    .map(|end| &url[..end + "/transcode/image".len()])
            })
            .map(|base| retarget_mirror(base, config::MIRROR_HOSTS[0]));

        Some(Self {
            id: entry.id,
            title: title.trim().to_owned(),
            stage,
            grade,
            subject,
            edition,
            volume,
            publisher,
            image_base,
            preview_pages: preview.len(),
        })
    }
}

/// Student books first, then by stage / subject / grade / volume. Sorting on rank
/// tables keeps 语文 before 数学 and 一年级 before 二年级, which plain string order
/// gets wrong for CJK.
fn sort_books(books: &mut Vec<Textbook>) {
    books.sort_by_key(|book| {
        (
            stage_rank(&book.stage),
            is_special_education(book),
            book.title.contains("教师用书"),
            subject_rank(&book.subject),
            grade_rank(&book.grade),
            book.volume.clone(),
            book.title.clone(),
        )
    });
    books.dedup_by(|left, right| left.id == right.id);
}

/// Special-education titles carry an ordinary stage tag like 小学, so they need their
/// own flag to stay out of the way of mainstream textbooks.
fn is_special_education(book: &Textbook) -> bool {
    const MARKERS: [&str; 5] = ["盲校", "聋校", "培智", "特殊教育", "供低视力"];
    MARKERS.iter().any(|marker| book.title.contains(marker)) || book.title.contains("供听力")
}

/// Position of a subject in the conventional teaching order; unknown subjects go last.
pub fn subject_rank(subject: &str) -> usize {
    SUBJECTS
        .iter()
        .position(|candidate| *candidate == subject)
        .unwrap_or(SUBJECTS.len())
}

/// Position of a grade in the conventional order; unknown grades go last.
pub fn grade_rank(grade: &str) -> usize {
    GRADES
        .iter()
        .position(|candidate| *candidate == grade)
        .unwrap_or(GRADES.len())
}

/// Rewrites the CDN host so every mirror name yields the same path.
fn retarget_mirror(base: &str, host: &str) -> String {
    let (scheme, rest) = match base.split_once("://") {
        Some(parts) => parts,
        None => return base.to_owned(),
    };
    let path = match rest.find('.') {
        Some(index) => &rest[index..],
        None => return base.to_owned(),
    };
    format!("{scheme}://{host}{path}")
}

const STAGES: [&str; 6] = ["小学", "初中", "高中", "特殊教育", "学前教育", "职业教育"];

/// Only real grade names belong here; 必修 / 全一册 are handled as volumes instead.
const GRADES: [&str; 12] = [
    "一年级",
    "二年级",
    "三年级",
    "四年级",
    "五年级",
    "六年级",
    "七年级",
    "八年级",
    "九年级",
    "高一",
    "高二",
    "高三",
];

/// Subjects in teaching order: the core subjects first, then the rest of the curriculum.
const SUBJECTS: [&str; 24] = [
    "语文",
    "数学",
    "英语",
    "道德与法治",
    "思想政治",
    "历史",
    "地理",
    "物理",
    "化学",
    "生物学",
    "生物",
    "科学",
    "信息科技",
    "信息技术",
    "通用技术",
    "体育与健康",
    "音乐",
    "美术",
    "艺术",
    "劳动",
    "书法",
    "心理健康",
    "日语",
    "俄语",
];

const VOLUMES: [&str; 4] = ["上册", "下册", "全一册", "上下册"];

fn is_stage(tag: &str) -> bool {
    STAGES.contains(&tag) || tag.starts_with("小学(") || tag.starts_with("初中(")
}

fn is_grade(tag: &str) -> bool {
    GRADES.contains(&tag) || tag.contains("年级")
}

fn is_subject(tag: &str) -> bool {
    SUBJECTS.contains(&tag)
}

fn is_volume(tag: &str) -> bool {
    VOLUMES.contains(&tag) || tag.ends_with("册")
}

/// Publisher editions all end in 版 (统编版, 人教版, 苏教版, ...).
fn is_edition(tag: &str) -> bool {
    tag.ends_with('版') && tag != "版本" && tag.chars().count() >= 3
}

pub fn stage_rank(stage: &str) -> usize {
    STAGES
        .iter()
        .position(|candidate| stage.starts_with(candidate))
        .unwrap_or(STAGES.len())
}

/// Publisher editions: the two national ones first, everything else by name.
pub fn edition_rank(edition: &str) -> usize {
    match edition {
        "统编版" => 0,
        "人教版" => 1,
        _ => 2,
    }
}

/// Volume order: 上册 before 下册, then the combined ones.
pub fn volume_rank(volume: &str) -> usize {
    VOLUMES
        .iter()
        .position(|candidate| *candidate == volume)
        .unwrap_or(VOLUMES.len())
}

fn cache_directory() -> PathBuf {
    std::env::temp_dir().join("textbook-grab")
}

fn cache_path(version: u64) -> PathBuf {
    cache_directory().join(format!("catalog-v2-{version}.json"))
}

fn read_cache(version: u64) -> Option<Vec<Textbook>> {
    let path = cache_path(version);
    let bytes = std::fs::read(path).ok()?;
    let books: Vec<Textbook> = serde_json::from_slice(&bytes).ok()?;
    if books.is_empty() { None } else { Some(books) }
}

fn write_cache(version: u64, books: &[Textbook]) {
    let directory = cache_directory();
    let _ = std::fs::create_dir_all(&directory);
    if let Ok(bytes) = serde_json::to_vec(books) {
        let _ = std::fs::write(cache_path(version), bytes);
    }
    // Old module versions are dead weight once a new snapshot is on disk.
    if let Ok(entries) = std::fs::read_dir(&directory) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("catalog-") && name != format!("catalog-v2-{version}.json") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Removes every cached snapshot, forcing the next load to hit the network.
pub fn clear_cache() {
    let directory = cache_directory();
    if let Ok(entries) = std::fs::read_dir(&directory) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Distinct values of one field for a filter combo box, ordered by `rank` so the dropdown
/// follows the curriculum order instead of Unicode order. Ties fall back to the name.
pub fn sorted_values(
    books: &[Textbook],
    select: impl Fn(&Textbook) -> &str,
    rank: impl Fn(&str) -> usize,
) -> Vec<String> {
    let mut values: Vec<String> = books
        .iter()
        .map(select)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    values.sort_by(|left, right| rank(left).cmp(&rank(right)).then_with(|| left.cmp(right)));
    values.dedup();
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_retarget_keeps_the_path() {
        let url =
            "https://r2-ndr.ykt.cbern.com.cn/edu_product/esp/assets/x.t/zh-CN/1/transcode/image";
        assert_eq!(
            retarget_mirror(url, "r3-ndr"),
            "https://r3-ndr.ykt.cbern.com.cn/edu_product/esp/assets/x.t/zh-CN/1/transcode/image"
        );
    }

    #[test]
    fn volume_is_not_mistaken_for_an_edition() {
        assert!(is_volume("上册"));
        assert!(!is_edition("上册"));
        assert!(is_edition("统编版"));
    }

    #[test]
    fn ranks_follow_the_conventional_teaching_order() {
        assert!(subject_rank("语文") < subject_rank("数学"));
        assert!(subject_rank("数学") < subject_rank("历史"));
        assert!(grade_rank("一年级") < grade_rank("二年级"));
        assert_eq!(
            subject_rank("舞蹈"),
            SUBJECTS.len(),
            "unknown subjects sort last"
        );
        assert_eq!(grade_rank(""), GRADES.len(), "missing grades sort last");
    }

    #[test]
    fn image_base_keeps_the_transcode_segment() {
        let mut preview = HashMap::new();
        preview.insert(
            "Slide1".to_owned(),
            "https://r2-ndr.ykt.cbern.com.cn/edu_product/esp/assets/abc.t/zh-CN/123/transcode/image/1.jpg"
                .to_owned(),
        );

        let entry = RawEntry {
            id: "abc".to_owned(),
            global_title: Some(LocalizedText {
                zh_cn: Some("测试教材".to_owned()),
            }),
            tag_list: vec![TagEntry {
                tag_name: Some("初中".to_owned()),
            }],
            provider_list: vec![ProviderEntry {
                name: Some("人民教育出版社".to_owned()),
            }],
            custom_properties: Some(RawProperties { preview }),
        };

        let book = Textbook::from_raw(entry).expect("entry should parse");
        assert_eq!(book.stage, "初中");
        assert_eq!(
            book.page_url(3, 1).as_deref(),
            Some(
                "https://r2-ndr.ykt.cbern.com.cn/edu_product/esp/assets/abc.t/zh-CN/123/transcode/image/3.jpg"
            )
        );
    }
}

#[cfg(test)]
mod ordering_tests {
    use super::*;

    /// Uses the real on-disk snapshot when it exists, so the dropdown order is checked
    /// against actual catalogue data rather than synthetic rows.
    fn cached_books() -> Option<Vec<Textbook>> {
        let directory = std::env::temp_dir().join("textbook-grab");
        let entries = std::fs::read_dir(directory).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("catalog-") {
                continue;
            }
            let bytes = std::fs::read(entry.path()).ok()?;
            if let Ok(books) = serde_json::from_slice::<Vec<Textbook>>(&bytes) {
                return Some(books);
            }
        }
        None
    }

    #[test]
    fn dropdowns_follow_curriculum_order_on_real_data() {
        let Some(books) = cached_books() else {
            return;
        };

        let stages = sorted_values(&books, |book| &book.stage, stage_rank);
        let grades = sorted_values(&books, |book| &book.grade, grade_rank);
        let subjects = sorted_values(&books, |book| &book.subject, subject_rank);

        println!("stages:   {:?}", &stages[..stages.len().min(6)]);
        println!("grades:   {:?}", &grades[..grades.len().min(10)]);
        println!("subjects: {:?}", &subjects[..subjects.len().min(12)]);

        assert_eq!(stages.first().map(String::as_str), Some("小学"));
        assert_eq!(grades.first().map(String::as_str), Some("一年级"));
        assert_eq!(subjects.first().map(String::as_str), Some("语文"));

        // Each list must be non-decreasing under its rank function.
        for window in stages.windows(2) {
            assert!(stage_rank(&window[0]) <= stage_rank(&window[1]));
        }
        for window in grades.windows(2) {
            assert!(grade_rank(&window[0]) <= grade_rank(&window[1]));
        }
        for window in subjects.windows(2) {
            assert!(subject_rank(&window[0]) <= subject_rank(&window[1]));
        }
    }
}

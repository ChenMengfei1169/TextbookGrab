//! The window: catalogue filters on top, the book list in the middle, the log at the bottom.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

use eframe::egui;

use crate::catalog::{self, Catalog, CatalogStage, Textbook};
use crate::fonts;
use crate::i18n::Language;
use crate::worker::{GrabSettings, TaskEvent, run_grab_job};

const MAX_LOG_LINES: usize = 2000;
/// Fixed width of the gray summary column, so rows line up instead of drifting.
const META_COLUMN: f32 = 330.0;
const BOOK_ROW_HEIGHT: f32 = 22.0;
const REPAINT_INTERVAL: Duration = Duration::from_millis(120);
/// Sentinel used by every filter combo box for "do not filter on this field".
const ANY: &str = "";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogLevel {
    Info,
    Success,
    Warning,
    Error,
}

impl LogLevel {
    fn color(self) -> egui::Color32 {
        match self {
            Self::Info => egui::Color32::from_rgb(198, 203, 214),
            Self::Success => egui::Color32::from_rgb(126, 211, 143),
            Self::Warning => egui::Color32::from_rgb(236, 191, 100),
            Self::Error => egui::Color32::from_rgb(240, 122, 122),
        }
    }
}

#[derive(Debug, Clone)]
struct LogLine {
    level: LogLevel,
    text: String,
}

/// Catalogue availability, kept language independent so labels re-render on switch.
#[derive(Debug, Clone)]
enum CatalogStatus {
    NotLoaded,
    Loading,
    Loaded { books: usize, version: u64 },
    Failed(String),
}

#[derive(Debug, Default)]
struct RunProgress {
    books_total: usize,
    books_done: usize,
    current_title: String,
    pages_done: usize,
    pages_total: usize,
}

/// Messages the catalogue thread sends back.
enum CatalogMessage {
    Stage(CatalogStage),
    Done(Result<Catalog, String>),
}

pub struct TextbookGrabApp {
    language: Language,

    books: Vec<Textbook>,
    catalog_status: CatalogStatus,
    catalog_receiver: Option<Receiver<CatalogMessage>>,

    search: String,
    stage_filter: String,
    grade_filter: String,
    subject_filter: String,
    edition_filter: String,
    volume_filter: String,
    downloadable_only: bool,
    selected: HashSet<String>,

    output_directory: PathBuf,
    threads: usize,
    skip_existing: bool,
    /// Session token that unlocks the platform's own text-based PDF.
    access_token: String,
    prefer_original_pdf: bool,
    /// Set once the token needs to be written to disk.
    token_dirty: bool,
    /// Whether the "how do I get a token" dialog is showing.
    token_help_open: bool,
    /// Set when a preference changed and needs writing to disk.
    settings_dirty: bool,

    log_lines: Vec<LogLine>,
    progress: RunProgress,
    download_receiver: Option<Receiver<TaskEvent>>,
    is_running: bool,
    /// The first frame kicks off a catalogue load, so the list is never empty on launch.
    startup_load_pending: bool,
}

impl TextbookGrabApp {
    pub fn new(creation_context: &eframe::CreationContext<'_>) -> Self {
        creation_context.egui_ctx.set_visuals(egui::Visuals::dark());
        fonts::install_chinese_font(&creation_context.egui_ctx);

        let default_output = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|home| home.join("Downloads").join("Textbooks"))
            .unwrap_or_else(|| PathBuf::from("Textbooks"));

        // Preferences restored from the last session: folder, thread count, toggles.
        let settings = crate::settings::Settings::load();
        let output_directory = settings
            .output_directory
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or(default_output);
        let threads = settings.threads.unwrap_or(6).clamp(1, 16);
        let skip_existing = settings.skip_existing.unwrap_or(true);
        let prefer_original_pdf = settings.prefer_original_pdf.unwrap_or(true);

        // A token saved earlier keeps the original-PDF channel working without any input.
        let access_token = load_saved_token();

        Self {
            language: Language::default(),
            books: Vec::new(),
            catalog_status: CatalogStatus::NotLoaded,
            catalog_receiver: None,
            search: String::new(),
            stage_filter: ANY.to_owned(),
            grade_filter: ANY.to_owned(),
            subject_filter: ANY.to_owned(),
            edition_filter: ANY.to_owned(),
            volume_filter: ANY.to_owned(),
            downloadable_only: true,
            selected: HashSet::new(),
            output_directory,
            threads,
            skip_existing,
            access_token,
            prefer_original_pdf,
            token_dirty: false,
            token_help_open: false,
            settings_dirty: false,
            log_lines: Vec::new(),
            progress: RunProgress::default(),
            download_receiver: None,
            is_running: false,
            startup_load_pending: true,
        }
    }

    fn push_log(&mut self, level: LogLevel, text: String) {
        self.log_lines.push(LogLine { level, text });
        if self.log_lines.len() > MAX_LOG_LINES {
            let overflow = self.log_lines.len() - MAX_LOG_LINES;
            self.log_lines.drain(..overflow);
        }
    }

    /// Applies the search box and every combo box. Returns indices into `books`.
    fn filtered_indices(&self) -> Vec<usize> {
        let needle = self.search.trim().to_lowercase();
        let language = self.language;

        self.books
            .iter()
            .enumerate()
            .filter(|(_, book)| {
                if self.downloadable_only && book.image_base.is_none() {
                    return false;
                }
                if !self.stage_filter.is_empty() && book.stage != self.stage_filter {
                    return false;
                }
                if !self.grade_filter.is_empty() && book.grade != self.grade_filter {
                    return false;
                }
                if !self.subject_filter.is_empty() && book.subject != self.subject_filter {
                    return false;
                }
                if !self.edition_filter.is_empty() && book.edition != self.edition_filter {
                    return false;
                }
                if !self.volume_filter.is_empty() && book.volume != self.volume_filter {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                let haystack = format!(
                    "{} {} {} {} {} {}",
                    book.title, book.subject, book.grade, book.edition, book.publisher, book.volume
                )
                .to_lowercase();
                let _ = language;
                haystack.contains(&needle)
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn refresh_catalog(&mut self, force: bool) {
        if self.catalog_receiver.is_some() {
            return;
        }

        self.catalog_status = CatalogStatus::Loading;
        let (sender, receiver) = mpsc::channel();
        self.catalog_receiver = Some(receiver);
        let language = self.language;
        let _ = language;

        thread::spawn(move || {
            let result = config_client().and_then(|client| {
                Catalog::load(&client, force, |stage| {
                    let _ = sender.send(CatalogMessage::Stage(stage));
                })
            });
            let _ = sender.send(CatalogMessage::Done(result));
        });
    }

    fn drain_catalog_events(&mut self) {
        let Some(receiver) = self.catalog_receiver.take() else {
            return;
        };

        loop {
            match receiver.try_recv() {
                Ok(CatalogMessage::Stage(stage)) => {
                    let line = match stage {
                        CatalogStage::FetchingIndex => self
                            .language
                            .t("正在读取教材目录索引…", "reading the catalog index…")
                            .to_owned(),
                        CatalogStage::LoadedFromCache { books } => {
                            format!(
                                "{} {books}",
                                self.language.t("使用本地缓存,共", "loaded from cache,")
                            )
                        }
                        CatalogStage::DownloadingShard { index, total } => format!(
                            "{}{index}/{total}",
                            self.language
                                .t("下载目录分片 ", "downloading catalog shard ")
                        ),
                    };
                    self.push_log(LogLevel::Info, line);
                }
                Ok(CatalogMessage::Done(Ok(catalog))) => {
                    self.books = catalog.books;
                    self.catalog_status = CatalogStatus::Loaded {
                        books: self.books.len(),
                        version: catalog.version,
                    };
                    // A refresh must not silently drop choices whose book still exists.
                    let known: HashSet<String> =
                        self.books.iter().map(|book| book.id.clone()).collect();
                    self.selected.retain(|id| known.contains(id));
                    let message = format!(
                        "{} {}",
                        self.language
                            .t("目录已就绪,教材数量:", "catalog ready, textbooks:"),
                        self.books.len()
                    );
                    self.push_log(LogLevel::Success, message);
                    return;
                }
                Ok(CatalogMessage::Done(Err(error))) => {
                    self.catalog_status = CatalogStatus::Failed(error.clone());
                    self.push_log(LogLevel::Error, error);
                    return;
                }
                Err(TryRecvError::Empty) => {
                    self.catalog_receiver = Some(receiver);
                    return;
                }
                Err(TryRecvError::Disconnected) => {
                    self.catalog_status = CatalogStatus::Failed(
                        self.language
                            .t("目录线程意外退出", "catalog thread stopped")
                            .to_owned(),
                    );
                    return;
                }
            }
        }
    }

    /// Writes the current preferences so the next launch opens with the same setup.
    fn save_settings(&mut self) {
        self.settings_dirty = false;
        crate::settings::Settings {
            output_directory: Some(self.output_directory.display().to_string()),
            threads: Some(self.threads),
            skip_existing: Some(self.skip_existing),
            prefer_original_pdf: Some(self.prefer_original_pdf),
        }
        .save();
    }

    /// Writes the token to disk so the next launch starts with the original-PDF channel on.
    fn save_token(&mut self) {
        if !self.token_dirty && self.access_token.is_empty() {
            return;
        }

        let Some(path) = crate::config::token_path() else {
            return;
        };
        if let Some(directory) = path.parent() {
            let _ = std::fs::create_dir_all(directory);
        }
        let _ = std::fs::write(&path, self.access_token.trim());
        self.token_dirty = false;
    }

    fn start_download(&mut self, books: Vec<Textbook>) {
        if self.is_running || books.is_empty() {
            return;
        }

        self.save_token();
        self.save_settings();

        self.progress = RunProgress {
            books_total: books.len(),
            ..RunProgress::default()
        };
        self.log_lines.clear();

        let (sender, receiver) = mpsc::channel();
        self.download_receiver = Some(receiver);
        self.is_running = true;

        let message = format!(
            "{} {}",
            self.language.t("开始下载,共", "starting,"),
            books.len()
        );
        self.push_log(LogLevel::Info, message);

        let settings = GrabSettings {
            output_directory: self.output_directory.clone(),
            threads: self.threads,
            skip_existing: self.skip_existing,
            language: self.language,
            access_token: self.access_token.clone(),
            prefer_original_pdf: self.prefer_original_pdf,
        };

        thread::spawn(move || run_grab_job(books, settings, sender));
    }

    fn drain_download_events(&mut self) {
        let Some(receiver) = self.download_receiver.take() else {
            return;
        };
        let mut finished = false;

        while let Ok(event) = receiver.try_recv() {
            match event {
                TaskEvent::Log(message) => self.push_log(LogLevel::Info, message),
                TaskEvent::BookStarted {
                    index,
                    total,
                    title,
                } => {
                    self.progress.current_title = title.clone();
                    self.progress.pages_done = 0;
                    self.progress.pages_total = 0;
                    self.push_log(LogLevel::Info, format!("[{index}/{total}] {title}"));
                }
                TaskEvent::PageProgress { done, total } => {
                    self.progress.pages_done = done;
                    self.progress.pages_total = total;
                }
                TaskEvent::BookSkipped { title } => {
                    self.progress.books_done += 1;
                    let message = format!(
                        "{} {title}",
                        self.language.t("已跳过(文件存在):", "skipped:")
                    );
                    self.push_log(LogLevel::Info, message);
                }
                TaskEvent::BookFinished {
                    title,
                    path,
                    pages,
                    bytes,
                    original_pdf,
                } => {
                    self.progress.books_done += 1;
                    let origin = if original_pdf {
                        self.language
                            .t("原版PDF·文字可选中", "original PDF, selectable text")
                    } else {
                        self.language
                            .t("页图合成·位图", "assembled from page images")
                    };
                    let message = format!(
                        "{} {pages}p {} · {origin} · {path}",
                        title,
                        format_bytes(bytes)
                    );
                    self.push_log(LogLevel::Success, message);
                }
                TaskEvent::BookFailed { title, error } => {
                    self.progress.books_done += 1;
                    self.push_log(LogLevel::Error, format!("{title} — {error}"));
                }
                TaskEvent::Finished {
                    saved,
                    skipped,
                    failed,
                } => {
                    finished = true;
                    let level = if failed == 0 {
                        LogLevel::Success
                    } else {
                        LogLevel::Warning
                    };
                    let message = format!(
                        "{}{saved}{}{skipped}{}{failed}",
                        self.language.t("完成:保存 ", "done: saved "),
                        self.language.t(",跳过 ", ", skipped "),
                        self.language.t(",失败 ", ", failed ")
                    );
                    self.push_log(level, message);
                }
            }
        }

        if finished {
            self.is_running = false;
        } else {
            self.download_receiver = Some(receiver);
        }
    }

    /// Floating help window: how to obtain the session token that unlocks the original PDF.
    fn draw_token_help(&mut self, ctx: &egui::Context) {
        if !self.token_help_open {
            return;
        }
        let language = self.language;
        let mut open = true;

        egui::Window::new(language.t("获取登录令牌", "Get an access token"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(620.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(language.t(
                    "拿到令牌后,程序会优先下载平台自带的原版 PDF:文字可选中、可搜索、可复制。不填也能下载,只是输出为页图拼接的位图 PDF。",
                    "With a token the app fetches the platform's own PDF, whose text is selectable and searchable. Without one it still works, but every page is a bitmap.",
                ));

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(language.t("第一步", "Step 1")).strong(),
                    );
                    ui.label(language.t("打开平台并登录", "sign in at the platform"));
                    if ui
                        .button(language.t("打开 basic.smartedu.cn", "open basic.smartedu.cn"))
                        .clicked()
                    {
                        open_in_browser(crate::config::PLATFORM_PAGE);
                    }
                });
                ui.label(language.t(
                    "在任意一本教材的详情页停住即可。",
                    "Any textbook detail page will do.",
                ));

                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{} {}",
                        language.t("第二步", "Step 2"),
                        language.t("在控制台执行以下代码", "run this in the browser console")
                    ))
                    .strong(),
                );
                ui.label(language.t(
                    "按 F12 打开开发者工具,切到 Console,粘贴执行。令牌会直接复制到剪贴板。",
                    "Press F12, open the Console, paste and run. The token goes straight to your clipboard.",
                ));

                let mut snippet = crate::snippets::TOKEN_COPY_JS.to_owned();
                ui.add(
                    egui::TextEdit::multiline(&mut snippet)
                        .font(egui::TextStyle::Monospace)
                        .desired_rows(6)
                        .desired_width(560.0),
                );
                if ui
                    .button(language.t("复制这段代码", "Copy this snippet"))
                    .clicked()
                {
                    ctx.copy_text(crate::snippets::TOKEN_COPY_JS.to_owned());
                }

                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{} {}",
                        language.t("第三步", "Step 3"),
                        language.t("粘回本程序", "paste it back")
                    ))
                    .strong(),
                );
                ui.label(language.t(
                    "关掉这个窗口,在主界面的「登录令牌」框里 Ctrl+V,再点一下别处让它失焦,令牌即保存。",
                    "Close this window, paste into the 「登录令牌」field and click elsewhere to save.",
                ));

                ui.add_space(10.0);
                ui.collapsing(
                    language.t("保存在哪、什么时候过期", "Where it is stored and when it expires"),
                    |ui| {
                        ui.label(language.t(
                            "令牌写入 %APPDATA%\\TextbookGrab\\token.txt,下次启动自动载入,之后不必再填。",
                            "The token is written to %APPDATA%\\TextbookGrab\\token.txt and reloaded on start.",
                        ));
                        ui.label(language.t(
                            "过期时下载日志会出现 HTTP 401,重新走一遍这个流程即可。输入框里粘整条链接、整段 Cookie 或 JSON 都能自动识别。",
                            "On expiry the log shows HTTP 401 — just repeat this flow. Full URLs, cookies and JSON are all accepted.",
                        ));
                    },
                );

                ui.collapsing(
                    language.t("返回 no token cookie 怎么办", "If it returns 'no token cookie'"),
                    |ui| {
                        ui.label(language.t(
                            "说明登录态不在这个 cookie 名下。执行下面这段,把返回的 JSON 反馈给开发者。",
                            "The session lives under another cookie. Run the snippet below and report the JSON.",
                        ));
                        let mut diagnostics = crate::snippets::TOKEN_DIAG_JS.to_owned();
                        ui.add(
                            egui::TextEdit::multiline(&mut diagnostics)
                                .font(egui::TextStyle::Monospace)
                                .desired_rows(8)
                                .desired_width(520.0),
                        );
                        if ui
                            .button(language.t("复制诊断代码", "Copy diagnostics"))
                            .clicked()
                        {
                            ctx.copy_text(crate::snippets::TOKEN_DIAG_JS.to_owned());
                        }
                    },
                );

                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(language.t("关闭", "Close")).clicked() {
                        self.token_help_open = false;
                    }
                });
            });

        if !open {
            self.token_help_open = false;
        }
    }

    fn draw_toolbar(&mut self, ui: &mut egui::Ui) {
        let language = self.language;

        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.catalog_receiver.is_none(),
                    egui::Button::new(language.t("刷新目录", "Refresh catalog")),
                )
                .clicked()
            {
                self.refresh_catalog(true);
            }
            if ui.button(language.t("清除缓存", "Clear cache")).clicked() {
                catalog::clear_cache();
                self.push_log(
                    LogLevel::Info,
                    language
                        .t("已清除本地目录缓存", "local catalog cache cleared")
                        .to_owned(),
                );
            }

            ui.separator();
            ui.label(language.t("搜索", "Search"));
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text(language.t("书名 / 学科 / 出版社", "title / subject / publisher"))
                    .desired_width(220.0),
            );

            ui.separator();
            ui.label(language.t("界面语言", "Language"));
            egui::ComboBox::from_id_salt("language_picker")
                .selected_text(self.language.native_name())
                .show_ui(ui, |ui| {
                    for candidate in Language::ALL {
                        ui.selectable_value(&mut self.language, candidate, candidate.native_name());
                    }
                });
        });

        ui.add_space(4.0);

        let stages = catalog::sorted_values(&self.books, |book| &book.stage, catalog::stage_rank);
        let grades = catalog::sorted_values(&self.books, |book| &book.grade, catalog::grade_rank);
        let subjects =
            catalog::sorted_values(&self.books, |book| &book.subject, catalog::subject_rank);
        let editions =
            catalog::sorted_values(&self.books, |book| &book.edition, catalog::edition_rank);
        let volumes =
            catalog::sorted_values(&self.books, |book| &book.volume, catalog::volume_rank);

        ui.horizontal_wrapped(|ui| {
            filter_combo(
                ui,
                "stage",
                language.t("学段", "Stage"),
                &stages,
                &mut self.stage_filter,
                language,
            );
            filter_combo(
                ui,
                "grade",
                language.t("年级", "Grade"),
                &grades,
                &mut self.grade_filter,
                language,
            );
            filter_combo(
                ui,
                "subject",
                language.t("学科", "Subject"),
                &subjects,
                &mut self.subject_filter,
                language,
            );
            filter_combo(
                ui,
                "edition",
                language.t("版本", "Edition"),
                &editions,
                &mut self.edition_filter,
                language,
            );
            filter_combo(
                ui,
                "volume",
                language.t("册次", "Volume"),
                &volumes,
                &mut self.volume_filter,
                language,
            );
            ui.checkbox(
                &mut self.downloadable_only,
                language.t("仅显示可下载", "downloadable only"),
            )
            .on_hover_text(language.t(
                "目录里没有页面坐标的条目无法下载",
                "entries without a page coordinate cannot be downloaded",
            ));
        });

        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            ui.label(language.t("输出目录", "Output folder"));
            let mut output_text = self.output_directory.display().to_string();
            let path_response =
                ui.add(egui::TextEdit::singleline(&mut output_text).desired_width(300.0));
            if path_response.changed() {
                self.output_directory = PathBuf::from(&output_text);
                self.settings_dirty = true;
            }
            // Persist once the user stops editing rather than on every keystroke.
            if path_response.lost_focus() {
                self.save_settings();
            }
            if ui.button(language.t("浏览", "Browse")).clicked()
                && let Some(directory) = rfd::FileDialog::new().pick_folder()
            {
                self.output_directory = directory;
                self.save_settings();
            }

            ui.separator();
            ui.label(language.t("并发线程", "Threads"));
            if ui
                .add(egui::DragValue::new(&mut self.threads).range(1..=16))
                .changed()
            {
                self.settings_dirty = true;
            }
            if ui
                .checkbox(
                    &mut self.skip_existing,
                    language.t("跳过已存在", "skip existing"),
                )
                .changed()
            {
                self.settings_dirty = true;
            }
        });

        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            if ui
                .checkbox(
                    &mut self.prefer_original_pdf,
                    language.t("优先原版 PDF(真实文字)", "prefer original PDF (real text)"),
                )
                .changed()
            {
                self.settings_dirty = true;
            }
            ui.separator();
            ui.label(language.t("登录令牌", "Access token"));
            let token_response = ui.add(
                egui::TextEdit::singleline(&mut self.access_token)
                    .password(true)
                    .hint_text(
                        language.t("只需粘贴一次,之后自动复用", "paste once, reused afterwards"),
                    )
                    .desired_width(260.0),
            );
            if token_response.changed() {
                self.token_dirty = true;
            }
            if token_response.lost_focus() {
                self.save_token();
            }
            if ui
                .add_enabled(
                    !self.access_token.is_empty(),
                    egui::Button::new(language.t("忘记", "forget")),
                )
                .clicked()
            {
                self.access_token.clear();
                self.token_dirty = false;
                forget_saved_token();
                self.push_log(
                    LogLevel::Info,
                    language
                        .t("已清除保存的令牌", "saved token cleared")
                        .to_owned(),
                );
            }
            if ui.button(language.t("怎么获取?", "how?")).clicked() {
                self.token_help_open = true;
            }
        });

        ui.add_space(4.0);

        let filtered = self.filtered_indices();
        let selected_books: Vec<Textbook> = self
            .books
            .iter()
            .filter(|book| self.selected.contains(&book.id))
            .cloned()
            .collect();
        let filtered_books: Vec<Textbook> = filtered
            .iter()
            .filter_map(|index| self.books.get(*index).cloned())
            .collect();

        ui.horizontal_wrapped(|ui| {
            let ready = !self.is_running && !selected_books.is_empty();
            if ui
                .add_enabled(
                    ready,
                    egui::Button::new(format!(
                        "{}({})",
                        language.t("下载选中", "Download selected"),
                        selected_books.len()
                    )),
                )
                .clicked()
            {
                self.start_download(selected_books.clone());
            }

            let all_ready = !self.is_running && !filtered_books.is_empty();
            if ui
                .add_enabled(
                    all_ready,
                    egui::Button::new(format!(
                        "{}({})",
                        language.t("下载当前筛选", "Download filtered"),
                        filtered_books.len()
                    )),
                )
                .clicked()
            {
                self.start_download(filtered_books.clone());
            }

            if self.is_running {
                ui.spinner();
                ui.label(language.t("处理中", "working"));
            }

            ui.separator();
            let status = match &self.catalog_status {
                CatalogStatus::NotLoaded => {
                    language.t("目录未加载", "catalog not loaded").to_owned()
                }
                CatalogStatus::Loading => {
                    language.t("正在加载目录…", "loading catalog…").to_owned()
                }
                CatalogStatus::Loaded { books, version } => format!(
                    "{} {books} · v{version}",
                    language.t("目录已加载,共", "catalog loaded:")
                ),
                CatalogStatus::Failed(cause) => {
                    format!("{} {cause}", language.t("目录加载失败:", "failed:"))
                }
            };
            ui.label(status);
        });

        ui.add_space(6.0);
    }

    fn draw_book_list(&mut self, ui: &mut egui::Ui) {
        let language = self.language;
        let indices = self.filtered_indices();

        // Selection is scoped to the current table: a book that the search box or a filter
        // pushed out of view is dropped from the selection, so the counter always matches
        // what the user can actually see ticked.
        {
            let Self {
                books, selected, ..
            } = self;
            let visible: HashSet<&str> = indices
                .iter()
                .filter_map(|index| books.get(*index))
                .map(|book| book.id.as_str())
                .collect();
            selected.retain(|id| visible.contains(id.as_str()));
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(language.t("教材列表", "Textbooks")).heading());
            ui.label(format!(
                "{} {} / {}",
                language.t("筛选结果", "shown"),
                indices.len(),
                self.books.len()
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button(language.t("清空选择", "Clear selection"))
                    .clicked()
                {
                    self.selected.clear();
                }
                if ui
                    .button(language.t("全选当前筛选", "Select all filtered"))
                    .clicked()
                {
                    for index in &indices {
                        if let Some(book) = self.books.get(*index) {
                            self.selected.insert(book.id.clone());
                        }
                    }
                }
            });
        });
        ui.separator();

        if indices.is_empty() {
            let hint = if self.books.is_empty() {
                language.t(
                    "还没有目录数据。点一下上方的「刷新目录」。",
                    "No catalog yet — press Refresh catalog above.",
                )
            } else {
                language.t(
                    "当前筛选下没有教材。",
                    "Nothing matches the current filters.",
                )
            };
            ui.label(hint);
            return;
        }

        let selected = &mut self.selected;
        let books = &self.books;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, BOOK_ROW_HEIGHT, indices.len(), |ui, range| {
                for row in range {
                    let Some(book) = indices.get(row).and_then(|index| books.get(*index)) else {
                        continue;
                    };

                    // Widget ids must follow the book, not the row position: with
                    // `show_rows` the same slot holds a different book after filtering or
                    // scrolling, and position-based ids make those rows share click state.
                    ui.push_id(&book.id, |ui| {
                        ui.horizontal(|ui| {
                            let mut is_selected = selected.contains(&book.id);
                            if ui.checkbox(&mut is_selected, "").changed() {
                                if is_selected {
                                    selected.insert(book.id.clone());
                                } else {
                                    selected.remove(&book.id);
                                }
                            }

                            let width = (ui.available_width() - META_COLUMN - 20.0).max(120.0);
                            ui.add_sized(
                                [width, BOOK_ROW_HEIGHT - 2.0],
                                egui::Label::new(egui::RichText::new(&book.title))
                                    .truncate()
                                    .selectable(false),
                            );

                            if book.image_base.is_none() {
                                ui.label(egui::RichText::new("⚠").color(LogLevel::Warning.color()));
                            }

                            ui.allocate_ui_with_layout(
                                [META_COLUMN, BOOK_ROW_HEIGHT - 2.0].into(),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(format_book_meta(book))
                                                .weak()
                                                .small(),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                },
                            );
                        });
                    });
                }
            });
    }

    fn draw_activity_panel(&mut self, ui: &mut egui::Ui) {
        let language = self.language;

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(language.t("运行日志", "Activity")).heading());
            if ui.button(language.t("清空", "Clear")).clicked() {
                self.log_lines.clear();
            }
            ui.separator();
            ui.label(format!(
                "{} {}/{}",
                language.t("教材进度", "books"),
                self.progress.books_done,
                self.progress.books_total
            ));
        });

        if self.progress.pages_total > 0 {
            let fraction = self.progress.pages_done as f32 / self.progress.pages_total as f32;
            ui.add(
                egui::ProgressBar::new(fraction)
                    .show_percentage()
                    .text(format!(
                        "{} {}/{}",
                        language.t("页", "pages"),
                        self.progress.pages_done,
                        self.progress.pages_total
                    )),
            );
            if !self.progress.current_title.is_empty() {
                ui.label(egui::RichText::new(&self.progress.current_title).weak());
            }
        }

        ui.separator();
        let log_lines = &self.log_lines;
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in log_lines {
                    ui.colored_label(line.level.color(), line.text.as_str());
                }
            });
    }
}

impl eframe::App for TextbookGrabApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.startup_load_pending {
            self.startup_load_pending = false;
            self.refresh_catalog(false);
        }

        self.drain_catalog_events();
        self.drain_download_events();

        if self.settings_dirty && ui.ctx().input(|input| input.pointer.any_released()) {
            self.save_settings();
        }

        if self.is_running || self.catalog_receiver.is_some() {
            ui.ctx().request_repaint_after(REPAINT_INTERVAL);
        }

        egui::Panel::top("toolbar_panel").show(ui, |ui| self.draw_toolbar(ui));
        egui::Panel::bottom("activity_panel")
            .resizable(true)
            .default_size(220.0)
            .show(ui, |ui| self.draw_activity_panel(ui));
        egui::CentralPanel::default().show(ui, |ui| self.draw_book_list(ui));

        self.draw_token_help(ui.ctx());
    }
}

/// One labeled combo box listing `ANY` plus every distinct value of a field.
fn filter_combo(
    ui: &mut egui::Ui,
    id: &str,
    label: &str,
    values: &[String],
    selected: &mut String,
    language: Language,
) {
    ui.label(label);
    let selected_text = if selected.is_empty() {
        language.t("全部", "Any").to_owned()
    } else {
        selected.clone()
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected_text)
        .width(96.0)
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, ANY.to_owned(), language.t("全部", "Any"));
            for value in values {
                ui.selectable_value(selected, value.clone(), value);
            }
        });
}

/// Builds the small gray summary shown at the right of every row.
fn format_book_meta(book: &Textbook) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !book.stage.is_empty() {
        parts.push(&book.stage);
    }
    if !book.grade.is_empty() {
        parts.push(&book.grade);
    }
    if !book.subject.is_empty() {
        parts.push(&book.subject);
    }
    if !book.volume.is_empty() {
        parts.push(&book.volume);
    }
    if !book.edition.is_empty() {
        parts.push(&book.edition);
    }
    let mut meta = parts.join(" · ");
    if !book.publisher.is_empty() {
        if !meta.is_empty() {
            meta.push_str(" · ");
        }
        meta.push_str(&book.publisher);
    }
    meta
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];

    let mut value = bytes as f64;
    let mut unit_index = 0;
    while value >= 1024.0 && unit_index < UNITS.len() - 1 {
        value /= 1024.0;
        unit_index += 1;
    }

    if unit_index == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit_index])
    }
}

fn config_client() -> Result<reqwest::blocking::Client, String> {
    crate::config::build_metadata_client().map_err(|error| error.to_string())
}

/// Reads the token remembered from a previous run.
fn load_saved_token() -> String {
    crate::config::token_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|token| token.trim().to_owned())
        .unwrap_or_default()
}

/// Deletes the remembered token.
fn forget_saved_token() {
    if let Some(path) = crate::config::token_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Opens a URL in the user's default browser.
fn open_in_browser(url: &str) {
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

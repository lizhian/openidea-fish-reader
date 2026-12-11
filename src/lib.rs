mod book;
mod protocol;

use base64::{Engine, engine::general_purpose::STANDARD};
use book::{Book, BookError, chars_per_page, validate_name, validate_size};
use openidea_plugin::{
    Context, Error, Event, EventKind, FileDialog, FileFilter, Invocation, LogLevel,
    NotificationLevel, Plugin, StatusItem, StatusMenuEntry, host, register_plugin,
    views::{Body, View, ViewEvent, Viewport, Views},
};
use protocol::{
    BLANK_ZONE_TEXT, ChapterDto, DEFAULT_CHAPTER_PAGE_SIZE, DEFAULT_OVERLAY_COLOR,
    DEFAULT_OVERLAY_OPACITY, DEFAULT_WELCOME_TEXT, DIALOG_ID, DOUBLE_CLICK_WINDOW_MS,
    MAX_BOOK_BYTES, MAX_CHAPTER_PAGE_BYTES, MAX_CHAPTER_PAGE_SIZE, MAX_OVERLAY_OPACITY,
    MAX_RECENT_BOOKS, MAX_STATUS_BYTES, MIN_OVERLAY_OPACITY, OVERLAY_CONTEXT_KEY, OVERLAY_ID,
    OverlayToPlugin, PluginToOverlay, PluginToWeb, STATUS_CONTENT_ID, STATUS_NEXT_ID,
    STATUS_PREV_ID, STATUS_PROGRESS_ID, WebToPlugin,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const STATE_KEY: &str = "reader-state";
const CONTENT_CLICK_TIMER_ID: &str = "content-click-flip";
const READING_STATUS_IDS: [&str; 3] = [STATUS_PREV_ID, STATUS_CONTENT_ID, STATUS_NEXT_ID];

#[derive(Clone, Serialize, Deserialize)]
enum BookSource {
    DiskPath(String),
    Imported {
        name: String,
        path: String,
        #[serde(default)]
        hash: Option<u64>,
    },
}

impl BookSource {
    fn name(&self) -> &str {
        match self {
            Self::DiskPath(path) => path.rsplit(['/', '\\']).next().unwrap_or(path),
            Self::Imported { name, .. } => name,
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::DiskPath(path) | Self::Imported { path, .. } => path,
        }
    }

    fn book_id(&self) -> String {
        match self {
            Self::DiskPath(path) => {
                let path = Path::new(path).components().collect::<PathBuf>();
                format!("disk:{}", path.display())
            }
            Self::Imported {
                hash: Some(hash), ..
            } => format!("imported:{hash:016x}"),
            Self::Imported {
                name, hash: None, ..
            } => format!("import:{name}"),
        }
    }
}

fn content_hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn json_prefix(text: &str, byte_budget: usize) -> (&str, usize) {
    let mut bytes = 0;
    for (index, ch) in text.char_indices() {
        let width = match ch {
            '"' | '\\' | '\u{8}' | '\t' | '\n' | '\u{c}' | '\r' => 2,
            '\u{0}'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if bytes + width > byte_budget {
            return (&text[..index], bytes);
        }
        bytes += width;
    }
    (text, bytes)
}

fn sanitize_menu_label(prefix: &str, name: &str) -> String {
    let name: String = name
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let name = name.trim();
    let label = format!(
        "{prefix}{}",
        if name.is_empty() { "book.txt" } else { name }
    );
    let label = label[..label.floor_char_boundary(256)].trim_end();
    if label.is_empty() { "book.txt" } else { label }.into()
}

#[derive(Clone, Serialize, Deserialize)]
struct RecentBook {
    source: BookSource,
    #[serde(default)]
    total_chars: usize,
    #[serde(default)]
    offset: usize,
}

impl RecentBook {
    fn progress(&self) -> f64 {
        100.0 * self.offset.min(self.total_chars) as f64 / self.total_chars.max(1) as f64
    }
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct SavedState {
    source: Option<BookSource>,
    positions: HashMap<String, usize>,
    visible: bool,
    #[serde(default)]
    recent: Vec<RecentBook>,
}

impl Default for SavedState {
    fn default() -> Self {
        Self {
            source: None,
            positions: HashMap::new(),
            visible: true,
            recent: Vec::new(),
        }
    }
}

struct PendingClick {
    at: Instant,
    flip_next: bool,
    timer_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DisplayArea {
    #[default]
    StatusBar,
    TopOverlay,
    BottomOverlay,
}

impl DisplayArea {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("top-overlay") => Self::TopOverlay,
            Some("bottom-overlay") => Self::BottomOverlay,
            _ => Self::StatusBar,
        }
    }

    fn is_overlay(self) -> bool {
        self != Self::StatusBar
    }

    fn overlay_anchor(self) -> &'static str {
        match self {
            Self::BottomOverlay => "bottom-center",
            _ => "top-center",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct DisplayConfig {
    area: DisplayArea,
    color: String,
    opacity: f64,
}

fn read_display_config() -> DisplayConfig {
    let area = DisplayArea::parse(host::setting_string("displayArea").as_deref());
    let color = host::setting_string("overlayColor")
        .filter(|s| {
            s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
        })
        .unwrap_or_else(|| DEFAULT_OVERLAY_COLOR.into());
    let opacity = host::setting("overlayOpacity")
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .map_or(DEFAULT_OVERLAY_OPACITY, |value| {
            value.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY)
        });
    DisplayConfig {
        area,
        color,
        opacity,
    }
}

fn hidden_window_item() -> StatusItem {
    StatusItem {
        text: String::new(),
        tooltip: None,
        command: None,
    }
}

fn set_overlay_context(area: DisplayArea) {
    if let Err(error) = host::set_context(OVERLAY_CONTEXT_KEY, area.is_overlay()) {
        host::log(
            LogLevel::Warn,
            &format!("Could not set Fish Reader overlay context: {error}"),
        );
    }
}

struct FishReader {
    saved: SavedState,
    book: Option<Book>,
    error: Option<Error>,
    offset: usize,
    max_chars: usize,
    encoding: String,
    chapter_pattern: String,
    welcome_text: String,
    state_revision: u64,
    pending_content_click: Option<PendingClick>,
    click_timer_seq: u64,
    book_revision: u64,
    initial_tab: Option<&'static str>,
}

impl Default for FishReader {
    fn default() -> Self {
        Self {
            saved: SavedState::default(),
            book: None,
            error: None,
            offset: 0,
            max_chars: 30,
            encoding: String::new(),
            chapter_pattern: String::new(),
            welcome_text: DEFAULT_WELCOME_TEXT.into(),
            state_revision: 1,
            pending_content_click: None,
            click_timer_seq: 0,
            book_revision: 0,
            initial_tab: None,
        }
    }
}

impl FishReader {
    fn save(&self) {
        let result = serde_json::to_string(&self.saved)
            .map_err(|error| Error::Failed(error.to_string()))
            .and_then(|state| host::storage::set(STATE_KEY, &state));
        if let Err(error) = result {
            host::log(
                LogLevel::Warn,
                &format!("Could not save Fish Reader state: {error}"),
            );
        }
    }

    fn read_settings(&mut self) {
        let welcome_text = host::setting_string("welcomeText").unwrap_or_default();
        let welcome_text = welcome_text.trim();
        self.welcome_text = if welcome_text.is_empty() {
            DEFAULT_WELCOME_TEXT.into()
        } else {
            welcome_text[..welcome_text.floor_char_boundary(MAX_STATUS_BYTES)].into()
        };
        let encoding = host::setting_string("encoding").unwrap_or_else(|| "auto".into());
        let chapter_pattern = host::setting_string("chapterPattern").unwrap_or_default();
        self.max_chars = chars_per_page(
            host::setting("charsPerPage")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
        );

        let reload = self.encoding != encoding
            || self.chapter_pattern != chapter_pattern
            || (self.book.is_none() && self.saved.source.is_some());
        self.encoding = encoding;
        self.chapter_pattern = chapter_pattern;

        if reload {
            self.reload_book();
        }
    }

    fn reload_book(&mut self) {
        self.cancel_pending_click();
        self.book = None;
        self.error = None;
        self.offset = 0;
        self.book_revision = self.book_revision.wrapping_add(1);
        let Some(source) = &self.saved.source else {
            return;
        };
        match self.read_book(source) {
            Ok((book, bytes)) => self.set_book(source.clone(), book, &bytes),
            Err(error) => self.error = Some(error),
        }
    }

    fn read_book(&self, source: &BookSource) -> Result<(Book, Vec<u8>), Error> {
        validate_name(source.name())
            .map_err(book_error)
            .and_then(|()| host::fs::read_bytes(source.path()))
            .and_then(|bytes| self.load(source.name(), &bytes).map(|book| (book, bytes)))
    }

    fn load(&self, name: &str, bytes: &[u8]) -> Result<Book, Error> {
        Book::load(name, bytes, &self.encoding, &self.chapter_pattern).map_err(book_error)
    }

    fn set_book(&mut self, mut source: BookSource, book: Book, bytes: &[u8]) {
        if let BookSource::Imported {
            name,
            hash: hash @ None,
            ..
        } = &mut source
        {
            let old_key = format!("import:{name}");
            *hash = Some(content_hash(bytes));
            if let Some(offset) = self.saved.positions.remove(&old_key) {
                self.saved
                    .positions
                    .entry(source.book_id())
                    .or_insert(offset);
            }
            for entry in &mut self.saved.recent {
                if entry.source.book_id() == old_key {
                    entry.source = source.clone();
                }
            }
        }
        let book_id = source.book_id();
        let offset =
            self.saved
                .positions
                .get(&book_id)
                .or_else(|| {
                    if let BookSource::DiskPath(path) = &source {
                        self.saved.positions.get(&format!("disk:{path}"))
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    self.saved.recent.iter().find_map(|entry| {
                        (entry.source.book_id() == book_id).then_some(&entry.offset)
                    })
                })
                .copied()
                .unwrap_or(0);
        self.saved.source = Some(source);
        self.offset = offset.min(book.total_chars.saturating_sub(1));
        self.book = Some(book);
        self.book_revision = self.book_revision.wrapping_add(1);
        self.error = None;
        self.record_recent();
        self.save();
    }

    fn active_book_id(&self) -> Option<String> {
        self.book
            .as_ref()
            .and(self.saved.source.as_ref())
            .map(|source| format!("{}#{}", source.book_id(), self.book_revision))
    }

    fn set_offset(&mut self, offset: usize) {
        self.offset = offset;
        if let Some(source) = &self.saved.source {
            self.saved.positions.insert(source.book_id(), offset);
        }
        self.record_recent();
        self.save();
    }

    fn record_recent(&mut self) {
        if let (Some(source), Some(book)) = (&self.saved.source, &self.book) {
            let book_id = source.book_id();
            self.saved
                .recent
                .retain(|entry| entry.source.book_id() != book_id);
            self.saved.recent.insert(
                0,
                RecentBook {
                    source: source.clone(),
                    total_chars: book.total_chars,
                    offset: self.offset,
                },
            );
            self.saved.recent.truncate(MAX_RECENT_BOOKS);
        }
    }

    fn cancel_pending_click(&mut self) {
        if let Some(id) = self
            .pending_content_click
            .take()
            .and_then(|pending| pending.timer_id)
        {
            host::cancel_schedule(&id);
        }
    }

    fn page(&mut self, forward: bool) -> Result<(), Error> {
        self.cancel_pending_click();
        if !self.saved.visible {
            return Ok(());
        }
        let Some(book) = self.readable_book() else {
            return self.open_dialog("chapters");
        };
        let offset = if forward {
            book.next_offset(self.offset, self.max_chars)
        } else {
            book.prev_offset(self.offset, self.max_chars)
        };
        if offset != self.offset {
            self.set_offset(offset);
            self.refresh_status(true);
            self.update_dialog();
        }
        Ok(())
    }

    fn handle_content_click_at(&mut self, now: Instant) -> Result<(), Error> {
        if self.readable_book().is_none() {
            self.cancel_pending_click();
            return self.open_dialog("chapters");
        }
        if let Some(prev) = self.pending_content_click.take() {
            if let Some(id) = prev.timer_id {
                host::cancel_schedule(&id);
            }
            if now.saturating_duration_since(prev.at)
                <= Duration::from_millis(DOUBLE_CLICK_WINDOW_MS)
            {
                self.toggle_visible();
                return Ok(());
            }
            if prev.flip_next && self.saved.visible {
                self.page(true)?;
            }
        }
        let timer_id = if self.saved.visible {
            self.click_timer_seq = self.click_timer_seq.wrapping_add(1);
            let id = format!("{CONTENT_CLICK_TIMER_ID}-{}", self.click_timer_seq);
            if host::schedule(&id, DOUBLE_CLICK_WINDOW_MS as u32).is_err() {
                return self.page(true);
            }
            Some(id)
        } else {
            None
        };
        self.pending_content_click = Some(PendingClick {
            at: now,
            flip_next: self.saved.visible,
            timer_id,
        });
        Ok(())
    }

    fn readable_book(&self) -> Option<&Book> {
        self.book.as_ref().filter(|book| book.total_chars > 0)
    }

    fn toggle_visible(&mut self) {
        self.cancel_pending_click();
        self.saved.visible = !self.saved.visible;
        self.save();
        self.refresh_status(true);
    }

    fn bump_state_revision(&mut self) {
        self.state_revision = self.state_revision.saturating_add(1);
    }

    fn refresh_status(&mut self, windowed: bool) {
        self.bump_state_revision();
        let display = read_display_config();
        if self.refresh_display(&display, windowed) && display.area.is_overlay() {
            self.update_overlay(&display);
        }
    }

    fn refresh_display(&mut self, display: &DisplayConfig, windowed: bool) -> bool {
        let windowed = windowed
            && match self.apply_window_status(display.area) {
                Ok(()) => true,
                // Only a windowless invocation lacks a window; fall back to global items only.
                Err(Error::Invalid(message)) if message == "requires an invoking window" => false,
                Err(error) => {
                    host::log(
                        LogLevel::Warn,
                        &format!("Could not set Fish Reader window status: {error}"),
                    );
                    true
                }
            };
        set_overlay_context(display.area);
        // Always keep the shared global reading and progress items up to date so any status-bar
        // window inherits Welcome Mode and page turns immediately; overlay windows hide reading
        // items through empty window overrides.
        self.refresh_global_status();
        windowed
    }

    fn apply_window_status(&self, area: DisplayArea) -> Result<(), Error> {
        if area.is_overlay() {
            let hidden = hidden_window_item();
            for id in READING_STATUS_IDS {
                host::set_window_status_item(id, &hidden)?;
            }
            let _ = host::remove_window_status_item(STATUS_PROGRESS_ID);
        } else {
            for id in READING_STATUS_IDS.into_iter().chain([STATUS_PROGRESS_ID]) {
                host::remove_window_status_item(id)?;
            }
        }
        Ok(())
    }

    fn refresh_global_status(&self) {
        for (id, item) in self.reading_status_items() {
            match item {
                Some(item) => host::set_status_item(id, &item),
                None => host::remove_status_item(id),
            }
        }
        self.refresh_global_progress();
    }

    fn reading_status_items(&self) -> [(&'static str, Option<StatusItem>); 3] {
        let book = self.readable_book().filter(|_| self.saved.visible);
        let zone = |command: &str| {
            book.map(|_| StatusItem {
                text: BLANK_ZONE_TEXT.into(),
                tooltip: None,
                command: Some(command.into()),
            })
        };
        let content = StatusItem {
            text: book
                .map_or(self.welcome_text.as_str(), |book| {
                    book.page_at(self.offset, self.max_chars)
                })
                .into(),
            tooltip: None,
            command: Some("content-click".into()),
        };
        [
            (STATUS_PREV_ID, zone("prev-page")),
            (STATUS_CONTENT_ID, Some(content)),
            (STATUS_NEXT_ID, zone("next-page")),
        ]
    }

    fn progress_status(&self) -> Option<(StatusItem, Vec<StatusMenuEntry>)> {
        let book = self.readable_book();
        if !self.saved.visible && book.is_some() {
            return None;
        }

        let zh = chinese_locale();
        let menu_hint = tr(zh, "Fish Reader menu", "摸鱼阅读菜单");
        let progress = StatusItem {
            text: book.map_or_else(
                || tr(zh, "Open TXT", "选择 TXT").into(),
                |book| format!("{:.1}%", book.progress_at(self.offset)),
            ),
            tooltip: Some(if book.is_some() {
                menu_hint.into()
            } else {
                self.error_message(zh).unwrap_or_else(|| menu_hint.into())
            }),
            command: Some("open-chapters".into()),
        };
        let active_id = self
            .book
            .as_ref()
            .and(self.saved.source.as_ref())
            .map(BookSource::book_id);
        let mut menu: Vec<_> = self
            .saved
            .recent
            .iter()
            .filter_map(|entry| {
                let book_id = entry.source.book_id();
                if book_id.len() > 64 * 1024 {
                    return None;
                }
                let prefix = if active_id.as_deref() == Some(book_id.as_str()) {
                    "✓ "
                } else {
                    ""
                };
                let label = sanitize_menu_label(prefix, entry.source.name());
                Some(
                    StatusMenuEntry::action(label, "switch-recent")
                        .with_description(format!("{:.1}%", entry.progress()))
                        .with_argument(book_id),
                )
            })
            .collect();
        if !menu.is_empty() {
            menu.insert(
                0,
                StatusMenuEntry::Header(tr(zh, "Recent Books", "最近阅读").into()),
            );
            menu.push(StatusMenuEntry::Separator);
        }
        menu.extend([
            StatusMenuEntry::action(tr(zh, "Browse Chapters", "查看章节目录"), "open-chapters"),
            StatusMenuEntry::action(tr(zh, "Search Book", "搜索小说正文"), "open-search"),
            StatusMenuEntry::action(
                tr(zh, "Choose Local TXT File", "选择本地 TXT 文件"),
                "pick-file",
            ),
            StatusMenuEntry::Separator,
            StatusMenuEntry::action(
                tr(zh, "Toggle Welcome Text", "切换欢迎语"),
                "toggle-visible",
            ),
            StatusMenuEntry::action(tr(zh, "Open Settings", "打开设置"), "open-settings"),
        ]);
        Some((progress, menu))
    }

    fn refresh_global_progress(&self) {
        let Some((progress, menu)) = self.progress_status() else {
            host::remove_status_item(STATUS_PROGRESS_ID);
            return;
        };
        if let Err(error) = host::set_status_item_menu(STATUS_PROGRESS_ID, &progress, &menu) {
            host::log(
                LogLevel::Warn,
                &format!("Could not set Fish Reader menu: {error}"),
            );
            host::set_status_item(STATUS_PROGRESS_ID, &progress);
        }
    }

    fn error_message(&self, zh: bool) -> Option<String> {
        match &self.error {
            Some(Error::Denied(_)) => Some(tr(
                zh,
                "Fish Reader needs permission to read this path. Grant access for files in your home folder, or import the TXT file.",
                "摸鱼阅读需要读取此路径的权限。请授予主目录读取权限，或直接导入 TXT 文件。",
            ).into()),
            Some(Error::Invalid(message)) => Some(message.clone()),
            Some(error) => Some(format!("{} ({error})", tr(zh, "Could not read the TXT file", "无法读取 TXT 文件"))),
            None if self.book.as_ref().is_some_and(|book| book.invalid_chapter_pattern) => Some(tr(
                zh,
                "The custom chapter regex is invalid. Using the built-in rules.",
                "自定义章节正则无效，已改用内置规则。",
            ).into()),
            None => None,
        }
    }

    fn post_state(&self, initial_tab: &str) -> Result<(), Error> {
        let zh = chinese_locale();
        let book = self.book.as_ref();
        let source = book.and(self.saved.source.as_ref());
        post(&PluginToWeb::State {
            initial_tab: initial_tab.into(),
            locale: tr(zh, "en", "zh").into(),
            book_id: self.active_book_id(),
            book_name: source.map(|source| source.name().into()),
            source_label: source.map(|source| match source {
                BookSource::DiskPath(_) => tr(zh, "Local path", "本地路径").into(),
                BookSource::Imported { .. } => tr(zh, "Imported copy", "导入副本").into(),
            }),
            encoding: book.map(|book| book.encoding.into()),
            total_chars: book.map_or(0, |book| book.total_chars),
            current_offset: self.offset,
            progress_percent: book.map_or(0.0, |book| book.progress_at(self.offset)),
            current_chapter_index: book
                .and_then(|book| book.chapter_at(self.offset))
                .map(|chapter| chapter.index),
            total_chapters: book.map_or(0, |book| book.chapters.len()),
            error: self.error_message(zh),
            permission_denied: matches!(self.error, Some(Error::Denied(_))),
        })
    }

    fn matching_book(&self, book_id: &str) -> Option<&Book> {
        self.book
            .as_ref()
            .filter(|_| self.active_book_id().as_deref() == Some(book_id))
    }

    fn list_chapters(
        &self,
        book_id: String,
        request_id: u64,
        filter: String,
        page: usize,
        page_size: usize,
    ) -> Result<(), Error> {
        let page_size = if page_size == 0 {
            DEFAULT_CHAPTER_PAGE_SIZE
        } else {
            page_size.clamp(1, MAX_CHAPTER_PAGE_SIZE)
        };
        let start = page.saturating_mul(page_size);
        let filter = filter.trim();
        let needle = filter.to_lowercase();
        let chapters = self
            .matching_book(&book_id)
            .map_or(&[][..], |book| &book.chapters);
        let mut selected = Vec::new();
        let mut total_filtered = 0;
        for chapter in chapters {
            if needle.is_empty() || chapter.title.to_lowercase().contains(&needle) {
                if total_filtered >= start && selected.len() < page_size {
                    selected.push(chapter);
                }
                total_filtered += 1;
            }
        }
        let mut payload = PluginToWeb::ChaptersPage {
            book_id,
            request_id,
            filter: json_prefix(filter, 4096).0.into(),
            page,
            page_size,
            total_filtered,
            total_chapters: chapters.len(),
            has_more: start.saturating_add(selected.len()) < total_filtered,
            items: selected
                .iter()
                .map(|chapter| ChapterDto {
                    index: chapter.index,
                    title: String::new(),
                    offset: chapter.offset,
                    is_virtual: chapter.is_virtual,
                })
                .collect(),
        };
        let overhead = serialize_message(&payload)?.len();
        let remaining = MAX_CHAPTER_PAGE_BYTES
            .checked_sub(overhead)
            .ok_or_else(|| {
                Error::Invalid("Chapter page metadata exceeds the byte limit.".into())
            })?;
        // Keep the fixed page stride so long titles cannot hide chapter entries.
        if let PluginToWeb::ChaptersPage { items, .. } = &mut payload {
            let mut available = remaining;
            let full_titles_fit = selected.iter().all(|chapter| {
                let (prefix, bytes) = json_prefix(&chapter.title, available);
                available -= bytes;
                prefix.len() == chapter.title.len()
            });
            let title_budget = remaining / items.len().max(1);
            for (item, chapter) in items.iter_mut().zip(selected) {
                item.title = if full_titles_fit {
                    chapter.title.clone()
                } else {
                    json_prefix(&chapter.title, title_budget).0.into()
                };
            }
        }
        post(&payload)
    }

    fn update_dialog(&self) {
        match self.post_state("") {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(error) => host::log(
                LogLevel::Warn,
                &format!("Could not update Fish Reader dialog: {error}"),
            ),
        }
    }

    fn post_overlay_state(&self, display: &DisplayConfig) -> Result<(), Error> {
        let book = self.readable_book();
        let text = book.filter(|_| self.saved.visible).map_or_else(
            || self.welcome_text.clone(),
            |book| book.page_at(self.offset, self.max_chars).into(),
        );
        let state = PluginToOverlay::State {
            revision: self.state_revision,
            locale: tr(chinese_locale(), "en", "zh").into(),
            anchor: display.area.overlay_anchor().into(),
            text,
            has_book: book.is_some(),
            welcome_mode: !self.saved.visible,
            font_color: display.color.clone(),
            opacity: display.opacity,
        };
        host::post_view_message(OVERLAY_ID, &serialize_message(&state)?)
    }

    fn update_overlay(&self, display: &DisplayConfig) {
        match self.post_overlay_state(display) {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(error) => host::log(
                LogLevel::Warn,
                &format!("Could not update Fish Reader overlay: {error}"),
            ),
        }
    }

    fn handle_overlay(&mut self, event: ViewEvent) -> Result<(), Error> {
        let ViewEvent::Message(raw) = event else {
            return Ok(());
        };
        let Ok(message) = serde_json::from_str(&raw) else {
            return Ok(());
        };
        let revision = self.state_revision;
        let result = match message {
            OverlayToPlugin::Sync { revision } if revision == self.state_revision => {
                let display = read_display_config();
                if display.area.is_overlay() {
                    set_overlay_context(display.area);
                } else {
                    self.refresh_display(&display, true);
                }
                return Ok(());
            }
            OverlayToPlugin::Ready | OverlayToPlugin::Sync { .. } => {
                let display = read_display_config();
                return if self.refresh_display(&display, true) && display.area.is_overlay() {
                    self.post_overlay_state(&display)
                } else {
                    Ok(())
                };
            }
            OverlayToPlugin::PrevPage => self.page(false),
            OverlayToPlugin::NextPage => self.page(true),
            OverlayToPlugin::ToggleWelcome if self.readable_book().is_some() => {
                self.toggle_visible();
                Ok(())
            }
            OverlayToPlugin::ToggleWelcome | OverlayToPlugin::OpenDialog => {
                self.open_dialog("chapters")
            }
        };
        if self.state_revision == revision {
            self.refresh_display(&read_display_config(), true);
        }
        result
    }

    fn open_dialog(&mut self, tab: &'static str) -> Result<(), Error> {
        self.cancel_pending_click();
        if matches!(self.error, Some(Error::Denied(_))) {
            self.reload_book();
            self.refresh_status(true);
        }
        self.reveal_dialog(tab)
    }

    fn reveal_dialog(&mut self, tab: &'static str) -> Result<(), Error> {
        self.initial_tab = Some(tab);
        host::reveal_view(DIALOG_ID)?;
        // If the dialog is already mounted, push the new tab immediately; if not,
        // `WebToPlugin::Ready` will consume `initial_tab` once the frame finishes loading.
        if let Err(error) = self.post_state(tab)
            && !matches!(error, Error::NotFound(_))
        {
            return Err(error);
        }
        Ok(())
    }

    fn switch_recent(&mut self, arg: Option<&str>) -> Result<(), Error> {
        self.cancel_pending_click();
        let Some(entry) = arg.and_then(|book_id| {
            self.saved
                .recent
                .iter()
                .find(|entry| entry.source.book_id() == book_id)
        }) else {
            host::notify(
                NotificationLevel::Warning,
                "Fish Reader",
                tr(
                    chinese_locale(),
                    "Recent book not found.",
                    "未找到最近阅读的书籍。",
                ),
            );
            return Ok(());
        };
        if self.book.is_some()
            && self
                .saved
                .source
                .as_ref()
                .map(BookSource::book_id)
                .as_deref()
                == arg
        {
            self.saved.visible = true;
            self.save();
        } else {
            match self.read_book(&entry.source) {
                Ok((book, bytes)) if book.total_chars > 0 => {
                    let target = entry.source.clone();
                    self.saved.visible = true;
                    self.set_book(target, book, &bytes);
                }
                Ok(_) => {
                    let message = tr(
                        chinese_locale(),
                        "This TXT file is empty.",
                        "此 TXT 文件没有正文。",
                    );
                    host::notify(NotificationLevel::Warning, "Fish Reader", message);
                    if self.book.is_none() {
                        self.error = Some(Error::Invalid(message.into()));
                        self.refresh_status(true);
                        self.update_dialog();
                    }
                    return Ok(());
                }
                Err(error) => {
                    host::notify(
                        NotificationLevel::Warning,
                        "Fish Reader",
                        &error.to_string(),
                    );
                    if self.book.is_none() {
                        let denied = matches!(error, Error::Denied(_));
                        self.error = Some(error);
                        self.refresh_status(true);
                        if denied {
                            return self.reveal_dialog("chapters");
                        }
                        self.update_dialog();
                    }
                    return Ok(());
                }
            }
        }
        self.refresh_status(true);
        self.update_dialog();
        Ok(())
    }

    fn pick_file(&mut self) -> Result<(), Error> {
        self.cancel_pending_click();
        let zh = chinese_locale();
        let file_dialog = FileDialog {
            filters: vec![FileFilter {
                name: tr(zh, "Text Files", "文本文件").into(),
                extensions: vec!["txt".into()],
            }],
            ..FileDialog::default()
        };
        let Some(path) = host::pick_file(
            tr(zh, "Choose Local TXT File", "选择本地 TXT 文件"),
            &file_dialog,
        )?
        else {
            return Ok(());
        };
        validate_name(&path).map_err(book_error)?;
        self.saved.source = Some(BookSource::DiskPath(path));
        self.reload_book();
        if self.error.is_some() {
            self.save();
        }
        self.refresh_status(true);
        if self.error.is_some() {
            self.open_dialog("chapters")?;
        } else {
            self.update_dialog();
        }
        Ok(())
    }

    fn import_file(&mut self, name: String, base64: String) -> Result<(), Error> {
        self.cancel_pending_click();
        validate_name(&name).map_err(book_error)?;
        if base64.len() > MAX_BOOK_BYTES.div_ceil(3) * 4 {
            return Err(book_error(BookError::Size));
        }
        let bytes = STANDARD.decode(base64).map_err(|_| {
            Error::Invalid(
                tr(
                    chinese_locale(),
                    "Invalid TXT file data.",
                    "TXT 文件数据无效。",
                )
                .into(),
            )
        })?;
        validate_size(bytes.len()).map_err(book_error)?;
        let book = self.load(&name, &bytes)?;
        if book.has_decode_errors {
            return Err(book_error(BookError::Encoding));
        }
        let hash = content_hash(&bytes);
        let path = format!("{}/imported-{hash:016x}.txt", host::fs::plugin_dir()?);
        host::fs::write_bytes(&path, &bytes)?;
        self.set_book(
            BookSource::Imported {
                name,
                path,
                hash: Some(hash),
            },
            book,
            &bytes,
        );
        self.refresh_status(true);
        self.post_state("")
    }
}

fn chinese_locale() -> bool {
    host::locale().to_ascii_lowercase().starts_with("zh")
}

fn tr(zh: bool, english: &'static str, chinese: &'static str) -> &'static str {
    if zh { chinese } else { english }
}

fn book_error(error: BookError) -> Error {
    let zh = chinese_locale();
    Error::Invalid(
        match error {
            BookError::Extension => tr(
                zh,
                "Only .txt files are supported.",
                "仅支持 .txt 文本文件。",
            ),
            BookError::Size => tr(
                zh,
                "The TXT file exceeds 16 MiB.",
                "TXT 文件超过 16 MiB 上限。",
            ),
            BookError::Encoding => tr(
                zh,
                "The TXT file could not be decoded with the selected encoding.",
                "无法使用所选编码解码此 TXT 文件。",
            ),
        }
        .into(),
    )
}

fn serialize_message(message: &impl Serialize) -> Result<String, Error> {
    serde_json::to_string(message).map_err(|error| Error::Failed(error.to_string()))
}

fn post(message: &PluginToWeb) -> Result<(), Error> {
    host::post_view_message(DIALOG_ID, &serialize_message(message)?)
}

impl Plugin for FishReader {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        match host::storage::get(STATE_KEY) {
            Ok(Some(raw)) => match serde_json::from_str(&raw) {
                Ok(saved) => self.saved = saved,
                Err(error) => host::log(
                    LogLevel::Warn,
                    &format!("Could not restore Fish Reader state: {error}"),
                ),
            },
            Ok(None) => {}
            Err(error) => host::log(
                LogLevel::Warn,
                &format!("Could not read Fish Reader state: {error}"),
            ),
        }
        if let Err(error) = host::subscribe(EventKind::SettingsChanged) {
            host::log(
                LogLevel::Warn,
                &format!("Could not subscribe to Fish Reader settings changes: {error}"),
            );
        }
        self.read_settings();
        self.refresh_status(false);
        Ok(())
    }

    fn deactivate(&mut self) {
        self.cancel_pending_click();
    }

    fn run_command(
        &mut self,
        id: &str,
        _ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let revision = self.state_revision;
        match id {
            "next-page" => self.page(true)?,
            "prev-page" => self.page(false)?,
            "content-click" => self.handle_content_click_at(Instant::now())?,
            "switch-recent" => self.switch_recent(arg)?,
            "toggle-visible" => self.toggle_visible(),
            "open-chapters" => self.open_dialog("chapters")?,
            "open-search" => self.open_dialog("search")?,
            "pick-file" => {
                if let Err(error) = self.pick_file() {
                    host::notify(
                        NotificationLevel::Warning,
                        "Fish Reader",
                        &error.to_string(),
                    );
                }
            }
            "open-settings" => host::open_settings(None)?,
            _ => return Err(Error::NotFound(id.into())),
        }
        if self.state_revision == revision {
            self.refresh_display(&read_display_config(), true);
        }
        Ok(None)
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        let revision = self.state_revision;
        let settings_changed = EventKind::SettingsChanged.name();
        if events
            .iter()
            .any(|event| matches!(event, Event::Other { kind, .. } if kind == settings_changed))
        {
            self.read_settings();
            self.refresh_status(true);
            self.update_dialog();
        }
        for event in events {
            if let Event::Timer(id) = event
                && self.saved.visible
                && self.pending_content_click.as_ref().is_some_and(|pending| {
                    pending.flip_next && pending.timer_id.as_deref() == Some(id.as_str())
                })
            {
                self.pending_content_click = None;
                if read_display_config().area == DisplayArea::StatusBar {
                    let _ = self.page(true);
                }
            }
        }
        if self.state_revision == revision {
            self.refresh_display(&read_display_config(), true);
        }
    }
}

impl Views for FishReader {
    fn render(
        &mut self,
        view: &str,
        _viewport: Option<Viewport>,
        _ctx: &Invocation,
    ) -> Result<View, Error> {
        let html = match view {
            DIALOG_ID => include_str!("../web/index.html"),
            OVERLAY_ID => include_str!("../web/overlay.html"),
            _ => return Err(Error::NotFound(view.into())),
        };
        Ok(View::new(Body::Html(html.into())))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, _ctx: &Invocation) -> Result<(), Error> {
        if view == OVERLAY_ID {
            return self.handle_overlay(event);
        }
        if view != DIALOG_ID {
            return Err(Error::NotFound(view.into()));
        }
        let revision = self.state_revision;
        let result = self.handle_dialog(event);
        if self.state_revision == revision {
            self.refresh_display(&read_display_config(), true);
        }
        result
    }
}

impl FishReader {
    fn handle_dialog(&mut self, event: ViewEvent) -> Result<(), Error> {
        if event.closed() {
            self.initial_tab = None;
            return Ok(());
        }
        let ViewEvent::Message(raw) = event else {
            return Ok(());
        };
        let Ok(message) = serde_json::from_str(&raw) else {
            return Ok(());
        };
        drop(raw);
        let result = match message {
            WebToPlugin::Ready => {
                let tab = self.initial_tab.take().unwrap_or("chapters");
                self.post_state(tab)
            }
            WebToPlugin::ListChapters {
                book_id,
                request_id,
                filter,
                page,
                page_size,
            } => self.list_chapters(book_id, request_id, filter, page, page_size),
            WebToPlugin::Jump { book_id, offset } => {
                self.cancel_pending_click();
                let Some(book) = self.matching_book(&book_id) else {
                    return Ok(());
                };
                let offset = offset.min(book.total_chars.saturating_sub(1));
                self.saved.visible = true;
                self.set_offset(offset);
                self.refresh_status(true);
                return post(&PluginToWeb::JumpAck { book_id, offset });
            }
            WebToPlugin::Search {
                book_id,
                request_id,
                query,
            } => {
                let query = query.trim();
                let (total_matches, mut items) = self
                    .matching_book(&book_id)
                    .map_or_else(|| (0, Vec::new()), |book| book.search(query));
                let mut payload = PluginToWeb::SearchResults {
                    book_id,
                    request_id,
                    query: json_prefix(query, 4096).0.into(),
                    total_matches,
                    truncated: total_matches > items.len(),
                    items: Vec::new(),
                };
                // Keep serialized search replies well within OpenIDEA's 8 MiB dialog limit.
                while !items.is_empty() {
                    if let PluginToWeb::SearchResults {
                        items: dst,
                        truncated,
                        ..
                    } = &mut payload
                    {
                        *dst = items.clone();
                        *truncated = total_matches > dst.len();
                    }
                    if serialize_message(&payload)?.len() <= MAX_CHAPTER_PAGE_BYTES {
                        break;
                    }
                    items.pop();
                    if items.is_empty()
                        && let PluginToWeb::SearchResults {
                            items: dst,
                            truncated,
                            ..
                        } = &mut payload
                    {
                        dst.clear();
                        *truncated = total_matches > 0;
                    }
                }
                post(&payload)
            }
            WebToPlugin::ImportFile { name, base64 } => self.import_file(name, base64),
            WebToPlugin::PickFile => self.pick_file(),
            WebToPlugin::OpenSettings => return host::open_settings(None),
            WebToPlugin::OpenPermissions => return host::open_permissions(),
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => post(&PluginToWeb::Notice {
                level: "error".into(),
                message: error.to_string(),
            }),
        }
    }
}

register_plugin!(FishReader, views);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use serde_json::{Value, json};

    const FIRST: &str = "/books/first.TXT";
    const SECOND: &str = "/books/second.txt";
    const THIRD: &str = "/books/third.txt";
    const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";

    fn test_host() -> MockHost {
        let host = MockHost::install().with_capabilities(&[
            "storage",
            "events",
            "fs.read:/books",
            "fs.write:/books",
        ]);
        host.set_declared_commands(&[
            "next-page",
            "prev-page",
            "toggle-visible",
            "open-chapters",
            "open-search",
            "pick-file",
            "open-settings",
            "content-click",
            "switch-recent",
        ]);
        host
    }

    fn setting(host: &MockHost, key: &str, value: &str) {
        host.set_setting(key, &json!(value).to_string());
    }

    fn activate(host: &MockHost) -> FishReader {
        let mut reader = FishReader::default();
        reader
            .activate(&host.context("lizhian.fish-reader"))
            .unwrap();
        reader
    }

    fn command(host: &MockHost, reader: &mut FishReader, command: &str) {
        reader
            .run_command(command, &host.invocation(), None)
            .unwrap();
    }

    fn pick(host: &MockHost, reader: &mut FishReader, path: &str) {
        host.answer_next_prompt(Some(&[path]));
        command(host, reader, "pick-file");
    }

    fn message(host: &MockHost, reader: &mut FishReader, message: WebToPlugin) {
        reader
            .handle(
                DIALOG_ID,
                ViewEvent::Message(serde_json::to_string(&message).unwrap()),
                &host.invocation(),
            )
            .unwrap();
    }

    fn last_message(host: &MockHost) -> Value {
        let messages = host.view_messages();
        let (dialog, raw) = messages.last().unwrap();
        assert_eq!(dialog, DIALOG_ID);
        serde_json::from_str(raw).unwrap()
    }

    fn overlay_message(host: &MockHost, reader: &mut FishReader, message: OverlayToPlugin) {
        reader
            .handle(
                OVERLAY_ID,
                ViewEvent::Message(serde_json::to_string(&message).unwrap()),
                &host.invocation(),
            )
            .unwrap();
    }

    fn last_overlay_state(host: &MockHost) -> Value {
        let (_, raw) = host
            .view_messages()
            .into_iter()
            .rev()
            .find(|(view, _)| view == OVERLAY_ID)
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn settings_changed(host: &MockHost, reader: &mut FishReader) {
        reader.handle_events(
            &[Event::from_other(
                "settings-changed".into(),
                r#"{"key":"fish-reader"}"#.into(),
            )],
            &host.invocation(),
        );
    }

    fn content(host: &MockHost) -> StatusItem {
        host.status_items()[STATUS_CONTENT_ID].clone()
    }

    fn assert_welcome_mode(host: &MockHost, text: &str) {
        assert_eq!(host.status_items().len(), 1);
        assert_eq!(
            content(host),
            StatusItem {
                text: text.into(),
                tooltip: None,
                command: Some("content-click".into()),
            }
        );
    }

    fn assert_overlay_status_items_hidden(host: &MockHost) {
        let items = host.status_items();
        for id in READING_STATUS_IDS {
            assert!(
                items.get(id).is_none_or(|item| item.text.is_empty()
                    && item.tooltip.is_none()
                    && item.command.is_none()),
                "{id}"
            );
        }
    }

    #[test]
    fn display_area_parses_modes_and_falls_back_to_status_bar() {
        for raw in [None, Some(""), Some("unknown"), Some("status-bar")] {
            assert_eq!(DisplayArea::parse(raw), DisplayArea::StatusBar);
        }
        assert_eq!(
            DisplayArea::parse(Some("top-overlay")),
            DisplayArea::TopOverlay
        );
        assert_eq!(
            DisplayArea::parse(Some("bottom-overlay")),
            DisplayArea::BottomOverlay
        );
        for (area, is_overlay, anchor) in [
            (DisplayArea::StatusBar, false, "top-center"),
            (DisplayArea::TopOverlay, true, "top-center"),
            (DisplayArea::BottomOverlay, true, "bottom-center"),
        ] {
            assert_eq!(area.is_overlay(), is_overlay);
            assert_eq!(area.overlay_anchor(), anchor);
        }
    }

    #[test]
    fn display_area_switches_context_and_status_items_without_leaving_a_click_timer() {
        let host = test_host();
        for path in [FIRST, SECOND, THIRD] {
            host.add_external_file(path, ALPHABET);
        }
        host.set_setting("charsPerPage", "10");
        let mut reader = activate(&host);
        assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], false.into());
        for path in [FIRST, SECOND, THIRD] {
            pick(&host, &mut reader, path);
        }
        let status_items = host.status_items();
        let menu = host.status_menu(STATUS_PROGRESS_ID);
        assert_eq!(status_items.len(), 4);
        assert_eq!(menu.len(), 11);
        command(&host, &mut reader, "content-click");
        let timer_id = host.timers().into_keys().next().unwrap();

        for (area, anchor) in [
            ("top-overlay", "top-center"),
            ("bottom-overlay", "bottom-center"),
        ] {
            setting(&host, "displayArea", area);
            settings_changed(&host, &mut reader);
            assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], true.into());
            let items = host.status_items();
            assert_overlay_status_items_hidden(&host);
            assert_eq!(items[STATUS_PROGRESS_ID], status_items[STATUS_PROGRESS_ID]);
            assert_eq!(host.status_menu(STATUS_PROGRESS_ID), menu);
            let state = last_overlay_state(&host);
            assert_eq!(state["anchor"], anchor);
            assert_eq!(state["text"], "ABCDEFGHIJ");
        }
        // Timer fires in the window that is now in overlay mode: must NOT flip the page.
        let overlay_timer = host.fire_timer(&timer_id).unwrap();
        reader.handle_events(&[overlay_timer], &host.invocation());
        assert_eq!(reader.offset, 0);
        assert!(reader.pending_content_click.is_none());

        let message_count = host.view_messages().len();
        setting(&host, "displayArea", "status-bar");
        settings_changed(&host, &mut reader);
        assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], false.into());
        assert_eq!(host.status_items(), status_items);
        assert_eq!(host.status_menu(STATUS_PROGRESS_ID), menu);
        assert_eq!(host.view_messages().len(), message_count + 1);
        assert_eq!(last_message(&host)["currentOffset"], 0);

        // A passive overlay Ready/Sync in another project must NOT swallow a pending status-bar click.
        command(&host, &mut reader, "content-click");
        let pending_timer = reader
            .pending_content_click
            .as_ref()
            .and_then(|pending| pending.timer_id.clone())
            .unwrap();
        setting(&host, "displayArea", "top-overlay");
        overlay_message(&host, &mut reader, OverlayToPlugin::Ready);
        overlay_message(&host, &mut reader, OverlayToPlugin::Sync { revision: 0 });
        assert!(reader.pending_content_click.is_some());
        setting(&host, "displayArea", "status-bar");
        let fired = host.fire_timer(&pending_timer).unwrap();
        reader.handle_events(&[fired], &host.invocation());
        assert_eq!(reader.offset, 10);
        assert_eq!(content(&host).text, "KLMNOPQRST");
    }

    #[test]
    fn project_display_overrides_preserve_the_shared_status_bar() {
        let host = test_host();
        host.add_external_file(FIRST, ALPHABET);
        host.set_setting("charsPerPage", "10");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        let mut global_items = host.status_items();
        assert_eq!(global_items.len(), 4);

        host.set_project_root(Some("/project-a"));
        setting(&host, "displayArea", "top-overlay");
        settings_changed(&host, &mut reader);
        assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], true.into());
        for id in READING_STATUS_IDS {
            assert_eq!(host.status_items()[id], hidden_window_item());
        }

        command(&host, &mut reader, "next-page");
        assert_overlay_status_items_hidden(&host);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "38.5%");

        // The mock has one flat override map. Clear it to inspect the shared items
        // before B's invocation can rewrite them.
        host.set_project_root(Some("/project-b"));
        for id in READING_STATUS_IDS {
            host::remove_window_status_item(id).unwrap();
        }
        global_items.get_mut(STATUS_CONTENT_ID).unwrap().text = "KLMNOPQRST".into();
        global_items.get_mut(STATUS_PROGRESS_ID).unwrap().text = "38.5%".into();
        assert_eq!(host.status_items(), global_items);

        setting(&host, "displayArea", "status-bar");
        settings_changed(&host, &mut reader);
        assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], false.into());
        assert_eq!(host.status_items(), global_items);

        // Even when the global default is an overlay, shared global reading items stay updated
        // so a status-bar project inherits Welcome Mode immediately without invoking Fish Reader.
        host.set_project_root(None);
        setting(&host, "displayArea", "top-overlay");
        let mut reader = activate(&host);
        assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], true.into());
        host.set_project_root(Some("/project-a"));
        overlay_message(&host, &mut reader, OverlayToPlugin::Ready);
        assert_overlay_status_items_hidden(&host);

        // Project B overrides to status-bar and clears any window overrides.
        host.set_project_root(Some("/project-b"));
        setting(&host, "displayArea", "status-bar");
        settings_changed(&host, &mut reader);
        assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], false.into());
        assert_eq!(host.status_items(), global_items);

        // Project A toggles Welcome Mode; inspecting shared global items (Project B's view)
        // must immediately show only the welcome text, never stale book text.
        host.set_project_root(Some("/project-a"));
        setting(&host, "displayArea", "top-overlay");
        overlay_message(&host, &mut reader, OverlayToPlugin::ToggleWelcome);
        for id in READING_STATUS_IDS {
            host::remove_window_status_item(id).unwrap();
        }
        assert_welcome_mode(&host, DEFAULT_WELCOME_TEXT);

        overlay_message(&host, &mut reader, OverlayToPlugin::ToggleWelcome);
        for id in READING_STATUS_IDS {
            host::remove_window_status_item(id).unwrap();
        }
        assert_eq!(host.status_items(), global_items);
    }

    #[test]
    fn overlay_style_settings_validate_color_and_clamp_finite_opacity() {
        let host = test_host();
        setting(&host, "displayArea", "bottom-overlay");
        let mut reader = activate(&host);
        assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], true.into());
        overlay_message(&host, &mut reader, OverlayToPlugin::Ready);
        let state = last_overlay_state(&host);
        assert_eq!(state["fontColor"], "#8c929a");
        assert_eq!(state["opacity"], 0.85);

        for (color, opacity, expected_color, expected_opacity) in [
            ("#12aBcD", "-1.0", "#12aBcD", 0.1),
            ("red", "2.0", "#8c929a", 1.0),
            ("", "NaN", "#8c929a", 0.85),
            ("#fff", r#""abc""#, "#8c929a", 0.85),
            ("#éabcd", "inf", "#8c929a", 0.85),
            ("#000000", "0.65", "#000000", 0.65),
        ] {
            setting(&host, "overlayColor", color);
            host.set_setting("overlayOpacity", opacity);
            settings_changed(&host, &mut reader);
            let state = last_overlay_state(&host);
            assert_eq!(state["fontColor"], expected_color, "{color:?}");
            assert_eq!(state["opacity"], expected_opacity, "{opacity:?}");
        }
    }

    #[test]
    fn overlay_views_sync_pagination_welcome_mode_and_dialog() {
        let host = test_host();
        host.set_locale("zh-CN");
        host.add_external_file(FIRST, &"ABCDEFGHIJklmnopqrst".repeat(5));
        host.set_setting("charsPerPage", "10");
        setting(&host, "displayArea", "bottom-overlay");
        setting(&host, "welcomeText", "Building...");
        setting(&host, "overlayColor", "#12aBcD");
        host.set_setting("overlayOpacity", "0.6");
        let mut reader = activate(&host);
        assert_eq!(
            reader
                .render(OVERLAY_ID, None, &host.invocation())
                .unwrap()
                .body,
            Body::Html(include_str!("../web/overlay.html").into())
        );
        pick(&host, &mut reader, FIRST);

        let count = host.view_messages().len();
        overlay_message(&host, &mut reader, OverlayToPlugin::Ready);
        assert_eq!(host.view_messages().len(), count + 1);
        let reading = json!({
            "type": "state",
            "revision": reader.state_revision,
            "locale": "zh",
            "anchor": "bottom-center",
            "text": "ABCDEFGHIJ",
            "hasBook": true,
            "welcomeMode": false,
            "fontColor": "#12aBcD",
            "opacity": 0.6,
        });
        assert_eq!(last_overlay_state(&host), reading);

        let mut next = reading.clone();
        next["text"] = json!("klmnopqrst");
        let mut revision = reader.state_revision;
        for (message, offset, state, progress) in [
            (OverlayToPlugin::NextPage, 10, &next, "10.0%"),
            (OverlayToPlugin::PrevPage, 0, &reading, "0.0%"),
            (OverlayToPlugin::NextPage, 10, &next, "10.0%"),
        ] {
            overlay_message(&host, &mut reader, message);
            assert_eq!(reader.offset, offset);
            assert_eq!(last_message(&host)["currentOffset"], offset);
            assert!(reader.state_revision > revision);
            revision = reader.state_revision;
            let mut expected = state.clone();
            expected["revision"] = json!(revision);
            assert_eq!(last_overlay_state(&host), expected);
            assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, progress);
        }

        overlay_message(&host, &mut reader, OverlayToPlugin::ToggleWelcome);
        assert!(!reader.saved.visible);
        let saved: SavedState =
            serde_json::from_str(&host::storage::get(STATE_KEY).unwrap().unwrap()).unwrap();
        assert!(!saved.visible);
        let mut welcome = next.clone();
        welcome["revision"] = json!(reader.state_revision);
        welcome["text"] = json!("Building...");
        welcome["welcomeMode"] = json!(true);
        assert_eq!(last_overlay_state(&host), welcome);
        assert_overlay_status_items_hidden(&host);
        assert!(!host.status_items().contains_key(STATUS_PROGRESS_ID));

        let count = host.view_messages().len();
        for message in [OverlayToPlugin::PrevPage, OverlayToPlugin::NextPage] {
            overlay_message(&host, &mut reader, message);
            assert_eq!(reader.offset, 10);
        }
        for event in [
            ViewEvent::Other {
                kind: "closed".into(),
                data: "{}".into(),
            },
            ViewEvent::Message("{}".into()),
        ] {
            reader
                .handle(OVERLAY_ID, event, &host.invocation())
                .unwrap();
        }
        assert_eq!(host.view_messages().len(), count);

        overlay_message(&host, &mut reader, OverlayToPlugin::ToggleWelcome);
        assert!(reader.saved.visible);
        next["revision"] = json!(reader.state_revision);
        assert_eq!(last_overlay_state(&host), next);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "10.0%");
        overlay_message(&host, &mut reader, OverlayToPlugin::OpenDialog);
        assert_eq!(host.revealed_views(), [DIALOG_ID]);
        assert_eq!(last_message(&host)["initialTab"], "chapters");
    }

    #[test]
    fn overlay_sync_sends_cross_window_welcome_state_once_per_revision() {
        let host = test_host();
        host.add_external_file(FIRST, ALPHABET);
        setting(&host, "welcomeText", "Building...");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);

        host.set_project_root(Some("/project-b"));
        setting(&host, "displayArea", "bottom-overlay");
        overlay_message(&host, &mut reader, OverlayToPlugin::Ready);
        let old_revision = last_overlay_state(&host)["revision"].as_u64().unwrap();
        assert!(old_revision >= 1);
        assert_eq!(last_overlay_state(&host)["welcomeMode"], false);

        host.set_project_root(Some("/project-a"));
        setting(&host, "displayArea", "top-overlay");
        overlay_message(&host, &mut reader, OverlayToPlugin::ToggleWelcome);
        let state = last_overlay_state(&host);
        let new_revision = state["revision"].as_u64().unwrap();
        assert!(new_revision > old_revision);
        assert_eq!(state["anchor"], "top-center");
        assert!(!host.status_items().contains_key(STATUS_PROGRESS_ID));

        host.set_project_root(Some("/project-b"));
        setting(&host, "displayArea", "bottom-overlay");
        setting(&host, "overlayColor", "#123abc");
        let count = host.view_messages().len();
        overlay_message(
            &host,
            &mut reader,
            OverlayToPlugin::Sync {
                revision: old_revision,
            },
        );
        assert_eq!(host.view_messages().len(), count + 1);
        let state = last_overlay_state(&host);
        assert_eq!(state["revision"], new_revision);
        assert_eq!(state["welcomeMode"], true);
        assert_eq!(state["text"], "Building...");
        assert_eq!(state["anchor"], "bottom-center");
        assert_eq!(state["fontColor"], "#123abc");
        assert_eq!(host.context_keys()[OVERLAY_CONTEXT_KEY], true.into());
        assert_overlay_status_items_hidden(&host);

        overlay_message(
            &host,
            &mut reader,
            OverlayToPlugin::Sync {
                revision: new_revision,
            },
        );
        assert_eq!(reader.state_revision, new_revision);
        assert_eq!(host.view_messages().len(), count + 1);

        for id in READING_STATUS_IDS {
            host::remove_window_status_item(id).unwrap();
        }
        assert_welcome_mode(&host, "Building...");
    }

    #[test]
    fn overlay_without_readable_content_keeps_progress_and_opens_chapters() {
        let host = test_host();
        setting(&host, "displayArea", "top-overlay");
        let mut reader = activate(&host);
        overlay_message(&host, &mut reader, OverlayToPlugin::Ready);
        let mut state = json!({
            "type": "state",
            "revision": reader.state_revision,
            "locale": "en",
            "anchor": "top-center",
            "text": "Compiling...",
            "hasBook": false,
            "welcomeMode": false,
            "fontColor": "#8c929a",
            "opacity": 0.85,
        });
        assert_eq!(last_overlay_state(&host), state);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "Open TXT");
        overlay_message(&host, &mut reader, OverlayToPlugin::ToggleWelcome);
        assert!(reader.saved.visible);
        assert_eq!(last_message(&host)["initialTab"], "chapters");

        host.add_external_file(FIRST, " \n\t");
        pick(&host, &mut reader, FIRST);
        command(&host, &mut reader, "toggle-visible");
        state["revision"] = json!(reader.state_revision);
        state["welcomeMode"] = json!(true);
        assert_eq!(last_overlay_state(&host), state);
        let items = host.status_items();
        assert_overlay_status_items_hidden(&host);
        assert_eq!(items[STATUS_PROGRESS_ID].text, "Open TXT");
        for message in [OverlayToPlugin::ToggleWelcome, OverlayToPlugin::OpenDialog] {
            overlay_message(&host, &mut reader, message);
            assert!(!reader.saved.visible);
            assert_eq!(last_message(&host)["initialTab"], "chapters");
        }
        assert_eq!(host.revealed_views(), [DIALOG_ID, DIALOG_ID, DIALOG_ID]);
        assert_eq!(host.status_items(), items);
    }

    #[test]
    fn activates_without_a_book_and_registers_the_status_menu() {
        let host = test_host();
        let mut reader = activate(&host);
        assert!(host.subscriptions().contains(&EventKind::SettingsChanged));
        let items = host.status_items();
        assert_eq!(
            items.keys().map(String::as_str).collect::<Vec<_>>(),
            [STATUS_CONTENT_ID, STATUS_PROGRESS_ID]
        );
        assert_eq!(content(&host).text, DEFAULT_WELCOME_TEXT);
        assert_eq!(content(&host).tooltip, None);
        assert_eq!(content(&host).command.as_deref(), Some("content-click"));
        assert_eq!(
            items[STATUS_PROGRESS_ID],
            StatusItem {
                text: "Open TXT".into(),
                tooltip: Some("Fish Reader menu".into()),
                command: Some("open-chapters".into()),
            }
        );
        let menu = host.status_menu(STATUS_PROGRESS_ID);
        assert_eq!(menu.len(), 6);
        assert_eq!(menu[3], StatusMenuEntry::Separator);
        let commands = menu
            .iter()
            .filter_map(|entry| match entry {
                StatusMenuEntry::Action { command, .. } => Some(command.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            commands,
            [
                "open-chapters",
                "open-search",
                "pick-file",
                "toggle-visible",
                "open-settings"
            ]
        );

        command(&host, &mut reader, "content-click");
        assert_eq!(host.revealed_views(), [DIALOG_ID]);
        assert!(reader.pending_content_click.is_none());
        assert_eq!(last_message(&host)["initialTab"], "chapters");
        message(&host, &mut reader, WebToPlugin::Ready);
        assert_eq!(last_message(&host)["initialTab"], "chapters");
        command(&host, &mut reader, "open-settings");
        assert_eq!(host.opened_settings(), [None]);

        host.set_locale("zh-CN");
        setting(&host, "welcomeText", "  正在同步  ");
        host.add_external_file(FIRST, " \n\t");
        settings_changed(&host, &mut reader);
        assert_eq!(content(&host).text, "正在同步");
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "选择 TXT");
        pick(&host, &mut reader, FIRST);
        assert_eq!(reader.book.as_ref().unwrap().total_chars, 0);
        assert_eq!(host.status_items().len(), 2);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "选择 TXT");
        command(&host, &mut reader, "content-click");
        assert_eq!(host.revealed_views(), [DIALOG_ID, DIALOG_ID]);
        assert!(reader.pending_content_click.is_none());
    }

    #[test]
    fn turns_pages_and_restores_positions_for_each_book_on_reactivation() {
        let host = test_host();
        host.add_external_file(FIRST, &ALPHABET.repeat(4));
        host.add_external_file(SECOND, &"0123456789".repeat(9));
        host.set_setting("charsPerPage", "10");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);

        let items = host.status_items();
        assert_eq!(
            items.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "reader-1-prev",
                "reader-2-content",
                "reader-3-next",
                "reader-4-progress"
            ]
        );
        for (id, text, command) in [
            (STATUS_PREV_ID, BLANK_ZONE_TEXT, "prev-page"),
            (STATUS_CONTENT_ID, "ABCDEFGHIJ", "content-click"),
            (STATUS_NEXT_ID, BLANK_ZONE_TEXT, "next-page"),
        ] {
            assert_eq!(
                items[id],
                StatusItem {
                    text: text.into(),
                    tooltip: None,
                    command: Some(command.into()),
                }
            );
        }
        assert_eq!(
            items[STATUS_PROGRESS_ID],
            StatusItem {
                text: "0.0%".into(),
                tooltip: Some("Fish Reader menu".into()),
                command: Some("open-chapters".into()),
            }
        );
        command(&host, &mut reader, "next-page");
        assert_eq!(content(&host).text, "KLMNOPQRST");
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "9.6%");
        command(&host, &mut reader, "next-page");
        command(&host, &mut reader, "prev-page");
        assert_eq!(content(&host).text, "KLMNOPQRST");

        pick(&host, &mut reader, SECOND);
        command(&host, &mut reader, "next-page");
        command(&host, &mut reader, "next-page");
        drop(reader);

        let mut reader = activate(&host);
        message(&host, &mut reader, WebToPlugin::Ready);
        assert_eq!(last_message(&host)["currentOffset"], 20);
        pick(&host, &mut reader, FIRST);
        assert_eq!(content(&host).text, "KLMNOPQRST");
        assert_eq!(last_message(&host)["currentOffset"], 10);

        host.add_external_file(FIRST, "");
        pick(&host, &mut reader, FIRST);
        assert_eq!(reader.saved.recent[0].progress(), 0.0);
        host.add_external_file(FIRST, &ALPHABET.repeat(4));
        pick(&host, &mut reader, FIRST);
        assert_eq!(content(&host).text, "KLMNOPQRST");
    }

    #[test]
    fn welcome_mode_displays_only_the_welcome_text_and_survives_reactivation() {
        assert!(!include_str!("../plugin.toml").contains("[[contributes.statusBar]]"));
        let host = test_host();
        host.add_external_file(FIRST, &ALPHABET.repeat(4));
        setting(&host, "welcomeText", " \tBuilding... \n");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        command(&host, &mut reader, "next-page");
        let initial = host.status_items();
        assert_eq!(initial.len(), 4);

        command(&host, &mut reader, "toggle-visible");
        assert_welcome_mode(&host, "Building...");
        command(&host, &mut reader, "next-page");
        command(&host, &mut reader, "prev-page");
        assert_eq!(reader.offset, 30);
        assert_welcome_mode(&host, "Building...");

        setting(&host, "welcomeText", "  \t\u{3000}");
        settings_changed(&host, &mut reader);
        assert_welcome_mode(&host, DEFAULT_WELCOME_TEXT);
        let prefix = format!("abc{}", "😀".repeat(31));
        setting(&host, "welcomeText", &format!("{prefix}😀tail"));
        settings_changed(&host, &mut reader);
        assert_welcome_mode(&host, &prefix);
        assert!(content(&host).text.len() <= MAX_STATUS_BYTES);
        drop(reader);

        let mut reader = activate(&host);
        assert_welcome_mode(&host, &prefix);
        assert_eq!(reader.offset, 30);
        command(&host, &mut reader, "toggle-visible");
        assert_eq!(host.status_items(), initial);
    }

    #[test]
    fn double_click_preserves_the_exact_offset_and_toggles_welcome_mode() {
        let host = test_host();
        host.add_external_file(FIRST, ALPHABET);
        host.set_setting("charsPerPage", "10");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        command(&host, &mut reader, "next-page");
        let initial = host.status_items();
        assert_eq!(content(&host).text, "KLMNOPQRST");

        command(&host, &mut reader, "content-click");
        assert_eq!(reader.offset, 10);
        assert_eq!(host.status_items(), initial);
        let first_timer_id = reader
            .pending_content_click
            .as_ref()
            .and_then(|pending| pending.timer_id.clone())
            .unwrap();
        assert_eq!(host.timers()[&first_timer_id], 400);

        let window = Duration::from_millis(DOUBLE_CLICK_WINDOW_MS);
        let second_click = reader.pending_content_click.as_ref().unwrap().at + window;
        reader.handle_content_click_at(second_click).unwrap();
        assert_welcome_mode(&host, DEFAULT_WELCOME_TEXT);
        assert!(reader.pending_content_click.is_none());
        assert!(host.timers().is_empty());
        assert_eq!(reader.offset, 10);
        assert_eq!(last_message(&host)["currentOffset"], 10);
        let saved: SavedState =
            serde_json::from_str(&host::storage::get(STATE_KEY).unwrap().unwrap()).unwrap();
        assert!(!saved.visible);
        assert_eq!(saved.positions[&format!("disk:{FIRST}")], 10);
        assert_eq!(saved.recent[0].offset, 10);

        let next_click = second_click + window;
        reader.handle_content_click_at(next_click).unwrap();
        assert_welcome_mode(&host, DEFAULT_WELCOME_TEXT);
        assert!(host.timers().is_empty());
        assert_eq!(reader.offset, 10);
        let expired_click = next_click + window + Duration::from_millis(1);
        reader.handle_content_click_at(expired_click).unwrap();
        assert_welcome_mode(&host, DEFAULT_WELCOME_TEXT);
        reader
            .handle_content_click_at(expired_click + window)
            .unwrap();
        assert!(reader.saved.visible);
        assert!(reader.pending_content_click.is_none());
        assert_eq!(reader.offset, 10);
        assert_eq!(host.status_items(), initial);

        command(&host, &mut reader, "next-page");
        assert_eq!(content(&host).text, "UVWXYZ");
        let last_page_click = expired_click + window * 2;
        reader.handle_content_click_at(last_page_click).unwrap();
        assert_eq!(content(&host).text, "UVWXYZ");
        reader
            .handle_content_click_at(last_page_click + window)
            .unwrap();
        assert_welcome_mode(&host, DEFAULT_WELCOME_TEXT);
        assert_eq!(reader.offset, 20);
        assert!(host.timers().is_empty());
    }

    #[test]
    fn single_click_and_expired_clicks_advance_once_each() {
        let host = test_host();
        host.add_external_file(FIRST, &ALPHABET.repeat(2));
        host.set_setting("charsPerPage", "10");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        let start = Instant::now();
        let after_window = Duration::from_millis(DOUBLE_CLICK_WINDOW_MS + 1);

        reader.handle_content_click_at(start).unwrap();
        assert_eq!(reader.offset, 0);
        assert_eq!(content(&host).text, "ABCDEFGHIJ");
        let first_timer_id = reader
            .pending_content_click
            .as_ref()
            .and_then(|pending| pending.timer_id.clone())
            .unwrap();
        let timer = host.fire_timer(&first_timer_id).unwrap();
        reader.handle_events(&[timer], &host.invocation());
        assert_eq!(reader.offset, 10);
        assert_eq!(content(&host).text, "KLMNOPQRST");
        assert!(reader.pending_content_click.is_none());

        reader
            .handle_content_click_at(start + after_window)
            .unwrap();
        assert_eq!(reader.offset, 10);
        let stale_timer_id = reader
            .pending_content_click
            .as_ref()
            .and_then(|pending| pending.timer_id.clone())
            .unwrap();
        // Simulate the host popping the due timer before delivering it, then a late second click
        // handling the expired first click and arming a fresh timer.
        let stale_event = host.fire_timer(&stale_timer_id).unwrap();
        let later_click = start + after_window * 2;
        reader.handle_content_click_at(later_click).unwrap();
        assert_eq!(reader.offset, 20);
        let fresh_timer_id = reader
            .pending_content_click
            .as_ref()
            .and_then(|pending| pending.timer_id.clone())
            .unwrap();
        assert_ne!(stale_timer_id, fresh_timer_id);
        assert_eq!(
            reader.pending_content_click.as_ref().unwrap().at,
            later_click
        );

        // Delivering the stale timer event must NOT consume the fresh click.
        reader.handle_events(&[stale_event], &host.invocation());
        assert_eq!(reader.offset, 20);
        assert_eq!(
            reader
                .pending_content_click
                .as_ref()
                .and_then(|pending| pending.timer_id.as_deref()),
            Some(fresh_timer_id.as_str())
        );

        let fresh_event = host.fire_timer(&fresh_timer_id).unwrap();
        reader.handle_events(&[fresh_event], &host.invocation());
        assert_eq!(reader.offset, 30);
        assert_eq!(content(&host).text, "EFGHIJKLMN");
        assert!(reader.pending_content_click.is_none());
    }

    #[test]
    fn single_click_flips_immediately_if_the_host_rejects_the_timer() {
        let host = test_host();
        host.add_external_file(FIRST, ALPHABET);
        host.set_setting("charsPerPage", "10");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        for id in 0..16 {
            host::schedule(&id.to_string(), 400).unwrap();
        }

        command(&host, &mut reader, "content-click");
        assert_eq!(reader.offset, 10);
        assert!(reader.pending_content_click.is_none());
    }

    #[test]
    fn navigation_and_book_changes_clear_pending_clicks() {
        let host = test_host();
        host.add_external_file(FIRST, &ALPHABET.repeat(4));
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);

        for id in [
            "next-page",
            "prev-page",
            "toggle-visible",
            "switch-recent",
            "pick-file",
            "open-chapters",
            "open-search",
        ] {
            if !reader.saved.visible {
                command(&host, &mut reader, "toggle-visible");
            }
            reader.handle_content_click_at(Instant::now()).unwrap();
            assert!(reader.pending_content_click.is_some());
            assert_eq!(host.timers().len(), 1);
            if id == "pick-file" {
                host.answer_next_prompt(None);
            }
            command(&host, &mut reader, id);
            assert!(reader.pending_content_click.is_none(), "{id}");
            assert!(host.timers().is_empty(), "{id}");
        }
        reader.handle_content_click_at(Instant::now()).unwrap();
        let book_id = reader.active_book_id().unwrap();
        message(&host, &mut reader, WebToPlugin::Jump { book_id, offset: 5 });
        assert!(reader.pending_content_click.is_none());
        assert!(host.fire_timer(CONTENT_CLICK_TIMER_ID).is_none());
        assert!(reader.saved.visible);
        assert_eq!(reader.offset, 5);

        reader.handle_content_click_at(Instant::now()).unwrap();
        message(
            &host,
            &mut reader,
            WebToPlugin::ImportFile {
                name: "import.txt".into(),
                base64: STANDARD.encode(ALPHABET.repeat(4)),
            },
        );
        assert!(reader.pending_content_click.is_none());
        assert!(host.fire_timer(CONTENT_CLICK_TIMER_ID).is_none());
        reader.handle_content_click_at(Instant::now()).unwrap();
        setting(&host, "encoding", "utf-8");
        settings_changed(&host, &mut reader);
        assert!(reader.pending_content_click.is_none());
        assert!(host.fire_timer(CONTENT_CLICK_TIMER_ID).is_none());

        reader.handle_content_click_at(Instant::now()).unwrap();
        reader.deactivate();
        assert!(reader.pending_content_click.is_none());
        assert!(host.fire_timer(CONTENT_CLICK_TIMER_ID).is_none());
    }

    #[test]
    fn recent_menu_keeps_three_books_and_switches_to_their_saved_positions() {
        let host = test_host();
        let fourth = "/books/fourth.txt";
        for path in [FIRST, SECOND, THIRD, fourth] {
            host.add_external_file(path, &"1234567890".repeat(10));
        }
        host.set_setting("charsPerPage", "10");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        pick(&host, &mut reader, SECOND);
        command(&host, &mut reader, "next-page");
        command(&host, &mut reader, "next-page");
        pick(&host, &mut reader, THIRD);
        pick(&host, &mut reader, fourth);

        let recent_action = |label, path, progress| {
            StatusMenuEntry::action(label, "switch-recent")
                .with_description(progress)
                .with_argument(format!("disk:{path}"))
        };
        let menu = host.status_menu(STATUS_PROGRESS_ID);
        assert_eq!(
            menu[..5],
            [
                StatusMenuEntry::Header("Recent Books".into()),
                recent_action("✓ fourth.txt", fourth, "0.0%"),
                recent_action("third.txt", THIRD, "0.0%"),
                recent_action("second.txt", SECOND, "20.0%"),
                StatusMenuEntry::Separator,
            ]
        );
        let StatusMenuEntry::Action {
            command: action,
            argument,
            ..
        } = &menu[3]
        else {
            panic!("expected a recent book action");
        };
        command(&host, &mut reader, "toggle-visible");
        reader
            .run_command(action, &host.invocation(), argument.as_deref())
            .unwrap();
        assert!(reader.saved.visible);
        assert_eq!(last_message(&host)["bookName"], "second.txt");
        assert_eq!(last_message(&host)["currentOffset"], 20);
        command(&host, &mut reader, "next-page");
        let menu = host.status_menu(STATUS_PROGRESS_ID);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "30.0%");
        assert_eq!(
            menu[1..5],
            [
                recent_action("✓ second.txt", SECOND, "30.0%"),
                recent_action("fourth.txt", fourth, "0.0%"),
                recent_action("third.txt", THIRD, "0.0%"),
                StatusMenuEntry::Separator,
            ]
        );

        reader
            .run_command(
                "switch-recent",
                &host.invocation(),
                Some(&format!("disk:{FIRST}")),
            )
            .unwrap();
        assert_eq!(host.status_menu(STATUS_PROGRESS_ID), menu);
        assert_eq!(reader.offset, 30);
        assert_eq!(host.notifications()[0].level, NotificationLevel::Warning);
        let _reader = activate(&host);
        assert_eq!(host.status_menu(STATUS_PROGRESS_ID), menu);
    }

    #[test]
    fn recent_menu_sanitizes_labels_and_preserves_usable_arguments() {
        let host = test_host();
        let control_path = "/books/evil\nname.txt";
        let long_path = format!("/books/a{}.txt", "界".repeat(90));
        host.add_external_file(control_path, ALPHABET);
        host.add_external_file(&long_path, "A different book");
        // The picker rejects control characters, so seed a previously saved path.
        host::storage::set(
            STATE_KEY,
            &json!({
                "recent": [
                    {"source": {"DiskPath": control_path}},
                    {"source": {"DiskPath": format!("/books/{}.txt", "a".repeat(64 * 1024))}},
                ],
            })
            .to_string(),
        )
        .unwrap();
        let mut reader = activate(&host);
        pick(&host, &mut reader, &long_path);

        let menu = host.status_menu(STATUS_PROGRESS_ID);
        for (entry, expected_label, path) in [
            (
                &menu[1],
                format!("✓ a{}", "界".repeat(83)),
                long_path.as_str(),
            ),
            (&menu[2], "evil name.txt".into(), control_path),
        ] {
            let StatusMenuEntry::Action {
                label,
                command,
                argument,
                ..
            } = entry
            else {
                panic!("expected a recent book action");
            };
            assert_eq!(label, &expected_label);
            assert_eq!(command, "switch-recent");
            assert_eq!(argument.as_deref(), Some(format!("disk:{path}").as_str()));
        }
        assert_eq!(menu[3], StatusMenuEntry::Separator);
        assert_eq!(sanitize_menu_label("", "\t\n\u{85}"), "book.txt");
        assert_eq!(sanitize_menu_label("✓ ", "\t"), "✓ book.txt");
        let before_space = "a".repeat(254);
        assert_eq!(
            sanitize_menu_label("", &format!("{before_space} 界")),
            before_space
        );

        for (entry, expected_text) in [(&menu[2], ALPHABET), (&menu[1], "A different book")] {
            let StatusMenuEntry::Action {
                command, argument, ..
            } = entry
            else {
                panic!("expected a recent book action");
            };
            reader
                .run_command(command, &host.invocation(), argument.as_deref())
                .unwrap();
            assert_eq!(content(&host).text, expected_text);
        }
    }

    #[test]
    fn failed_recent_switches_keep_the_loaded_book_and_saved_state() {
        let host = test_host();
        let denied = "/private/denied.txt";
        let empty = "/Users/tester/books/empty.txt";
        host.add_external_file(SECOND, &ALPHABET.repeat(4));
        host.add_external_file(denied, ALPHABET);
        host.add_external_file(empty, "   \n\t  ");
        host::storage::set(
            STATE_KEY,
            &json!({
                "source": {"DiskPath": SECOND},
                "positions": {format!("disk:{SECOND}"): 13},
                "recent": [
                    {"source": {"DiskPath": FIRST}, "offset": 17, "total_chars": 30},
                    {"source": {"DiskPath": denied}, "offset": 5, "total_chars": 26},
                ],
            })
            .to_string(),
        )
        .unwrap();
        let mut reader = activate(&host);
        let initial_book_id = reader.active_book_id();
        let initial_items = host.status_items();
        let initial_storage = host.storage();
        for path in [FIRST, denied] {
            reader
                .run_command(
                    "switch-recent",
                    &host.invocation(),
                    Some(&format!("disk:{path}")),
                )
                .unwrap();
            assert_eq!(reader.active_book_id(), initial_book_id);
            assert_eq!(reader.offset, 13);
            assert_eq!(host.storage(), initial_storage);
            assert_eq!(host.status_items(), initial_items);
            assert!(reader.error.is_none());
        }
        assert!(host.revealed_views().is_empty());
        let notifications = host.notifications();
        assert_eq!(notifications.len(), 2);
        assert!(
            notifications
                .iter()
                .all(|note| note.level == NotificationLevel::Warning)
        );

        // A recent book that became empty/whitespace-only on disk must also be rejected without
        // disturbing the currently loaded book or saved state.
        reader.saved.recent[1] = RecentBook {
            source: BookSource::DiskPath(empty.into()),
            offset: 2,
            total_chars: 10,
        };
        reader.save();
        let storage_with_empty = host.storage();
        reader.refresh_status(true);
        let items_with_empty = host.status_items();
        reader
            .run_command(
                "switch-recent",
                &host.invocation(),
                Some(&format!("disk:{empty}")),
            )
            .unwrap();
        assert_eq!(reader.active_book_id(), initial_book_id);
        assert_eq!(reader.offset, 13);
        assert_eq!(host.storage(), storage_with_empty);
        assert_eq!(host.status_items(), items_with_empty);
        assert!(reader.error.is_none());
        let notifications = host.notifications();
        assert_eq!(notifications.len(), 3);
        assert_eq!(notifications[2].level, NotificationLevel::Warning);
        assert!(notifications[2].body.contains("empty"));

        command(&host, &mut reader, "toggle-visible");
        host.add_external_file(SECOND, "Changed on disk");
        reader
            .run_command(
                "switch-recent",
                &host.invocation(),
                Some(&format!("disk:{SECOND}")),
            )
            .unwrap();
        assert!(reader.error.is_none());
        assert!(reader.saved.visible);
        assert_eq!(reader.active_book_id(), initial_book_id);
        assert_eq!(host.status_items(), items_with_empty);
        assert_eq!(host.storage(), storage_with_empty);
        assert_eq!(last_message(&host)["bookName"], "second.txt");
        assert_eq!(last_message(&host)["currentOffset"], 13);
        assert_eq!(host.notifications().len(), 3);
    }

    #[test]
    fn missing_active_book_on_restart_keeps_recovery_visible_in_welcome_mode() {
        let host = test_host();
        let denied = "/private/denied.txt";
        host.add_external_file(denied, ALPHABET);
        host::storage::set(
            STATE_KEY,
            &json!({
                "source": {"DiskPath": FIRST},
                "visible": false,
                "recent": [{"source": {"DiskPath": denied}}],
            })
            .to_string(),
        )
        .unwrap();
        let mut reader = activate(&host);
        assert!(reader.book.is_none());
        assert!(!reader.saved.visible);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "Open TXT");
        assert!(!host.status_menu(STATUS_PROGRESS_ID).is_empty());
        host.set_locale("zh-CN");
        settings_changed(&host, &mut reader);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "选择 TXT");

        command(&host, &mut reader, "content-click");
        assert_eq!(host.revealed_views(), [DIALOG_ID]);
        assert_eq!(last_message(&host)["initialTab"], "chapters");
        assert!(reader.pending_content_click.is_none());

        let initial_storage = host.storage();
        reader
            .run_command(
                "switch-recent",
                &host.invocation(),
                Some(&format!("disk:{denied}")),
            )
            .unwrap();
        assert!(matches!(reader.error, Some(Error::Denied(_))));
        assert_eq!(last_message(&host)["permissionDenied"], true);
        assert_eq!(host.revealed_views(), [DIALOG_ID, DIALOG_ID]);
        assert_eq!(host.storage(), initial_storage);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "选择 TXT");
    }

    #[test]
    fn setting_changes_reload_the_picked_book_and_ignore_the_removed_path_setting() {
        let host = test_host();
        host.add_external_file(FIRST, ALPHABET);
        host::fs::write_bytes(SECOND, b"\xd6\xd0\xce\xc4\n=== custom\nbody").unwrap();
        host.add_external_file(THIRD, "Chapter 1\nDifferent");
        setting(&host, "encoding", "utf-8");
        let mut reader = activate(&host);
        message(&host, &mut reader, WebToPlugin::Ready);
        host.answer_next_prompt(Some(&[SECOND]));
        message(&host, &mut reader, WebToPlugin::PickFile);
        assert_eq!(last_message(&host)["bookName"], "second.txt");
        assert!(content(&host).text.starts_with('�'));

        host.answer_next_prompt(Some(&["/books/invalid.pdf"]));
        command(&host, &mut reader, "pick-file");
        assert_eq!(host.notifications().len(), 1);
        assert_eq!(last_message(&host)["bookName"], "second.txt");

        host.set_setting("charsPerPage", "-5");
        setting(&host, "encoding", "gb18030");
        setting(&host, "chapterPattern", "^=== ");
        settings_changed(&host, &mut reader);
        assert_eq!(content(&host).text, "中文 === cus");
        let state = last_message(&host);
        assert_eq!(state["initialTab"], "");
        assert_eq!(state["bookName"], "second.txt");
        assert_eq!(state["encoding"], "GB18030");
        assert_eq!(state["totalChapters"], 1);
        assert!(state.get("chapters").is_none());
        assert_eq!(
            reader.book.as_ref().unwrap().chapters[0].title,
            "=== custom"
        );

        setting(&host, "chapterPattern", "(");
        settings_changed(&host, &mut reader);
        let state = last_message(&host);
        assert!(state["error"].as_str().unwrap().contains("invalid"));
        assert!(reader.book.as_ref().unwrap().chapters[0].is_virtual);

        drop(reader);
        let mut reader = activate(&host);
        message(&host, &mut reader, WebToPlugin::Ready);
        assert_eq!(last_message(&host)["bookName"], "second.txt");

        setting(&host, "filePath", THIRD);
        settings_changed(&host, &mut reader);
        assert_eq!(last_message(&host)["bookName"], "second.txt");
    }

    #[test]
    fn dialog_ready_search_jump_and_close_follow_the_web_protocol() {
        let host = test_host();
        host.set_locale("zh-CN");
        host.add_external_file(FIRST, "序章\nFog\nChapter 2\nFOG ahead");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        assert!(matches!(
            reader
                .render(DIALOG_ID, None, &host.invocation())
                .unwrap()
                .body,
            Body::Html(_)
        ));
        assert!(matches!(
            reader.render("missing", None, &host.invocation()),
            Err(Error::NotFound(_))
        ));

        command(&host, &mut reader, "open-search");
        assert_eq!(host.revealed_views(), [DIALOG_ID]);
        message(&host, &mut reader, WebToPlugin::Ready);
        let state = last_message(&host);
        assert_eq!(state["type"], "state");
        assert_eq!(state["initialTab"], "search");
        assert_eq!(state["locale"], "zh");
        assert_eq!(state["bookName"], "first.TXT");
        let book_id = state["bookId"].as_str().unwrap().to_string();
        assert!(book_id.starts_with(&format!("disk:{FIRST}#")));
        assert_eq!(state["totalChapters"], 2);
        assert_eq!(state["currentChapterIndex"], 0);
        assert_eq!(content(&host).tooltip, None);
        assert_eq!(
            host.status_items()[STATUS_PROGRESS_ID].tooltip.as_deref(),
            Some("摸鱼阅读菜单")
        );

        message(
            &host,
            &mut reader,
            WebToPlugin::Search {
                book_id: book_id.clone(),
                request_id: 17,
                query: "  fog ".into(),
            },
        );
        let result = last_message(&host);
        assert_eq!(result["type"], "search_results");
        assert_eq!(result["bookId"], book_id);
        assert_eq!(result["requestId"], 17);
        assert_eq!(result["query"], "fog");
        assert_eq!(result["totalMatches"], 2);
        assert_eq!(result["truncated"], false);
        assert_eq!(result["items"][1]["chapterTitle"], "Chapter 2");
        assert_eq!(result["items"][1]["matched"], "FOG");
        let offset = result["items"][1]["offset"].as_u64().unwrap() as usize;

        let stale_id = format!("disk:{SECOND}");
        message(
            &host,
            &mut reader,
            WebToPlugin::Search {
                book_id: stale_id.clone(),
                request_id: 18,
                query: "fog".into(),
            },
        );
        let stale = last_message(&host);
        assert_eq!(stale["bookId"], stale_id);
        assert_eq!(stale["requestId"], 18);
        assert_eq!(stale["totalMatches"], 0);
        assert_eq!(stale["items"], json!([]));

        command(&host, &mut reader, "toggle-visible");
        let messages_before_jump = host.view_messages().len();
        let stored = host::storage::get(STATE_KEY).unwrap();
        message(
            &host,
            &mut reader,
            WebToPlugin::Jump {
                book_id: stale_id,
                offset,
            },
        );
        assert_eq!(reader.offset, 0);
        assert_eq!(host::storage::get(STATE_KEY).unwrap(), stored);
        assert_welcome_mode(&host, DEFAULT_WELCOME_TEXT);
        assert_eq!(host.view_messages().len(), messages_before_jump);

        message(
            &host,
            &mut reader,
            WebToPlugin::Jump {
                book_id: book_id.clone(),
                offset,
            },
        );
        assert_eq!(content(&host).text, "FOG ahead");
        assert_eq!(host.view_messages().len(), messages_before_jump + 1);
        assert_eq!(
            last_message(&host),
            json!({
                "type": "jump_ack", "bookId": book_id, "offset": offset,
            })
        );
        message(
            &host,
            &mut reader,
            WebToPlugin::Jump {
                book_id,
                offset: usize::MAX,
            },
        );
        assert_eq!(content(&host).text, "d");
        assert_eq!(last_message(&host)["offset"], 25);

        reader
            .handle(
                DIALOG_ID,
                ViewEvent::Other {
                    kind: "closed".into(),
                    data: "{}".into(),
                },
                &host.invocation(),
            )
            .unwrap();
        command(&host, &mut reader, "open-search");
        message(&host, &mut reader, WebToPlugin::OpenSettings);
        assert_eq!(host.opened_settings(), [None]);
        // Updates still post cleanly after a close event (so another open window's dialog stays in sync).
        let message_count = host.view_messages().len();
        host.set_setting("charsPerPage", "15");
        settings_changed(&host, &mut reader);
        assert_eq!(host.view_messages().len(), message_count + 1);
        message(&host, &mut reader, WebToPlugin::Ready);
        assert_eq!(last_message(&host)["initialTab"], "search");
        command(&host, &mut reader, "open-chapters");
        assert_eq!(last_message(&host)["initialTab"], "chapters");
        drop(reader);
        let _reader = activate(&host);
        assert_eq!(content(&host).text, "d");
    }

    #[test]
    fn chapter_pages_keep_every_fixed_slot_within_the_json_budget() {
        let host = test_host();
        let long_title = "\u{1}😀\\\"".repeat(420);
        let mut text = format!("Heading {}\n", "字".repeat(MAX_CHAPTER_PAGE_BYTES / 2));
        for index in 1..2401 {
            let title = if index < MAX_CHAPTER_PAGE_SIZE {
                &long_title
            } else {
                "Needle"
            };
            text.push_str(&format!("Heading {index} {title}\n"));
        }
        host.add_external_file(FIRST, &text);
        setting(&host, "chapterPattern", "^Heading ");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        message(&host, &mut reader, WebToPlugin::Ready);
        let state = last_message(&host);
        let book_id = state["bookId"].as_str().unwrap();
        assert_eq!(state["totalChapters"], 2401);
        assert!(state.get("chapters").is_none());
        assert!(host.view_messages().last().unwrap().1.len() < 1024);

        for (request_id, filter, page, size) in [
            (1, "", 0, usize::MAX),
            (2, "", 1, 0),
            (3, "  nEEDLe  ", 2, 5),
            (4, "", usize::MAX, 1),
            (5, "", 0, 1),
        ] {
            message(
                &host,
                &mut reader,
                WebToPlugin::ListChapters {
                    book_id: book_id.into(),
                    request_id,
                    filter: filter.into(),
                    page,
                    page_size: size,
                },
            );
            let page_data = last_message(&host);
            let items = page_data["items"].as_array().unwrap();
            let payload_len = host.view_messages().last().unwrap().1.len();
            assert!(payload_len <= MAX_CHAPTER_PAGE_BYTES);
            assert_eq!(page_data["bookId"], book_id);
            assert_eq!(page_data["requestId"], request_id);
            assert_eq!(page_data["totalChapters"], 2401);
            assert_eq!(page_data["hasMore"], request_id != 4);
            match request_id {
                1 => {
                    assert_eq!(page_data["pageSize"], MAX_CHAPTER_PAGE_SIZE);
                    assert_eq!(items.len(), MAX_CHAPTER_PAGE_SIZE);
                    assert_eq!(items.last().unwrap()["index"], MAX_CHAPTER_PAGE_SIZE - 1);
                    assert!(
                        items[0]["title"]
                            .as_str()
                            .unwrap()
                            .starts_with("Heading 字")
                    );
                    assert!(items[1]["title"].as_str().unwrap().len() < long_title.len());
                }
                2 => {
                    assert_eq!(page_data["pageSize"], DEFAULT_CHAPTER_PAGE_SIZE);
                    assert_eq!(items.len(), DEFAULT_CHAPTER_PAGE_SIZE);
                    assert_eq!(items[0]["index"], DEFAULT_CHAPTER_PAGE_SIZE);
                }
                3 => {
                    assert_eq!(page_data["totalFiltered"], 2201);
                    assert_eq!(items.len(), 5);
                    assert_eq!(items[0]["index"], 210);
                }
                4 => assert!(items.is_empty()),
                5 => {
                    assert_eq!(items.len(), 1);
                    assert!(
                        items[0]["title"]
                            .as_str()
                            .unwrap()
                            .starts_with("Heading 字")
                    );
                }
                _ => unreachable!(),
            }
        }
        for book in [&mut reader, &mut FishReader::default()] {
            message(
                &host,
                book,
                WebToPlugin::ListChapters {
                    book_id: "disk:stale.txt".into(),
                    request_id: 6,
                    filter: String::new(),
                    page: 0,
                    page_size: 0,
                },
            );
            assert_eq!(
                last_message(&host),
                json!({
                    "type": "chapters_page",
                    "bookId": "disk:stale.txt",
                    "requestId": 6,
                    "filter": "",
                    "page": 0,
                    "pageSize": DEFAULT_CHAPTER_PAGE_SIZE,
                    "totalFiltered": 0,
                    "totalChapters": 0,
                    "hasMore": false,
                    "items": [],
                })
            );
        }
    }

    #[test]
    fn denied_paths_degrade_gracefully_and_private_imports_survive_settings_changes() {
        let host = MockHost::install().with_capabilities(&["storage", "events"]);
        host.add_external_file(FIRST, ALPHABET);
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "Open TXT");
        assert!(host.notifications().is_empty());
        command(&host, &mut reader, "open-chapters");
        message(&host, &mut reader, WebToPlugin::Ready);
        let state = last_message(&host);
        assert_eq!(state["permissionDenied"], true);
        assert!(state["error"].as_str().unwrap().contains("import"));
        message(&host, &mut reader, WebToPlugin::OpenPermissions);
        assert_eq!(host.opened_permissions(), 1);

        let text = format!("Chapter 1\n{}", ALPHABET.repeat(3));
        message(
            &host,
            &mut reader,
            WebToPlugin::ImportFile {
                name: "import.TXT".into(),
                base64: STANDARD.encode(&text),
            },
        );
        let state = last_message(&host);
        assert_eq!(state["permissionDenied"], false);
        assert_eq!(state["error"], Value::Null);
        assert_eq!(state["sourceLabel"], "Imported copy");
        assert_eq!(state["bookName"], "import.TXT");
        let hash = content_hash(text.as_bytes());
        assert!(
            state["bookId"]
                .as_str()
                .unwrap()
                .starts_with(&format!("imported:{hash:016x}#"))
        );
        let path = format!(
            "{}/imported-{hash:016x}.txt",
            host::fs::plugin_dir().unwrap()
        );
        assert_eq!(host::fs::read_bytes(&path).unwrap(), text.as_bytes());
        command(&host, &mut reader, "next-page");
        assert_eq!(last_message(&host)["currentOffset"], 30);

        for (name, base64) in [
            ("wrong.md", STANDARD.encode("text")),
            ("bad.txt", "%".into()),
            (
                "oversized.txt",
                STANDARD.encode(vec![b'x'; MAX_BOOK_BYTES + 1]),
            ),
        ] {
            message(
                &host,
                &mut reader,
                WebToPlugin::ImportFile {
                    name: name.into(),
                    base64,
                },
            );
            let notice = last_message(&host);
            assert_eq!(notice["type"], "notice");
            assert_eq!(notice["level"], "error");
            assert_eq!(host::fs::read_bytes(&path).unwrap(), text.as_bytes());
        }
        host.set_setting("charsPerPage", "20");
        settings_changed(&host, &mut reader);
        assert_eq!(last_message(&host)["bookName"], "import.TXT");
        drop(reader);

        let mut reader = activate(&host);
        message(&host, &mut reader, WebToPlugin::Ready);
        assert_eq!(last_message(&host)["currentOffset"], 30);
        assert_eq!(last_message(&host)["bookName"], "import.TXT");
        pick(&host, &mut reader, SECOND);
        assert_eq!(last_message(&host)["permissionDenied"], true);
    }

    #[test]
    fn imports_with_the_same_name_keep_independent_positions_and_reject_invalid_text() {
        let host = test_host();
        let mut reader = activate(&host);
        message(&host, &mut reader, WebToPlugin::Ready);
        let import = |reader: &mut FishReader, bytes: &[u8]| {
            message(
                &host,
                reader,
                WebToPlugin::ImportFile {
                    name: "novel.txt".into(),
                    base64: STANDARD.encode(bytes),
                },
            );
        };
        let first = ALPHABET.repeat(4);
        let second = "0123456789".repeat(10);
        import(&mut reader, first.as_bytes());
        let first_id = last_message(&host)["bookId"].as_str().unwrap().to_string();
        assert!(
            first_id.starts_with(&format!("imported:{:016x}#", content_hash(first.as_bytes())))
        );
        command(&host, &mut reader, "next-page");
        assert_eq!(reader.offset, 30);

        import(&mut reader, second.as_bytes());
        let second_id = last_message(&host)["bookId"].as_str().unwrap().to_string();
        assert_ne!(first_id, second_id);
        assert_eq!(reader.offset, 0);
        command(&host, &mut reader, "next-page");
        command(&host, &mut reader, "next-page");
        assert_eq!(reader.offset, 60);

        import(&mut reader, first.as_bytes());
        assert!(
            last_message(&host)["bookId"]
                .as_str()
                .unwrap()
                .starts_with(&format!("imported:{:016x}#", content_hash(first.as_bytes())))
        );
        assert_eq!(last_message(&host)["currentOffset"], 30);
        let stored = host::storage::get(STATE_KEY).unwrap();
        let status = host.status_items();
        let plugin_dir = host::fs::plugin_dir().unwrap();
        let invalid = b"\xef\xbb\xbf\xff";
        import(&mut reader, invalid);
        let notice = last_message(&host);
        assert_eq!(notice["type"], "notice");
        assert_eq!(notice["level"], "error");
        assert_eq!(reader.offset, 30);
        assert_eq!(host.status_items(), status);
        assert_eq!(host::storage::get(STATE_KEY).unwrap(), stored);
        assert!(
            host::fs::read_bytes(&format!(
                "{plugin_dir}/imported-{:016x}.txt",
                content_hash(invalid)
            ))
            .is_err()
        );
        for text in [&first, &second] {
            let hash = content_hash(text.as_bytes());
            let path = format!("{plugin_dir}/imported-{hash:016x}.txt");
            assert_eq!(host::fs::read_bytes(&path).unwrap(), text.as_bytes());
        }

        import(&mut reader, second.as_bytes());
        assert!(
            last_message(&host)["bookId"]
                .as_str()
                .unwrap()
                .starts_with(&format!("imported:{:016x}#", content_hash(second.as_bytes())))
        );
        assert_eq!(last_message(&host)["currentOffset"], 60);
    }

    #[test]
    fn restores_a_legacy_import_and_migrates_its_saved_position() {
        let host = test_host();
        let path = format!("{}/imported.txt", host::fs::plugin_dir().unwrap());
        host::fs::write_bytes(&path, ALPHABET.as_bytes()).unwrap();
        host::storage::set(
            STATE_KEY,
            &json!({
                "source": {"Imported": {"name": "legacy.txt", "path": path}},
                "positions": {"import:legacy.txt": 12},
                "file_path": "/books/obsolete.txt",
            })
            .to_string(),
        )
        .unwrap();

        let mut reader = activate(&host);
        message(&host, &mut reader, WebToPlugin::Ready);
        let book_id = format!("imported:{:016x}", content_hash(ALPHABET.as_bytes()));
        assert!(
            last_message(&host)["bookId"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{book_id}#"))
        );
        assert_eq!(last_message(&host)["currentOffset"], 12);
        let saved: SavedState =
            serde_json::from_str(&host::storage::get(STATE_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(saved.positions.get(&book_id), Some(&12));
        assert_eq!(saved.positions.get("import:legacy.txt"), None);
        assert_eq!(saved.recent.len(), 1);
        assert_eq!(saved.recent[0].source.book_id(), book_id);
        assert_eq!(saved.recent[0].offset, 12);
    }

    #[test]
    fn switches_to_a_legacy_recent_import_and_replaces_its_old_id() {
        let host = test_host();
        let path = format!("{}/imported.txt", host::fs::plugin_dir().unwrap());
        host::fs::write_bytes(&path, ALPHABET.as_bytes()).unwrap();
        host::storage::set(
            STATE_KEY,
            &json!({
                "recent": [
                    {"source": {"Imported": {"name": "legacy.txt", "path": path}}, "offset": 12},
                    {"source": {"DiskPath": FIRST}},
                ],
            })
            .to_string(),
        )
        .unwrap();
        let mut reader = activate(&host);
        reader
            .run_command(
                "switch-recent",
                &host.invocation(),
                Some("import:legacy.txt"),
            )
            .unwrap();

        assert_eq!(reader.offset, 12);
        let recent = &reader.saved.recent;
        assert_eq!(recent.len(), 2);
        assert_eq!(
            recent[0].source.book_id(),
            format!("imported:{:016x}", content_hash(ALPHABET.as_bytes()))
        );
        assert_eq!(recent[0].total_chars, ALPHABET.len());
        assert_eq!(recent[1].source.book_id(), format!("disk:{FIRST}"));
        assert_eq!(recent[1].progress(), 0.0);
    }

    #[test]
    fn encoding_reload_bumps_book_revision_and_caps_oversized_search_replies() {
        let host = test_host();
        let huge_heading = format!("Heading {}\n", "标".repeat(20_000));
        let body = format!("{huge_heading}{}", "needle ".repeat(220));
        host.add_external_file(FIRST, &body);
        setting(&host, "chapterPattern", "^Heading ");
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        message(&host, &mut reader, WebToPlugin::Ready);
        let first_rev_id = last_message(&host)["bookId"].as_str().unwrap().to_string();

        // Huge custom heading titles must never blow past the 512 KiB dialog budget.
        message(
            &host,
            &mut reader,
            WebToPlugin::Search {
                book_id: first_rev_id.clone(),
                request_id: 1,
                query: "needle".into(),
            },
        );
        let (_, raw_search) = host.view_messages().last().unwrap().clone();
        assert!(raw_search.len() <= MAX_CHAPTER_PAGE_BYTES);
        let parsed: Value = serde_json::from_str(&raw_search).unwrap();
        assert_eq!(parsed["type"], "search_results");
        assert_eq!(parsed["truncated"], true);
        assert!(parsed["items"][0]["chapterTitle"].as_str().unwrap().chars().count() <= 120);

        // Changing encoding reloads the same path with a new revision so stale jumps are rejected.
        setting(&host, "encoding", "utf-8");
        settings_changed(&host, &mut reader);
        let second_rev_id = last_message(&host)["bookId"].as_str().unwrap().to_string();
        assert_ne!(first_rev_id, second_rev_id);

        let before = host.view_messages().len();
        message(
            &host,
            &mut reader,
            WebToPlugin::Jump {
                book_id: first_rev_id,
                offset: 50,
            },
        );
        assert_eq!(reader.offset, 0);
        assert_eq!(host.view_messages().len(), before);
    }

    #[test]
    fn storage_failures_leave_the_reader_usable_for_the_current_instance() {
        let host = MockHost::install().with_capabilities(&["events", "fs.read:/books"]);
        host.add_external_file(FIRST, &ALPHABET.repeat(4));
        let mut reader = activate(&host);
        pick(&host, &mut reader, FIRST);
        assert_eq!(content(&host).text, format!("{ALPHABET}ABCD"));
        command(&host, &mut reader, "next-page");
        assert_eq!(content(&host).text, "EFGHIJKLMNOPQRSTUVWXYZABCDEFGH");
        command(&host, &mut reader, "toggle-visible");
        assert_welcome_mode(&host, DEFAULT_WELCOME_TEXT);
        assert!(
            host.logs()
                .iter()
                .any(|(_, message)| message.contains("Could not save"))
        );
    }
}

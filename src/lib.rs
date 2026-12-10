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
    ChapterDto, DEFAULT_CHAPTER_PAGE_SIZE, DIALOG_ID, MAX_BOOK_BYTES, MAX_CHAPTER_PAGE_BYTES,
    MAX_CHAPTER_PAGE_SIZE, PluginToWeb, STATUS_CONTENT_ID, STATUS_PROGRESS_ID, WebToPlugin,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const STATE_KEY: &str = "reader-state";

#[derive(Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct SavedState {
    source: Option<BookSource>,
    file_path: String,
    positions: HashMap<String, usize>,
    visible: bool,
}

impl Default for SavedState {
    fn default() -> Self {
        Self {
            source: None,
            file_path: String::new(),
            positions: HashMap::new(),
            visible: true,
        }
    }
}

#[derive(Default)]
struct FishReader {
    saved: SavedState,
    book: Option<Book>,
    error: Option<Error>,
    offset: usize,
    max_chars: usize,
    encoding: String,
    chapter_pattern: String,
    book_revision: u64,
    initial_tab: Option<&'static str>,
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
        let file_path = host::setting_string("filePath").unwrap_or_default();
        let encoding = host::setting_string("encoding").unwrap_or_else(|| "auto".into());
        let chapter_pattern = host::setting_string("chapterPattern").unwrap_or_default();
        self.max_chars = chars_per_page(
            host::setting("charsPerPage")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
        );

        let path_changed = self.saved.file_path != file_path;
        let reload = path_changed
            || self.encoding != encoding
            || self.chapter_pattern != chapter_pattern
            || (self.book.is_none() && self.saved.source.is_some());
        self.encoding = encoding;
        self.chapter_pattern = chapter_pattern;

        if path_changed {
            let path = file_path.trim();
            self.saved.source = (!path.is_empty()).then(|| BookSource::DiskPath(path.into()));
            self.saved.file_path = file_path;
            self.save();
        }
        if reload {
            self.reload_book();
        }
    }

    fn reload_book(&mut self) {
        self.book = None;
        self.error = None;
        self.offset = 0;
        self.book_revision = self.book_revision.wrapping_add(1);
        let Some(source) = &self.saved.source else {
            return;
        };
        let result = validate_name(source.name())
            .map_err(book_error)
            .and_then(|()| host::fs::read_bytes(source.path()))
            .and_then(|bytes| self.load(source.name(), &bytes).map(|book| (book, bytes)));
        match result {
            Ok((book, bytes)) => {
                if let Some(source) = &mut self.saved.source
                    && let BookSource::Imported {
                        name,
                        hash: hash @ None,
                        ..
                    } = source
                {
                    let old_key = format!("import:{name}");
                    *hash = Some(content_hash(&bytes));
                    if let Some(offset) = self.saved.positions.remove(&old_key) {
                        self.saved
                            .positions
                            .entry(source.book_id())
                            .or_insert(offset);
                    }
                    self.save();
                }
                self.set_book(book);
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn load(&self, name: &str, bytes: &[u8]) -> Result<Book, Error> {
        Book::load(name, bytes, &self.encoding, &self.chapter_pattern).map_err(book_error)
    }

    fn set_book(&mut self, book: Book) {
        let offset = self
            .saved
            .source
            .as_ref()
            .and_then(|source| {
                self.saved.positions.get(&source.book_id()).or_else(|| {
                    if let BookSource::DiskPath(path) = source {
                        self.saved.positions.get(&format!("disk:{path}"))
                    } else {
                        None
                    }
                })
            })
            .copied()
            .unwrap_or(0);
        self.offset = offset.min(book.total_chars.saturating_sub(1));
        self.book = Some(book);
        self.book_revision = self.book_revision.wrapping_add(1);
        self.error = None;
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
        self.save();
    }

    fn page(&mut self, forward: bool) -> Result<(), Error> {
        if !self.saved.visible {
            return Ok(());
        }
        let Some(book) = self.book.as_ref().filter(|book| book.total_chars > 0) else {
            return self.open_dialog("chapters");
        };
        let offset = if forward {
            book.next_offset(self.offset, self.max_chars)
        } else {
            book.prev_offset(self.offset, self.max_chars)
        };
        if offset != self.offset {
            self.set_offset(offset);
            self.refresh_status();
            self.update_dialog();
        }
        Ok(())
    }

    fn refresh_status(&self) {
        if !self.saved.visible {
            host::remove_status_item(STATUS_CONTENT_ID);
            host::remove_status_item(STATUS_PROGRESS_ID);
            return;
        }
        let zh = chinese_locale();
        let (text, tooltip, command) =
            if let Some(book) = self.book.as_ref().filter(|book| book.total_chars > 0) {
                let hint = tr(zh, "Click for next page", "点击翻到下一页");
                let tooltip = book.chapter_at(self.offset).map_or_else(
                    || hint.into(),
                    |chapter| format!("{} · {hint}", chapter.title),
                );
                (
                    book.page_at(self.offset, self.max_chars),
                    tooltip,
                    "next-page",
                )
            } else {
                let hint = if self.book.is_some() {
                    tr(zh, "This TXT file is empty.", "此 TXT 文件没有正文。")
                } else {
                    tr(
                        zh,
                        "Click to choose or import a TXT book",
                        "点击选择或导入 TXT 小说",
                    )
                };
                (
                    tr(zh, "Fish Reader", "摸鱼阅读"),
                    self.error_message(zh).unwrap_or_else(|| hint.into()),
                    "open-chapters",
                )
            };
        host::set_status_item(
            STATUS_CONTENT_ID,
            &StatusItem {
                text: text.into(),
                tooltip: Some(tooltip),
                command: Some(command.into()),
            },
        );

        let progress = StatusItem {
            text: self.book.as_ref().map_or_else(
                || "TXT".into(),
                |book| format!("{:.1}%", book.progress_at(self.offset)),
            ),
            tooltip: Some(tr(zh, "Fish Reader menu", "摸鱼阅读菜单").into()),
            command: Some("open-chapters".into()),
        };
        let menu = [
            StatusMenuEntry::action(tr(zh, "Previous Page", "上一页"), "prev-page"),
            StatusMenuEntry::action(tr(zh, "Next Page", "下一页"), "next-page"),
            StatusMenuEntry::Separator,
            StatusMenuEntry::action(tr(zh, "Browse Chapters", "查看章节目录"), "open-chapters"),
            StatusMenuEntry::action(tr(zh, "Search Book", "搜索小说正文"), "open-search"),
            StatusMenuEntry::action(
                tr(zh, "Choose Local TXT File", "选择本地 TXT 文件"),
                "pick-file",
            ),
            StatusMenuEntry::Separator,
            StatusMenuEntry::action(
                tr(zh, "Toggle Visibility", "隐藏/显示底栏"),
                "toggle-visible",
            ),
            StatusMenuEntry::action(tr(zh, "Open Settings", "打开设置"), "open-settings"),
        ];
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

    fn open_dialog(&mut self, tab: &'static str) -> Result<(), Error> {
        self.initial_tab = Some(tab);
        if matches!(self.error, Some(Error::Denied(_))) {
            self.reload_book();
            self.refresh_status();
        }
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

    fn pick_file(&mut self) -> Result<(), Error> {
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
        self.save();
        self.refresh_status();
        if self.error.is_some() {
            self.open_dialog("chapters")?;
        } else {
            self.update_dialog();
        }
        Ok(())
    }

    fn import_file(&mut self, name: String, base64: String) -> Result<(), Error> {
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
        self.saved.source = Some(BookSource::Imported {
            name,
            path,
            hash: Some(hash),
        });
        self.set_book(book);
        self.save();
        self.refresh_status();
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

fn serialize_message(message: &PluginToWeb) -> Result<String, Error> {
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
        self.refresh_status();
        Ok(())
    }

    fn run_command(
        &mut self,
        id: &str,
        _ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "next-page" => self.page(true)?,
            "prev-page" => self.page(false)?,
            "toggle-visible" => {
                self.saved.visible = !self.saved.visible;
                self.save();
                self.refresh_status();
            }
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
        Ok(None)
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        let settings_changed = EventKind::SettingsChanged.name();
        if events
            .iter()
            .any(|event| matches!(event, Event::Other { kind, .. } if kind == settings_changed))
        {
            self.read_settings();
            self.refresh_status();
            self.update_dialog();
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
        if view != DIALOG_ID {
            return Err(Error::NotFound(view.into()));
        }
        Ok(View::new(Body::Html(
            include_str!("../web/index.html").into(),
        )))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, _ctx: &Invocation) -> Result<(), Error> {
        if view != DIALOG_ID {
            return Err(Error::NotFound(view.into()));
        }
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
                let Some(book) = self.matching_book(&book_id) else {
                    return Ok(());
                };
                let offset = offset.min(book.total_chars.saturating_sub(1));
                self.saved.visible = true;
                self.set_offset(offset);
                self.refresh_status();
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

    #[test]
    fn activates_without_a_book_and_registers_the_status_menu() {
        let host = test_host();
        let mut reader = activate(&host);
        assert!(host.subscriptions().contains(&EventKind::SettingsChanged));
        assert_eq!(content(&host).command.as_deref(), Some("open-chapters"));
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "TXT");
        let menu = host.status_menu(STATUS_PROGRESS_ID);
        assert_eq!(menu.len(), 9);
        assert_eq!(menu[2], StatusMenuEntry::Separator);
        assert_eq!(menu[6], StatusMenuEntry::Separator);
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
                "prev-page",
                "next-page",
                "open-chapters",
                "open-search",
                "pick-file",
                "toggle-visible",
                "open-settings"
            ]
        );

        command(&host, &mut reader, "next-page");
        assert_eq!(host.revealed_views(), [DIALOG_ID]);
        assert_eq!(last_message(&host)["initialTab"], "chapters");
        message(&host, &mut reader, WebToPlugin::Ready);
        assert_eq!(last_message(&host)["initialTab"], "chapters");
        command(&host, &mut reader, "open-settings");
        assert_eq!(host.opened_settings(), [None]);
    }

    #[test]
    fn turns_pages_and_restores_positions_for_each_book_on_reactivation() {
        let host = test_host();
        host.add_external_file(FIRST, &ALPHABET.repeat(4));
        host.add_external_file(SECOND, &"0123456789".repeat(9));
        setting(&host, "filePath", FIRST);
        host.set_setting("charsPerPage", "10");
        let mut reader = activate(&host);

        assert_eq!(content(&host).text, "ABCDEFGHIJ");
        assert_eq!(content(&host).command.as_deref(), Some("next-page"));
        assert!(content(&host).tooltip.unwrap().contains("Section 1"));
        command(&host, &mut reader, "next-page");
        assert_eq!(content(&host).text, "KLMNOPQRST");
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "9.6%");
        command(&host, &mut reader, "next-page");
        command(&host, &mut reader, "prev-page");
        assert_eq!(content(&host).text, "KLMNOPQRST");

        setting(&host, "filePath", SECOND);
        settings_changed(&host, &mut reader);
        command(&host, &mut reader, "next-page");
        command(&host, &mut reader, "next-page");
        drop(reader);

        let mut reader = activate(&host);
        message(&host, &mut reader, WebToPlugin::Ready);
        assert_eq!(last_message(&host)["currentOffset"], 20);
        setting(&host, "filePath", FIRST);
        settings_changed(&host, &mut reader);
        assert_eq!(content(&host).text, "KLMNOPQRST");
        assert_eq!(last_message(&host)["currentOffset"], 10);
    }

    #[test]
    fn stealth_removes_both_items_survives_reactivation_and_ignores_page_keys() {
        assert!(!include_str!("../plugin.toml").contains("[[contributes.statusBar]]"));
        let host = test_host();
        host.add_external_file(FIRST, &ALPHABET.repeat(4));
        setting(&host, "filePath", FIRST);
        let mut reader = activate(&host);
        let initial = host.status_items();
        assert_eq!(initial.len(), 2);

        command(&host, &mut reader, "toggle-visible");
        assert!(host.status_items().is_empty());
        command(&host, &mut reader, "next-page");
        assert!(host.status_items().is_empty());
        drop(reader);

        let mut reader = activate(&host);
        assert!(host.status_items().is_empty());
        command(&host, &mut reader, "toggle-visible");
        assert_eq!(host.status_items(), initial);
        assert_eq!(host.status_menu(STATUS_PROGRESS_ID).len(), 9);
    }

    #[test]
    fn setting_changes_apply_without_replacing_a_picked_path_until_file_path_changes() {
        let host = test_host();
        host.add_external_file(FIRST, ALPHABET);
        host::fs::write_bytes(SECOND, b"\xd6\xd0\xce\xc4\n=== custom\nbody").unwrap();
        host.add_external_file(THIRD, "Chapter 1\nDifferent");
        setting(&host, "filePath", FIRST);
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
        assert_eq!(last_message(&host)["bookName"], "third.txt");
        setting(&host, "filePath", "");
        settings_changed(&host, &mut reader);
        assert_eq!(last_message(&host)["bookName"], Value::Null);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "TXT");
    }

    #[test]
    fn dialog_ready_search_jump_and_close_follow_the_web_protocol() {
        let host = test_host();
        host.set_locale("zh-CN");
        host.add_external_file(FIRST, "序章\nFog\nChapter 2\nFOG ahead");
        setting(&host, "filePath", FIRST);
        let mut reader = activate(&host);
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
        assert!(content(&host).tooltip.unwrap().contains("点击翻到下一页"));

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
        assert!(host.status_items().is_empty());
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
        setting(&host, "filePath", FIRST);
        setting(&host, "chapterPattern", "^Heading ");
        let mut reader = activate(&host);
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
        setting(&host, "filePath", FIRST);
        let mut reader = activate(&host);
        assert_eq!(host.status_items()[STATUS_PROGRESS_ID].text, "TXT");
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
        setting(&host, "filePath", SECOND);
        settings_changed(&host, &mut reader);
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
    }

    #[test]
    fn encoding_reload_bumps_book_revision_and_caps_oversized_search_replies() {
        let host = test_host();
        let huge_heading = format!("Heading {}\n", "标".repeat(20_000));
        let body = format!("{huge_heading}{}", "needle ".repeat(220));
        host.add_external_file(FIRST, &body);
        setting(&host, "filePath", FIRST);
        setting(&host, "chapterPattern", "^Heading ");
        let mut reader = activate(&host);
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
        setting(&host, "filePath", FIRST);
        let mut reader = activate(&host);
        assert_eq!(content(&host).text, format!("{ALPHABET}ABCD"));
        command(&host, &mut reader, "next-page");
        assert_eq!(content(&host).text, "EFGHIJKLMNOPQRSTUVWXYZABCDEFGH");
        command(&host, &mut reader, "toggle-visible");
        assert!(host.status_items().is_empty());
        assert!(
            host.logs()
                .iter()
                .any(|(_, message)| message.contains("Could not save"))
        );
    }
}

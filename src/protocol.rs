use serde::{Deserialize, Serialize};

pub const DIALOG_ID: &str = "reader-dialog";
pub const OVERLAY_ID: &str = "reader-overlay";
pub const OVERLAY_CONTEXT_KEY: &str = "overlay";
pub const DEFAULT_OVERLAY_ANCHOR: &str = "top-center";
pub const OVERLAY_ANCHORS: [&str; 9] = [
    "top-left",
    "top-center",
    "top-right",
    "middle-left",
    "center",
    "middle-right",
    "bottom-left",
    "bottom-center",
    "bottom-right",
];
pub const STATUS_PREV_ID: &str = "reader-1-prev";
pub const STATUS_CONTENT_ID: &str = "reader-2-content";
pub const STATUS_NEXT_ID: &str = "reader-3-next";
pub const STATUS_PROGRESS_ID: &str = "reader-4-progress";
pub const BLANK_ZONE_TEXT: &str = "\u{00A0}\u{00A0}";
pub const DEFAULT_WELCOME_TEXT: &str = "Compiling...";
pub const DEFAULT_OVERLAY_COLOR: &str = "#8c929a";
pub const DEFAULT_OVERLAY_OPACITY: f64 = 0.85;
pub const MIN_OVERLAY_OPACITY: f64 = 0.1;
pub const MAX_OVERLAY_OPACITY: f64 = 1.0;
pub const MAX_RECENT_BOOKS: usize = 3;
pub const DOUBLE_CLICK_WINDOW_MS: u64 = 200;
// OpenIDEA `host::schedule` enforces a 250 ms minimum timer delay.
pub const STATUS_CLICK_TIMER_MS: u32 = 250;
pub const MAX_STATUS_BYTES: usize = 128;
pub const MAX_BOOK_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SEARCH_RESULTS: usize = 200;
pub const DEFAULT_CHAPTER_PAGE_SIZE: usize = 200;
pub const MAX_CHAPTER_PAGE_SIZE: usize = 200;
pub const MAX_CHAPTER_PAGE_BYTES: usize = 512 * 1024;

/// Messages sent from `web/index.html` to the Rust plugin via `openidea.postMessage`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WebToPlugin {
    Ready,
    #[serde(rename_all = "camelCase")]
    ListChapters {
        book_id: String,
        request_id: u64,
        filter: String,
        page: usize,
        page_size: usize,
    },
    #[serde(rename_all = "camelCase")]
    Jump {
        book_id: String,
        offset: usize,
    },
    #[serde(rename_all = "camelCase")]
    Search {
        book_id: String,
        request_id: u64,
        query: String,
    },
    ImportFile {
        name: String,
        base64: String,
    },
    PickFile,
    OpenSettings,
    OpenPermissions,
}

/// A chapter entry rendered in the dialog's chapter list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterDto {
    pub index: usize,
    pub title: String,
    pub offset: usize,
    pub is_virtual: bool,
}

/// A single full-text search hit returned to the dialog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHitDto {
    pub offset: usize,
    pub chapter_title: String,
    pub before: String,
    pub matched: String,
    pub after: String,
    pub progress_percent: f64,
}

/// Messages sent from the Rust plugin to `web/index.html` via `host::post_view_message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginToWeb {
    #[serde(rename_all = "camelCase")]
    State {
        initial_tab: String,
        locale: String,
        book_id: Option<String>,
        book_name: Option<String>,
        source_label: Option<String>,
        encoding: Option<String>,
        total_chars: usize,
        current_offset: usize,
        progress_percent: f64,
        total_chapters: usize,
        current_chapter_index: Option<usize>,
        error: Option<String>,
        permission_denied: bool,
    },
    #[serde(rename_all = "camelCase")]
    ChaptersPage {
        book_id: String,
        request_id: u64,
        filter: String,
        page: usize,
        page_size: usize,
        total_filtered: usize,
        total_chapters: usize,
        has_more: bool,
        items: Vec<ChapterDto>,
    },
    #[serde(rename_all = "camelCase")]
    SearchResults {
        book_id: String,
        request_id: u64,
        query: String,
        total_matches: usize,
        truncated: bool,
        items: Vec<SearchHitDto>,
    },
    #[serde(rename_all = "camelCase")]
    JumpAck {
        book_id: String,
        offset: usize,
    },
    #[serde(rename_all = "camelCase")]
    Notice {
        level: String,
        message: String,
    },
}

/// Messages sent from `web/overlay.html` to the Rust plugin via `openidea.postMessage`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OverlayToPlugin {
    Ready,
    Sync { revision: u64 },
    SetAnchor { anchor: String },
    PrevPage,
    NextPage,
    ToggleWelcome,
    OpenDialog,
}

pub fn is_valid_overlay_anchor(anchor: &str) -> bool {
    OVERLAY_ANCHORS.contains(&anchor)
}

/// Messages sent from the Rust plugin to `web/overlay.html` via `host::post_view_message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginToOverlay {
    #[serde(rename_all = "camelCase")]
    State {
        revision: u64,
        locale: String,
        anchor: String,
        text: String,
        has_book: bool,
        welcome_mode: bool,
        font_color: String,
        opacity: f64,
    },
}

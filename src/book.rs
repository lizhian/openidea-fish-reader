use crate::protocol::{
    ChapterDto, MAX_BOOK_BYTES, MAX_SEARCH_RESULTS, MAX_STATUS_BYTES, SearchHitDto,
};
use encoding_rs::{BIG5, Encoding, GB18030, GBK, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use regex::{Regex, RegexBuilder};
use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::LazyLock;

const INDEX_STEP: usize = 64;
const VIRTUAL_CHAPTER_CHARS: usize = 5000;

static BUILTIN_CHAPTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:第[零〇一二三四五六七八九十百千万两0-9]+[章回节卷集部篇]|",
        r"序章|楔子|引子|前言|尾声|终章|后记|番外)(?:[\s:：].*)?$",
        r"|(?i:^(?:chapter\s+(?:[0-9]+|[ivxlcdm]+)|",
        r"(?:prologue|epilogue)(?:\s+(?:[0-9]+|[ivxlcdm]+))?)(?:[\s:.—–-].*)?$)"
    ))
    .expect("built-in chapter regex")
});

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BookError {
    Extension,
    Size,
    Encoding,
}

pub(crate) fn validate_name(name: &str) -> Result<(), BookError> {
    match name.rsplit_once('.') {
        Some((_, ext)) if ext.eq_ignore_ascii_case("txt") => Ok(()),
        _ => Err(BookError::Extension),
    }
}

pub(crate) fn validate_size(size: usize) -> Result<(), BookError> {
    if size <= MAX_BOOK_BYTES {
        Ok(())
    } else {
        Err(BookError::Size)
    }
}

pub(crate) fn chars_per_page(value: i64) -> usize {
    value.clamp(10, 40) as usize
}

pub(crate) struct Book {
    text: String,
    // A sparse index bounds each lookup to 63 scalars without an entry for every character.
    byte_checkpoints: Vec<usize>,
    page_cache: RefCell<(usize, Vec<usize>)>,
    pub(crate) total_chars: usize,
    pub(crate) encoding: &'static str,
    pub(crate) has_decode_errors: bool,
    pub(crate) chapters: Vec<ChapterDto>,
    pub(crate) invalid_chapter_pattern: bool,
}

impl Book {
    pub(crate) fn load(
        name: &str,
        bytes: &[u8],
        encoding: &str,
        chapter_pattern: &str,
    ) -> Result<Self, BookError> {
        validate_name(name)?;
        validate_size(bytes.len())?;

        let (decoded, encoding, had_errors) = decode(bytes, encoding);
        let has_decode_errors = had_errors || decoded.contains('\0');
        let (custom, invalid_chapter_pattern) = if chapter_pattern.trim().is_empty() {
            (None, false)
        } else {
            match Regex::new(chapter_pattern) {
                Ok(regex) => (Some(regex), false),
                Err(_) => (None, true),
            }
        };
        let mut text = String::new();
        let mut total_chars = 0;
        let mut chapters = Vec::new();

        for raw in decoded.split(['\r', '\n']) {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
                total_chars += 1;
            }
            let is_chapter = match &custom {
                Some(regex) => regex.is_match(raw),
                None => line.chars().take(61).count() <= 60 && BUILTIN_CHAPTER.is_match(line),
            };
            let offset = total_chars;
            let start = text.len();
            for (index, word) in line.split_whitespace().enumerate() {
                if index > 0 {
                    text.push(' ');
                    total_chars += 1;
                }
                text.push_str(word);
                total_chars += word.chars().count();
            }
            if is_chapter {
                chapters.push(ChapterDto {
                    index: chapters.len(),
                    title: text[start..].into(),
                    offset,
                    is_virtual: false,
                });
            }
        }

        if chapters.is_empty() {
            chapters = (0..total_chars)
                .step_by(VIRTUAL_CHAPTER_CHARS)
                .enumerate()
                .map(|(index, offset)| ChapterDto {
                    index,
                    title: format!("Section {}", index + 1),
                    offset,
                    is_virtual: true,
                })
                .collect();
        }

        let byte_checkpoints = text
            .char_indices()
            .step_by(INDEX_STEP)
            .map(|(byte, _)| byte)
            .collect();
        Ok(Self {
            text,
            byte_checkpoints,
            page_cache: RefCell::default(),
            total_chars,
            encoding,
            has_decode_errors,
            chapters,
            invalid_chapter_pattern,
        })
    }

    fn byte_at(&self, offset: usize) -> usize {
        if offset >= self.total_chars {
            return self.text.len();
        }
        let checkpoint = self.byte_checkpoints[offset / INDEX_STEP];
        checkpoint
            + self.text[checkpoint..]
                .char_indices()
                .nth(offset % INDEX_STEP)
                .unwrap()
                .0
    }

    fn char_at_byte(&self, byte: usize) -> usize {
        let index = self
            .byte_checkpoints
            .partition_point(|&start| start <= byte)
            - 1;
        index * INDEX_STEP
            + self.text[self.byte_checkpoints[index]..byte]
                .chars()
                .count()
    }

    fn page_end(&self, start: usize, max_chars: usize) -> usize {
        let byte_limit = start.saturating_add(MAX_STATUS_BYTES);
        let mut end = start;
        for ch in self.text[start..].chars().take(max_chars.max(1)) {
            if end + ch.len_utf8() > byte_limit {
                break;
            }
            end += ch.len_utf8();
        }
        end
    }

    fn populate_page_starts(&self, max_chars: usize) {
        let max_chars = max_chars.max(1);
        let mut cache = self.page_cache.borrow_mut();
        let (cached_size, starts) = &mut *cache;
        if *cached_size == max_chars {
            return;
        }
        *cached_size = max_chars;
        starts.clear();
        starts.push(0);
        let mut byte = 0;
        let mut start = 0;
        while byte < self.text.len() {
            let end = self.page_end(byte, max_chars);
            if end == self.text.len() {
                break;
            }
            start += self.text[byte..end].chars().count();
            starts.push(start);
            byte = end;
        }
    }

    fn next_canonical_start(&self, offset: usize, max_chars: usize) -> usize {
        self.populate_page_starts(max_chars);
        let cache = self.page_cache.borrow();
        let idx = cache.1.partition_point(|&start| start <= offset);
        cache.1.get(idx).copied().unwrap_or(self.total_chars)
    }

    pub(crate) fn page_at(&self, offset: usize, max_chars: usize) -> &str {
        if offset >= self.total_chars {
            return "";
        }
        let start = self.byte_at(offset);
        let next = self.next_canonical_start(offset, max_chars);
        let end = self.byte_at(next).min(self.page_end(start, max_chars));
        &self.text[start..end]
    }

    pub(crate) fn next_offset(&self, offset: usize, max_chars: usize) -> usize {
        if offset >= self.total_chars {
            return offset;
        }
        let next = self.next_canonical_start(offset, max_chars);
        if next >= self.total_chars {
            offset
        } else {
            next
        }
    }

    pub(crate) fn prev_offset(&self, offset: usize, max_chars: usize) -> usize {
        if offset == 0 {
            return 0;
        }
        self.populate_page_starts(max_chars);
        let cache = self.page_cache.borrow();
        cache.1[cache.1.partition_point(|&start| start < offset) - 1]
    }

    pub(crate) fn chapter_at(&self, offset: usize) -> Option<&ChapterDto> {
        let end = self
            .chapters
            .partition_point(|chapter| chapter.offset <= offset);
        end.checked_sub(1).map(|index| &self.chapters[index])
    }

    pub(crate) fn progress_at(&self, offset: usize) -> f64 {
        100.0 * offset.min(self.total_chars) as f64 / self.total_chars.max(1) as f64
    }

    pub(crate) fn search(&self, query: &str) -> (usize, Vec<SearchHitDto>) {
        if query.is_empty() || self.text.is_empty() {
            return (0, Vec::new());
        }
        let Ok(regex) = RegexBuilder::new(&regex::escape(query))
            .case_insensitive(true)
            .build()
        else {
            return (0, Vec::new());
        };
        let mut matches = regex.find_iter(&self.text);
        let items: Vec<_> = matches
            .by_ref()
            .take(MAX_SEARCH_RESULTS)
            .map(|hit| {
                let offset = self.char_at_byte(hit.start());
                let end = self.char_at_byte(hit.end());
                SearchHitDto {
                    offset,
                    chapter_title: self
                        .chapter_at(offset)
                        .map_or("", |chapter| &chapter.title)
                        .chars()
                        .take(120)
                        .collect(),
                    before: self.text[self.byte_at(offset.saturating_sub(18))..hit.start()].into(),
                    matched: hit.as_str().into(),
                    after: self.text[hit.end()..self.byte_at(end + 28)].into(),
                    progress_percent: self.progress_at(offset),
                }
            })
            .collect();
        (items.len() + matches.count(), items)
    }
}

fn decode<'a>(bytes: &'a [u8], setting: &str) -> (Cow<'a, str>, &'static str, bool) {
    let explicit = match setting {
        "utf-8" => Some(UTF_8),
        "utf-16le" => Some(UTF_16LE),
        "utf-16be" => Some(UTF_16BE),
        "gb18030" => Some(GB18030),
        "big5" => Some(BIG5),
        _ => None,
    };
    if let Some(encoding) =
        explicit.or_else(|| Encoding::for_bom(bytes).map(|(encoding, _)| encoding))
    {
        let (text, had_errors) = encoding.decode_with_bom_removal(bytes);
        return (text, encoding_name(encoding), had_errors);
    }
    if let Some((text, encoding)) = decode_bomless_utf16(bytes) {
        return (text, encoding.name(), false);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return (Cow::Borrowed(text), UTF_8.name(), false);
    }

    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(bytes, true);
    let guessed = detector.guess(None, false);
    let encoding = if guessed == GBK { GB18030 } else { guessed };
    let (text, had_errors) = encoding.decode_without_bom_handling(bytes);
    if encoding == WINDOWS_1252 || encoding.name().starts_with("ISO-8859-") {
        let (chinese, chinese_had_errors) = GB18030.decode_without_bom_handling(bytes);
        if !chinese_had_errors || (had_errors && replacements(&chinese) < replacements(&text)) {
            return (chinese, "GB18030", chinese_had_errors);
        }
    }
    (text, encoding_name(encoding), had_errors)
}

fn decode_bomless_utf16(bytes: &[u8]) -> Option<(Cow<'_, str>, &'static Encoding)> {
    if bytes.len() < 2 || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let sample = &bytes[..bytes.len().min(4096) & !1];
    if !sample.contains(&0) {
        return None;
    }
    let is_ascii_text = |b: u8| matches!(b, b'\n' | b'\r' | b'\t' | b' '..=b'~');
    let score_utf16 = |encoding: &'static Encoding| -> Option<i64> {
        let ascii_pairs = sample
            .chunks_exact(2)
            .filter(|pair| {
                if encoding == UTF_16LE {
                    pair[1] == 0 && is_ascii_text(pair[0])
                } else {
                    pair[0] == 0 && is_ascii_text(pair[1])
                }
            })
            .count();
        if ascii_pairs == 0 {
            return None;
        }
        let (text, had_errors) = encoding.decode_without_bom_handling(sample);
        if had_errors || text.contains(['\0', '\u{fffd}']) {
            return None;
        }
        let score = text.chars().fold(0i64, |acc, ch| {
            acc + match ch {
                '\n' | '\r' | '\t' => 4,
                ' '..='~'
                | '\u{2000}'..='\u{206f}'
                | '\u{3000}'..='\u{303f}'
                | '\u{4e00}'..='\u{9fff}'
                | '\u{ff00}'..='\u{ffef}' => 2,
                '\u{e000}'..='\u{f8ff}' | '\u{fff0}'..='\u{ffff}' => -8,
                c if c.is_control() => -8,
                _ => 0,
            }
        });
        (score > 0).then_some(score)
    };
    let encoding = match (score_utf16(UTF_16LE), score_utf16(UTF_16BE)) {
        (Some(le), Some(be)) if le > be => UTF_16LE,
        (Some(le), Some(be)) if be > le => UTF_16BE,
        (Some(_), None) => UTF_16LE,
        (None, Some(_)) => UTF_16BE,
        _ => return None,
    };
    let (text, had_errors) = encoding.decode_without_bom_handling(bytes);
    (!had_errors && !text.contains(['\0', '\u{fffd}'])).then_some((text, encoding))
}

fn encoding_name(encoding: &'static Encoding) -> &'static str {
    if encoding == GB18030 {
        "GB18030"
    } else {
        encoding.name()
    }
}

fn replacements(text: &str) -> usize {
    text.matches('\u{fffd}').count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book(text: &str, pattern: &str) -> Book {
        Book::load("test.txt", text.as_bytes(), "auto", pattern).unwrap()
    }

    #[test]
    fn accepts_txt_case_insensitively_and_only_up_to_the_size_limit() {
        assert!(Book::load("a/BooK.TXt", b"a", "auto", "").is_ok());
        for path in ["novel.pdf", "novel.txt.exe", "novel.txt/", "txt"] {
            assert_eq!(
                Book::load(path, b"a", "auto", "").err(),
                Some(BookError::Extension)
            );
        }
        assert_eq!(validate_size(MAX_BOOK_BYTES), Ok(()));
        let oversized = vec![0; MAX_BOOK_BYTES + 1];
        assert_eq!(
            Book::load("book.txt", &oversized, "auto", "").err(),
            Some(BookError::Size)
        );
    }

    #[test]
    fn decodes_utf8_and_unicode_boms() {
        let text = "中文 UTF 😀";
        for (encoding, expected, bom, mut bytes) in [
            (
                "utf-8",
                "UTF-8",
                &b"\xef\xbb\xbf"[..],
                text.as_bytes().to_vec(),
            ),
            (
                "utf-16le",
                "UTF-16LE",
                &b"\xff\xfe"[..],
                text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            ),
            (
                "utf-16be",
                "UTF-16BE",
                &b"\xfe\xff"[..],
                text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            ),
        ] {
            assert_decoding(&bytes, encoding, expected, text);
            let mut marked = bom.to_vec();
            marked.append(&mut bytes);
            assert_decoding(&marked, "auto", expected, text);
            assert_decoding(&marked, encoding, expected, text);
        }
        assert_decoding(text.as_bytes(), "auto", "UTF-8", text);
    }

    #[test]
    fn detects_bomless_utf16_before_utf8() {
        for text in [
            "An ASCII chapter",
            "An ASCII chapter with Ā 中文😀",
            "第一章：你好\n一个故事\n",
        ] {
            let le: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let be: Vec<_> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
            let expected = text.replace('\n', " ");
            let expected = expected.trim();
            assert_decoding(&le, "auto", "UTF-16LE", expected);
            assert_decoding(&be, "auto", "UTF-16BE", expected);
        }
        for invalid in [b"a\0b\0\0\xd8", b"a\0b\0\0\0"] {
            assert!(decode_bomless_utf16(invalid).is_none());
        }
    }

    #[test]
    fn decodes_gbk_gb18030_and_big5() {
        assert_decoding(b"\xd6\xd0\xce\xc4", "auto", "GB18030", "中文");
        assert_decoding(b"\xd6\xd0\xce\xc4", "gb18030", "GB18030", "中文");

        let short_gbk = b"\xd6\xd0";
        let mut detector = chardetng::EncodingDetector::new();
        detector.feed(short_gbk, true);
        assert_eq!(detector.guess(None, false), WINDOWS_1252);
        assert_decoding(short_gbk, "auto", "GB18030", "中");
        assert_decoding(b"Caf\xe9", "auto", "windows-1252", "Café");

        let text = "第一章：繁體中文。在森林裡尋找一隻奇妙的貓。";
        let (big5, _, had_errors) = BIG5.encode(text);
        assert!(!had_errors);
        assert_decoding(&big5, "big5", "Big5", text);
        assert_decoding(&big5, "auto", "Big5", text);

        let text = "第一章：简体中文以及四字节字符😀";
        let (gb18030, _, had_errors) = GB18030.encode(text);
        assert!(!had_errors);
        assert_decoding(&gb18030, "gb18030", "GB18030", text);
        assert_decoding(&gb18030, "auto", "GB18030", text);
    }

    fn assert_decoding(bytes: &[u8], setting: &str, encoding: &str, text: &str) {
        let book = Book::load("book.txt", bytes, setting, "").unwrap();
        assert_eq!(book.encoding, encoding);
        assert_eq!(book.text, text);
        assert_eq!(book.total_chars, text.chars().count());
    }

    #[test]
    fn empty_and_whitespace_only_books_have_no_pages_chapters_or_matches() {
        for text in ["", "\r\n\t\u{3000} "] {
            let book = book(text, "");
            assert_eq!(book.total_chars, 0);
            assert_eq!(book.page_at(0, 30), "");
            assert_eq!(book.next_offset(0, 30), 0);
            assert_eq!(book.prev_offset(0, 30), 0);
            assert_eq!(book.progress_at(0), 0.0);
            assert!(book.chapters.is_empty());
            assert_eq!(book.search("a"), (0, vec![]));
        }
    }

    #[test]
    fn paginates_by_characters_and_bytes_without_splitting_utf8() {
        let input = format!("{}字abc", "😀".repeat(64));
        let book = book(&input, "");
        assert_eq!(
            [chars_per_page(-2), chars_per_page(30), chars_per_page(99)],
            [10, 30, 40]
        );
        assert_eq!(book.page_at(0, 0), "😀");
        assert_eq!(book.page_at(0, 40), "😀".repeat(32));
        assert_eq!(book.page_at(0, 40).len(), MAX_STATUS_BYTES);
        assert_eq!(book.next_offset(0, 40), 32);
        assert_eq!(book.next_offset(32, 40), 64);
        assert_eq!(book.next_offset(64, 40), 64);
        assert_eq!(book.page_at(64, 40), "字abc");
        assert_eq!(book.page_at(68, 40), "");
        assert_eq!(book.prev_offset(0, 40), 0);
        assert_eq!(book.prev_offset(12, 40), 0);
        assert_eq!(book.prev_offset(64, 40), 32);
        assert_eq!(book.prev_offset(64, 10), 60);
        assert_eq!(book.prev_offset(65, 40), 64);
        assert_eq!(book.prev_offset(usize::MAX, 40), 64);
    }

    #[test]
    fn rounds_trip_through_shared_boundaries_with_mixed_utf8_widths() {
        let emoji = "😀".repeat(31);
        let book = book(&format!("{emoji}abc{emoji}字{emoji}"), "");
        let first = book.next_offset(0, 40);
        let second = book.next_offset(first, 40);
        assert_eq!((first, second), (34, 66));
        assert_eq!(book.prev_offset(second, 40), first);
        assert_eq!(book.prev_offset(first, 40), 0);
        assert_eq!(book.prev_offset(first + 1, 40), first);
        // After a mid-page jump, the first page ends at the next shared boundary so
        // subsequent next/prev page turns stay locked onto canonical boundaries.
        assert_eq!(book.next_offset(first + 1, 40), second);
        assert_eq!(
            book.page_at(first + 1, 40).chars().count(),
            second - (first + 1)
        );
        assert_eq!(book.prev_offset(second, 40), first);
    }

    #[test]
    fn detects_chapters_before_normalizing_and_tracks_character_offsets() {
        let book = book(
            " 序章：雾\r\n\n☃\t 一个   故事\r 第一卷 第二天 \n  CHAPTER iv: Arrival\n body\nEpilogue\n τέλος",
            "",
        );
        assert_eq!(
            book.text,
            "序章：雾 ☃ 一个 故事 第一卷 第二天 CHAPTER iv: Arrival body Epilogue τέλος"
        );
        assert_eq!(
            book.chapters
                .iter()
                .map(|c| (c.title.as_str(), c.offset, c.is_virtual))
                .collect::<Vec<_>>(),
            [
                ("序章：雾", 0, false),
                ("第一卷 第二天", 13, false),
                ("CHAPTER iv: Arrival", 21, false),
                ("Epilogue", 46, false),
            ],
        );
        assert_eq!(book.chapter_at(20).unwrap().index, 1);
        assert_eq!(book.chapter_at(21).unwrap().index, 2);
    }

    #[test]
    fn skips_long_builtin_headings_and_handles_custom_patterns_and_fallbacks() {
        let long = format!(
            "Chapter 1: {}\ntext\n\t== 冒险\n第二回 结束",
            "x".repeat(60)
        );
        let custom = book(&long, r"^\t== ");
        assert_eq!(custom.chapters.len(), 1);
        assert_eq!(custom.chapters[0].title, "== 冒险");
        assert!(custom.chapter_at(0).is_none());
        assert!(!custom.invalid_chapter_pattern);

        let fallback = book(&long, "(");
        assert!(fallback.invalid_chapter_pattern);
        assert_eq!(fallback.chapters.len(), 1);
        assert_eq!(fallback.chapters[0].title, "第二回 结束");

        let no_match = book(&long, r"^never matches$");
        assert!(no_match.chapters[0].is_virtual);
    }

    #[test]
    fn generates_virtual_chapters_every_5000_characters() {
        let book = book(&"字".repeat(10_001), "");
        assert_eq!(
            book.chapters.iter().map(|c| c.offset).collect::<Vec<_>>(),
            [0, 5000, 10000]
        );
        assert!(book.chapters.iter().all(|chapter| chapter.is_virtual));
        assert_eq!(book.chapter_at(9999).unwrap().index, 1);
        assert_eq!(book.chapter_at(10000).unwrap().index, 2);
    }

    #[test]
    fn searches_case_insensitive_literals_with_original_text_and_chapter_context() {
        let text = format!(
            "Chapter I\n.É🦀\nChapter II\n{} .é🦀 {}",
            "雾".repeat(70),
            "后".repeat(35)
        );
        let book = book(&text, "");
        let (count, hits) = book.search(".é🦀");
        assert_eq!(count, 2);
        assert_eq!(hits[0].offset, 10);
        assert_eq!(hits[0].before, "Chapter I ");
        assert_eq!(hits[0].matched, ".É🦀");
        assert_eq!(hits[0].chapter_title, "Chapter I");
        assert_eq!(hits[1].before, format!("{} ", "雾".repeat(17)));
        assert_eq!(hits[1].matched, ".é🦀");
        assert_eq!(hits[1].after, format!(" {}", "后".repeat(27)));
        assert_eq!(hits[1].chapter_title, "Chapter II");
        assert!(book.page_at(hits[1].offset, 30).starts_with(".é🦀"));
        assert_eq!(hits[1].progress_percent, book.progress_at(hits[1].offset));
        assert_eq!(book.search("missing"), (0, vec![]));
        assert_eq!(book.search(""), (0, vec![]));
    }

    #[test]
    fn returns_only_the_first_200_hits_with_the_full_count() {
        let book = book(&"Hit ".repeat(240), "");
        let (count, hits) = book.search("HIT");
        assert_eq!(count, 240);
        assert_eq!(hits.len(), MAX_SEARCH_RESULTS);
        assert_eq!(hits[199].offset, 199 * 4);
    }
}

use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use encoding_rs::{SHIFT_JIS, UTF_16BE, UTF_16LE};
use grep_matcher::LineTerminator;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{SearcherBuilder, sinks::UTF8};
use regex::{Regex, RegexBuilder};

use crate::browser::{Entry, EntryKind, REPARSE_POINT};

use super::{Options, is_whole_word};

mod documents;
mod index;

pub(crate) use documents::run_extract_worker;

const OFFLINE: u32 = 0x1000;
const RECALL_ON_OPEN: u32 = 0x0004_0000;
const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const TEXT_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Preview {
    pub location: String,
    pub snippet: String,
}

#[derive(Debug)]
pub(super) struct ContentError;

#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
enum Format {
    Text = 0,
    Pdf = 1,
    Docx = 2,
    Xlsx = 3,
    Pptx = 4,
}

impl Format {
    fn from_path(path: &Path) -> Result<Self, ContentError> {
        let extension = path.extension().and_then(OsStr::to_str);
        Ok(
            match extension.unwrap_or_default().to_ascii_lowercase().as_str() {
                "pdf" => Self::Pdf,
                "docx" => Self::Docx,
                "xlsx" => Self::Xlsx,
                "pptx" => Self::Pptx,
                "doc" | "xls" | "ppt" | "docm" | "xlsm" | "pptm" | "xlsb" | "rtf" | "odt"
                | "ods" | "odp" => return Err(ContentError),
                _ => Self::Text,
            },
        )
    }

    fn token(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Pdf => "pdf",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
        }
    }

    fn from_token(token: &OsString) -> Option<Self> {
        [Self::Pdf, Self::Docx, Self::Xlsx, Self::Pptx]
            .into_iter()
            .find(|format| token == format.token())
    }
}

pub(super) struct Query {
    matcher: Regex,
    line_matcher: Option<RegexMatcher>,
    whole_word: bool,
    cp932: bool,
    index: Option<index::Query>,
}

impl Query {
    pub(super) fn new(
        query: &str,
        options: Options,
        cp932: bool,
        cache: bool,
    ) -> Result<Self, String> {
        let literal;
        let pattern = if options.regex {
            query
        } else {
            literal = regex::escape(query);
            &literal
        };
        let matcher = RegexBuilder::new(pattern)
            .case_insensitive(!options.match_case)
            .build()
            .map_err(|error| error.to_string())?;
        // grep's line matcher cannot handle some newline-bearing patterns. These
        // still have a correct line-by-line verifier in the Regex path.
        let line_matcher = RegexMatcherBuilder::new()
            .case_insensitive(!options.match_case)
            .crlf(true)
            .build(pattern)
            .ok();
        Ok(Self {
            matcher,
            line_matcher,
            whole_word: options.whole_word,
            cp932,
            index: cache
                .then(|| index::Query::new(pattern, !options.match_case))
                .flatten(),
        })
    }

    pub(super) fn search(
        &self,
        entry: &Entry,
        cancelled: &AtomicBool,
    ) -> Result<Option<Preview>, ContentError> {
        if entry.kind == EntryKind::Directory {
            return Ok(None);
        }
        if entry.kind != EntryKind::File || inaccessible_attributes(entry.metadata.attributes) {
            return Err(ContentError);
        }
        let format = Format::from_path(&entry.path)?;
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut file = open(&entry.path)?;
        let version = index::FileVersion::from_file(&file, format, self.cp932);
        let index_state = match (&self.index, &version) {
            (Some(index), Some(version)) => index.classify(version),
            _ => index::Coverage::Unconfirmed,
        };
        if index_state == index::Coverage::Excluded {
            return Ok(None);
        }

        let bytes = read_bounded(&mut file, TEXT_LIMIT, cancelled)?;
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut grams = self
            .index
            .as_ref()
            .and(version.as_ref())
            .filter(|_| index_state == index::Coverage::Unconfirmed)
            .map(|_| index::Grams::new());
        let hit = if format == Format::Text {
            let text = decode_text(&bytes, self.cp932)?;
            if let Some(grams) = &mut grams {
                grams.add(&text, cancelled);
            }
            self.find_text(&text, cancelled)?
        } else {
            let segments = documents::extract(format, bytes, cancelled)?;
            if let Some(grams) = &mut grams {
                for segment in &segments {
                    grams.add(&segment.text, cancelled);
                }
            }
            segments
                .iter()
                .take_while(|_| !cancelled.load(Ordering::Relaxed))
                .find_map(|segment| self.find(&segment.text, || segment.location.clone()))
        };
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(version) = &version {
            if index::FileVersion::from_file(&file, format, self.cp932).as_ref() != Some(version) {
                return Err(ContentError);
            }
            // Check the visible path again before returning a match. A replace
            // or rename can leave the first opened handle valid for old data.
            if hit.is_some()
                && index::FileVersion::from_file(&open(&entry.path)?, format, self.cp932).as_ref()
                    != Some(version)
            {
                return Err(ContentError);
            }
        }
        if let (Some(index), Some(version), Some(grams)) = (&self.index, version, grams) {
            index.record(version, grams);
        }
        Ok(hit)
    }

    fn find_text(
        &self,
        text: &str,
        cancelled: &AtomicBool,
    ) -> Result<Option<Preview>, ContentError> {
        if let Some(matcher) = &self.line_matcher {
            let mut hit = None;
            SearcherBuilder::new()
                .line_number(true)
                .bom_sniffing(false)
                .line_terminator(LineTerminator::crlf())
                .build()
                .search_slice(
                    matcher,
                    text.as_bytes(),
                    UTF8(|line, source: &str| {
                        if cancelled.load(Ordering::Relaxed) {
                            return Ok(false);
                        }
                        let source = source.trim_end_matches(['\r', '\n']);
                        hit = self.find(source, || format!("行 {line}"));
                        Ok(hit.is_none())
                    }),
                )
                .map_err(|_| ContentError)?;
            return Ok(hit);
        }
        Ok(text
            .lines()
            .take_while(|_| !cancelled.load(Ordering::Relaxed))
            .enumerate()
            .find_map(|(index, line)| self.find(line, || format!("行 {}", index + 1))))
    }

    fn find(&self, text: &str, location: impl FnOnce() -> String) -> Option<Preview> {
        let hit = self
            .matcher
            .find_iter(text)
            .find(|hit| !self.whole_word || is_whole_word(text, hit.start(), hit.end()))?;
        Some(Preview {
            location: location(),
            snippet: make_snippet(text, hit.start()),
        })
    }
}

pub(super) fn clear_cache() -> Result<(), String> {
    index::clear()
}

fn inaccessible_attributes(attributes: u32) -> bool {
    attributes & (REPARSE_POINT | OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

fn open(path: &Path) -> Result<File, ContentError> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        let attributes = fs::symlink_metadata(path)
            .map_err(|_| ContentError)?
            .file_attributes();
        if inaccessible_attributes(attributes) {
            return Err(ContentError);
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
            .map_err(|_| ContentError)?;
        let attributes = file.metadata().map_err(|_| ContentError)?.file_attributes();
        if inaccessible_attributes(attributes) || !index::matches_open_path(&file, path) {
            return Err(ContentError);
        }
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        if fs::symlink_metadata(path)
            .map_err(|_| ContentError)?
            .is_symlink()
        {
            return Err(ContentError);
        }
        File::open(path).map_err(|_| ContentError)
    }
}

fn read_bounded(
    file: &mut File,
    limit: usize,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, ContentError> {
    let len = file.metadata().map_err(|_| ContentError)?.len();
    if len > limit as u64 {
        return Err(ContentError);
    }
    let mut data = Vec::with_capacity(len as usize);
    let mut buf = [0; 32 * 1024];
    while !cancelled.load(Ordering::Relaxed) {
        let count = file
            .read(&mut buf)
            .or_else(|error| {
                if error.kind() == io::ErrorKind::Interrupted {
                    file.read(&mut buf)
                } else {
                    Err(error)
                }
            })
            .map_err(|_| ContentError)?;
        if count == 0 {
            return Ok(data);
        }
        if data.len() + count > limit {
            return Err(ContentError);
        }
        data.extend_from_slice(&buf[..count]);
    }
    Ok(Vec::new())
}

fn decode_text(bytes: &[u8], cp932: bool) -> Result<Cow<'_, str>, ContentError> {
    let text = if let Some(bytes) = bytes.strip_prefix(b"\xef\xbb\xbf") {
        Cow::Borrowed(std::str::from_utf8(bytes).map_err(|_| ContentError)?)
    } else if let Some(bytes) = bytes.strip_prefix(b"\xff\xfe") {
        UTF_16LE
            .decode_without_bom_handling_and_without_replacement(bytes)
            .ok_or(ContentError)?
    } else if let Some(bytes) = bytes.strip_prefix(b"\xfe\xff") {
        UTF_16BE
            .decode_without_bom_handling_and_without_replacement(bytes)
            .ok_or(ContentError)?
    } else if cp932 {
        SHIFT_JIS
            .decode_without_bom_handling_and_without_replacement(bytes)
            .ok_or(ContentError)?
    } else {
        Cow::Borrowed(std::str::from_utf8(bytes).map_err(|_| ContentError)?)
    };
    if text.contains('\0')
        || text
            .bytes()
            .any(|byte| byte < 0x20 && !matches!(byte, b'\t' | b'\r' | b'\n' | 0x0c))
    {
        return Err(ContentError);
    }
    Ok(text)
}

fn make_snippet(text: &str, start: usize) -> String {
    let prefix_start = text[..start]
        .char_indices()
        .rev()
        .nth(24)
        .map_or(0, |(offset, _)| offset);
    let mut result = String::new();
    if prefix_start > 0 {
        result.push('…');
    }
    let mut characters = text[prefix_start..].chars();
    for ch in characters.by_ref().take(120) {
        result.push(if ch.is_control() { ' ' } else { ch });
    }
    if characters.next().is_some() {
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_decodes_supported_boms_and_explicit_cp932() {
        let be = [0xfe, 0xff, 0x65, 0xe5, 0x67, 0x2c];
        let le = [0xff, 0xfe, 0xe5, 0x65, 0x2c, 0x67];
        let sjis = [0x93, 0xfa, 0x96, 0x7b];
        assert_eq!(decode_text(&be, false).unwrap(), "日本");
        assert_eq!(decode_text(&le, true).unwrap(), "日本");
        assert_eq!(decode_text(&sjis, true).unwrap(), "日本");
        assert!(decode_text(&sjis, false).is_err());
        assert!(decode_text(b"binary\0valid", false).is_err());
        assert!(decode_text(b"\xff\xfeA", false).is_err());
    }

    #[test]
    fn content_respects_line_anchors_and_whole_word_and_bounds_the_preview() {
        let query = Query::new(
            "^cat$",
            Options {
                regex: true,
                ..Options::default()
            },
            false,
            false,
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let hit = query
            .find_text("catfish\r\nCAT\r\n", &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(hit.location, "行 2");
        assert_eq!(hit.snippet, "CAT");
        let query = Query::new(
            "cat",
            Options {
                whole_word: true,
                ..Options::default()
            },
            false,
            false,
        )
        .unwrap();
        assert!(
            query
                .find_text("catfish 猫cat猫", &cancel)
                .unwrap()
                .is_none()
        );
        let value = format!("{}ヒット{}", "😀".repeat(100), "字".repeat(200));
        let snippet = make_snippet(&value, "😀".len() * 100);
        assert!(snippet.contains("ヒット"));
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert!(snippet.chars().count() <= 122);
    }
}

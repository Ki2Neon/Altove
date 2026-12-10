//! Derives only characters required by every successful match. A missing
//! requirement means the union of all posting buckets, including for regex.

use regex_syntax::hir::{Class, Hir, HirKind};

use crate::search::Options;

use super::postings::Hashes;

pub(super) fn required(text: &str, options: Options, path: bool) -> Hashes {
    if options.regex || options.whole_word {
        let escaped;
        let pattern = if options.regex {
            text
        } else {
            escaped = regex::escape(text);
            &escaped
        };
        return regex_syntax::ParserBuilder::new()
            .case_insensitive(!options.match_case)
            .build()
            .parse(pattern)
            .ok()
            .map_or_else(Hashes::default, |hir| required_in(&hir, path));
    }
    let mut hashes = Hashes::default();
    for word in text.split_whitespace() {
        hashes.extend(literal(word, path));
    }
    hashes
}

fn required_in(hir: &Hir, path: bool) -> Hashes {
    match hir.kind() {
        HirKind::Literal(needle) => std::str::from_utf8(&needle.0)
            .ok()
            .map_or_else(Hashes::default, |word| literal(word, path)),
        HirKind::Concat(children) => {
            let mut hashes = Hashes::default();
            for child in children {
                hashes.extend(required_in(child, path));
            }
            hashes
        }
        HirKind::Alternation(children) => children
            .iter()
            .map(|child| required_in(child, path))
            .reduce(Hashes::intersection)
            .unwrap_or_default(),
        HirKind::Repetition(repetition) if repetition.min > 0 => required_in(&repetition.sub, path),
        HirKind::Capture(capture) => required_in(&capture.sub, path),
        HirKind::Class(Class::Unicode(class)) => {
            let ranges = class
                .iter()
                .map(|range| (range.start() as u32)..=(range.end() as u32));
            let mut codepoints = ranges.flatten();
            let heads = codepoints.by_ref().take(129).collect::<Vec<_>>();
            if heads.len() > 128 {
                return Hashes::default();
            }
            heads
                .into_iter()
                .filter_map(char::from_u32)
                .map(|character| {
                    let mut buffer = [0; 4];
                    literal(character.encode_utf8(&mut buffer), path)
                })
                .reduce(Hashes::intersection)
                .unwrap_or_default()
        }
        _ => Hashes::default(),
    }
}

fn literal(text: &str, path: bool) -> Hashes {
    if !path {
        return Hashes::from_text(text);
    }
    let mut hashes = Hashes::default();
    for component in text.split(['/', '\\']) {
        hashes.extend(Hashes::from_text(component));
    }
    hashes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_hashes_never_exclude_regex_alternatives_or_optional_text() {
        let options = Options {
            regex: true,
            ..Options::default()
        };
        for (pattern, accepted) in [
            (r"(?i)(?:alpha|βeta)[Ssſ]", ["ALPHAS", "βetaſ"]),
            (r"(?:x+)?定{2}.*", ["定定", "x定定a"]),
            (r"[\p{L}\d]", ["a", "1"]),
        ] {
            let mandatory = required(pattern, options, false);
            for name in accepted {
                let known = Hashes::from_text(name);
                assert!(
                    mandatory.iter().all(|bucket| known.contains(bucket)),
                    "{pattern} excluded {name}"
                );
            }
        }
        let required = required(r"[\\/]+", options, true);
        assert_eq!(required.iter().count(), 0);
    }
}

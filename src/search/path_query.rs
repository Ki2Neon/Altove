use std::{ffi::OsStr, path::MAIN_SEPARATOR};

use regex::Regex;
use regex_syntax::{
    ParserBuilder,
    hir::{Class, Hir, HirKind, Look},
};

pub(super) struct AnchoredPath {
    components: Vec<Regex>,
    exact: bool,
}

impl AnchoredPath {
    pub(super) fn parse(pattern: &str, case_insensitive: bool) -> Option<Self> {
        let hir = parse(pattern, case_insensitive)?;
        let HirKind::Concat(parts) = hir.kind() else {
            return None;
        };
        let (start, tail) = parts.split_first()?;
        if !matches!(start.kind(), HirKind::Look(Look::Start)) {
            return None;
        }
        let mut components = Vec::new();
        let mut pending = Vec::new();
        let mut exact = false;
        for (offset, part) in tail.iter().enumerate() {
            match part.kind() {
                HirKind::Literal(literal) => {
                    let mut runs = literal.0.split(|&byte| byte == MAIN_SEPARATOR as u8);
                    push_literal(&mut pending, runs.next()?);
                    for run in runs {
                        components.push(component(&mut pending)?);
                        push_literal(&mut pending, run);
                    }
                }
                HirKind::Class(Class::Unicode(class)) if component_class(class) => {
                    pending.push(part.clone());
                }
                HirKind::Look(Look::End) if offset + 1 == tail.len() && !pending.is_empty() => {
                    components.push(component(&mut pending)?);
                    exact = true;
                }
                _ => break,
            }
        }
        // A broad prefix alone is best served by the ordinary catalogue query.
        (exact || components.len() >= 2).then_some(Self { components, exact })
    }

    pub(super) fn accepts(&self, depth: usize, name: &OsStr) -> bool {
        self.components
            .get(depth - 1)
            .is_none_or(|pattern| pattern.is_match(&name.to_string_lossy()))
    }

    pub(super) fn descend(&self, depth: usize) -> bool {
        !self.exact || depth < self.components.len()
    }

    pub(super) fn visit(&self, depth: usize) -> bool {
        depth >= self.components.len()
    }
}

pub(super) fn end_of_name(pattern: &str, case_insensitive: bool) -> Option<String> {
    let hir = parse(pattern, case_insensitive)?;
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let (end, head) = parts.split_last()?;
    if !matches!(end.kind(), HirKind::Look(Look::End)) {
        return None;
    }

    // Any suffix whose characters exclude separators also occurs at the
    // end of the basename. The full relative path is still verified.
    let mut suffix = Vec::new();
    for part in head.iter().rev() {
        match part.kind() {
            HirKind::Literal(literal) => {
                if let Some(separator) = literal
                    .0
                    .iter()
                    .rposition(|&byte| byte == MAIN_SEPARATOR as u8)
                {
                    push_literal(&mut suffix, &literal.0[separator + 1..]);
                    break;
                }
                suffix.push(part.clone());
            }
            HirKind::Class(Class::Unicode(class)) if component_class(class) => {
                suffix.push(part.clone());
            }
            _ => break,
        }
    }
    if suffix.is_empty() {
        return None;
    }
    suffix.reverse();
    Some(format!("(?:{})\\z", Hir::concat(suffix)))
}

fn parse(pattern: &str, case_insensitive: bool) -> Option<Hir> {
    if pattern.len() > 2_048 {
        return None;
    }
    ParserBuilder::new()
        .case_insensitive(case_insensitive)
        .build()
        .parse(pattern)
        .ok()
}

fn component_class(class: &regex_syntax::hir::ClassUnicode) -> bool {
    class.ranges().len() <= 8
        && class
            .ranges()
            .iter()
            .all(|range| range.start() == range.end() && range.start() != MAIN_SEPARATOR)
}

fn push_literal(pending: &mut Vec<Hir>, bytes: &[u8]) {
    if !bytes.is_empty() {
        pending.push(Hir::literal(bytes));
    }
}

fn component(pending: &mut Vec<Hir>) -> Option<Regex> {
    if pending.is_empty() {
        return None;
    }
    let pattern = Hir::concat(std::mem::take(pending));
    Regex::new(&format!("\\A(?:{pattern})\\z")).ok()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn anchored_relative_path_matches_components_with_regex_case_folding() {
        let path = AnchoredPath::parse(r"^Windows\\System32\\Kelvin\.exe$", true).unwrap();
        assert!(path.accepts(1, OsStr::new("WINDOWS")));
        assert!(!path.accepts(1, OsStr::new("Windows.old")));
        assert!(path.accepts(3, OsStr::new("KELVIN.EXE")));
        assert!(!path.visit(2));
        assert!(path.descend(2));
        assert!(path.visit(3));
        assert!(!path.descend(3));
    }

    #[test]
    fn only_absolute_start_anchor_and_complete_prefixes_prune_paths() {
        assert!(AnchoredPath::parse(r"Windows\\System32\\.*", true).is_none());
        assert!(AnchoredPath::parse(r"(?m)^Windows\\System32\\.*$", true).is_none());
        assert!(AnchoredPath::parse(r"^Windows\\.*|Program Files\\.*", true).is_none());
        let prefix = AnchoredPath::parse(r"^Windows\\System32\\Power.*\.exe$", false).unwrap();
        assert!(!prefix.accepts(2, OsStr::new("System")));
        assert!(prefix.accepts(2, OsStr::new("System32")));
        assert!(prefix.accepts(3, OsStr::new("other")));
        assert!(prefix.descend(3));
    }

    #[test]
    fn trailing_name_prefilter_does_not_require_path_components() {
        let suffix = end_of_name(r"Windows\\System32\\Kelvin\.exe$", true).unwrap();
        let prefilter = Regex::new(&suffix).unwrap();
        assert!(prefilter.is_match("KELVIN.EXE"));
        assert!(!prefilter.is_match("Kelvin.exe.tmp"));
        assert!(end_of_name(r"(?m)Windows\\System32\\Kelvin\.exe$", true).is_none());
        assert!(end_of_name(r"Windows\\System32\\Kelvin\.exe$|other$", true).is_none());
    }
}

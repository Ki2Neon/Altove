use std::{borrow::Cow, ffi::OsStr, path::Path};

use crate::browser::EntryKind;

pub(super) fn fold_into(text: &str, folded: &mut String) {
    folded.clear();
    if text.is_ascii() {
        folded.push_str(text);
        folded.make_ascii_lowercase();
    } else {
        folded.extend(text.chars().flat_map(char::to_lowercase));
    }
}

pub(super) fn folded(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    fold_into(text, &mut folded);
    folded
}

pub(super) fn is_folded_ascii(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
}

pub(super) fn extension(kind: EntryKind, name: &OsStr) -> Option<Cow<'_, str>> {
    if kind != EntryKind::File {
        return None;
    }
    let extension = Path::new(name).extension()?.to_string_lossy();
    Some(if is_folded_ascii(&extension) {
        extension
    } else {
        Cow::Owned(folded(&extension))
    })
}

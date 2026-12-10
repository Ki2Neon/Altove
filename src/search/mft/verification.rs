//! Verify native layout candidates with the ordinary search token.

use std::{
    fs, io,
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

use crate::search::{
    Entry, ListingOptions,
    local_directory::{self, ChildPaths, DirectoryName},
    tree_folder, visible_tree_entry,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExactMatch {
    pub(super) relative: PathBuf,
    pub(super) parent_ref: u64,
    pub(super) file_ref: u64,
}

pub(super) struct VerifiedName {
    pub(super) relative: PathBuf,
    pub(super) file_ref: u64,
    pub(super) parent_ref: u64,
    #[cfg(any(test, feature = "search-perf"))]
    pub(super) attributes: u32,
}

pub(super) enum RankedVerification {
    Listed(Entry, Vec<usize>),
    Excluded,
    Unresolved,
}

pub(super) fn verify_ranked_name(
    root: &Path,
    volume: u64,
    options: ListingOptions,
    candidate: &VerifiedName,
    stop: &dyn Fn() -> bool,
) -> RankedVerification {
    if !ordinary_relative(&candidate.relative) {
        return RankedVerification::Unresolved;
    }
    let mut components = candidate.relative.components().peekable();
    let mut parent = root.to_path_buf();
    let mut ordinals = Vec::new();
    while let Some(Component::Normal(name)) = components.next() {
        if stop() {
            return RankedVerification::Unresolved;
        }
        let terminal = components.peek().is_none();
        let mut listing = match local_directory::read_mft_candidate_identified(&parent) {
            Ok(listing) => listing,
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied && proven_denied(&parent) =>
            {
                return RankedVerification::Excluded;
            }
            Err(_) => return RankedVerification::Unresolved,
        };
        if terminal
            && listing.mft_candidate_directory_identity() != Some((volume, candidate.parent_ref))
        {
            return RankedVerification::Unresolved;
        }
        let wide_name: Vec<_> = name.encode_wide().collect();
        let mut ordinal = 0;
        let found = loop {
            if stop() {
                return RankedVerification::Unresolved;
            }
            match listing.map_next(|row| {
                let matches = match row.name {
                    DirectoryName::Wide(units) => units == wide_name,
                    #[cfg(test)]
                    DirectoryName::Os(value) => value == name,
                };
                matches.then_some((row.kind, row.metadata, row.file_id))
            }) {
                Some(Ok(Some(row))) => break row,
                Some(Ok(None)) => ordinal += 1,
                Some(Err(_)) | None => return RankedVerification::Unresolved,
            }
        };
        let (kind, metadata, identity) = found;
        let entry = Entry {
            path: ChildPaths::new(&parent).join(name),
            name: name.to_owned(),
            kind,
            metadata,
        };
        if !visible_tree_entry(&entry, options) || (!terminal && entry.metadata.is_reparse_point())
        {
            return RankedVerification::Excluded;
        }
        ordinals.push(ordinal);
        if terminal {
            return if identity == Some(candidate.file_ref) {
                RankedVerification::Listed(entry, ordinals)
            } else {
                RankedVerification::Unresolved
            };
        }
        if !tree_folder(&entry) {
            return RankedVerification::Unresolved;
        }
        parent = entry.path;
    }
    RankedVerification::Unresolved
}

pub(super) fn proven_denied(path: &Path) -> bool {
    match fs::read_dir(path) {
        Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
        Ok(mut listed) => {
            matches!(listed.next(), Some(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied)
        }
    }
}

pub(super) fn ordinary_relative(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .split(|&byte| byte == b'\\')
        .all(|part| {
            !matches!(part, b"" | b"." | b"..")
                && part.iter().all(|&byte| !matches!(byte, 0 | b'/' | b':'))
        })
}

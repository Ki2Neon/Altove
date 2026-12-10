//! A mandatory character in a relative path can occur in either the item or
//! an ancestor. Keep matched directories as traversal roots so their children
//! remain candidates even when the children's names have no matching bucket.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use crate::search::{
    Entry, ListingOptions,
    local_directory::{self, LocalDirectory},
    tree_folder, visible_tree_entry,
};

pub(super) const MAX_BRANCHES: usize = 128;

#[derive(Default)]
pub(super) struct Branches(BTreeMap<PathBuf, (u64, Vec<usize>)>);

impl Branches {
    pub(super) fn add(&mut self, entry: &Entry, file_id: u64, order: Vec<usize>) -> Option<()> {
        self.insert(entry.path.clone(), (file_id, order))
    }

    pub(super) fn merge(&mut self, other: Self) -> usize {
        let mut unverified = 0;
        for (path, identity) in other.0 {
            if self.insert(path, identity).is_none() {
                unverified += 1;
            }
        }
        unverified
    }

    fn insert(&mut self, path: PathBuf, identity: (u64, Vec<usize>)) -> Option<()> {
        if let Some(previous) = self.0.get(&path) {
            return (previous == &identity).then_some(());
        }
        if self.0.len() >= MAX_BRANCHES {
            return None;
        }
        self.0.insert(path, identity);
        Some(())
    }

    /// The caller impersonates the original user for the entire traversal.
    pub(super) fn walk(
        &self,
        volume: u64,
        options: ListingOptions,
        stop: &dyn Fn() -> bool,
        mut visit: impl FnMut(Entry, u64, u64, &[usize]) -> Option<()>,
    ) -> Option<usize> {
        let mut unverified = 0_usize;
        let mut complete_roots = BTreeSet::new();
        for (path, (file, prefix)) in &self.0 {
            if stop() {
                return None;
            }
            if path
                .ancestors()
                .skip(1)
                .any(|ancestor| complete_roots.contains(ancestor))
            {
                continue;
            }
            let mut order = prefix.clone();
            let Some(root) = Frame::open(path, volume, *file) else {
                unverified = unverified.saturating_add(1);
                continue;
            };
            let mut frames = vec![root];
            let unverified_before = unverified;
            while let Some(frame) = frames.last_mut() {
                if stop() {
                    return None;
                }
                let Some(row) = frame.listing.next_identified() else {
                    frames.pop();
                    order.pop();
                    continue;
                };
                let ordinal = frame.next;
                frame.next = frame.next.checked_add(1)?;
                let Ok((entry, file)) = row else {
                    unverified = unverified.saturating_add(1);
                    frames.pop();
                    order.pop();
                    continue;
                };
                if !visible_tree_entry(&entry, options) {
                    continue;
                }
                let Some(file) = file else {
                    unverified = unverified.saturating_add(1);
                    continue;
                };
                order.push(ordinal);
                let child = if tree_folder(&entry) {
                    let child = Frame::open(&entry.path, volume, file);
                    if child.is_none() {
                        unverified = unverified.saturating_add(1);
                    }
                    child
                } else {
                    None
                };
                visit(entry, file, frame.file, &order)?;
                if let Some(child) = child {
                    frames.push(child);
                } else {
                    order.pop();
                }
            }
            if unverified == unverified_before {
                complete_roots.insert(path.as_path());
            }
        }
        Some(unverified)
    }
}

struct Frame {
    listing: LocalDirectory,
    file: u64,
    next: usize,
}

impl Frame {
    fn open(path: &Path, volume: u64, file: u64) -> Option<Self> {
        let listing = local_directory::read_mft_candidate_identified(path).ok()?;
        (listing.mft_candidate_directory_identity() == Some((volume, file))).then_some(Self {
            listing,
            file,
            next: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    #[test]
    fn ancestor_candidates_visit_children_with_unrelated_names_once() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0.join(r"needle\nested\other.txt"));
                let _ = fs::remove_dir(self.0.join(r"needle\nested"));
                let _ = fs::remove_dir(self.0.join("needle"));
                let _ = fs::remove_dir(self.0.join("gone"));
                let _ = fs::remove_dir(&self.0);
            }
        }

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("altove-mft-path-{}-{nonce}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        fs::create_dir(fixture.0.join("needle")).unwrap();
        fs::create_dir(fixture.0.join(r"needle\nested")).unwrap();
        fs::write(fixture.0.join(r"needle\nested\other.txt"), b"").unwrap();

        let mut branches = Branches::default();
        let root = local_directory::mft_scope_identity(&fixture.0).unwrap();
        let mut parent = local_directory::read_mft_candidate_identified(&fixture.0).unwrap();
        let (needle, id) = parent.next_identified().unwrap().unwrap();
        branches.add(&needle, id.unwrap(), vec![0]).unwrap();
        let mut nested = local_directory::read_mft_candidate_identified(&needle.path).unwrap();
        let (child, id) = nested.next_identified().unwrap().unwrap();
        branches.add(&child, id.unwrap(), vec![0, 0]).unwrap();
        let gone = fixture.0.join("gone");
        fs::create_dir(&gone).unwrap();
        let gone_id = local_directory::mft_scope_identity(&gone).unwrap().1;
        branches.insert(gone.clone(), (gone_id, vec![1])).unwrap();
        fs::remove_dir(&gone).unwrap();

        let mut paths = Vec::new();
        let unverified = branches
            .walk(
                root.0,
                ListingOptions::default(),
                &|| false,
                |entry, _, _, ordinals| {
                    paths.push((
                        entry.path.strip_prefix(&fixture.0).unwrap().to_owned(),
                        ordinals.to_vec(),
                    ));
                    Some(())
                },
            )
            .unwrap();
        assert_eq!(unverified, 1);
        assert_eq!(
            paths,
            [
                (PathBuf::from(r"needle\nested"), vec![0, 0]),
                (PathBuf::from(r"needle\nested\other.txt"), vec![0, 0, 0])
            ]
        );
    }
}

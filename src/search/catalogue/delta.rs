use std::{
    cmp::Reverse,
    collections::VecDeque,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::{
    AddedRow, DirectoryListing, Key, MAX_DIRECTORY_EVENT_FOLDERS, RowDelta, RowRef, ScanAbort,
    ScanProgress, Snapshot, can_descend, read_dir, traversable_path,
};
use crate::browser::{Entry, EntryMetadata, REPARSE_POINT};

pub(super) const MAX_DELTA_ROWS: usize = 8_192;

pub(super) fn same_key(first: RowRef<'_>, second: &Entry) -> bool {
    first.kind() == second.kind
        && first.attributes() == second.metadata.attributes
        && first.name() == second.name
        && first.matches_path(&second.path)
}

type FixedMetadata<'a> = Vec<(RowRef<'a>, EntryMetadata)>;

pub(super) enum FolderDeltaError {
    Capacity,
    BaseRange,
    Topology,
}

pub(super) fn folder_delta<'a>(
    snapshot: &Snapshot,
    base: &'a DirectoryListing,
    current: Vec<Entry>,
    parent: &Path,
    root: &Path,
) -> Result<(RowDelta, FixedMetadata<'a>), FolderDeltaError> {
    if base.len().max(current.len()) > MAX_DELTA_ROWS {
        return Err(FolderDeltaError::Capacity);
    }
    let range = snapshot
        .ranges
        .get(parent)
        .ok_or(FolderDeltaError::BaseRange)?;
    let mut row = range.start;
    let mut fixed = VecDeque::new();
    let mut delta = RowDelta::default();
    for entry in base.iter() {
        if let Some(path) = traversable_path(entry) {
            let children = snapshot
                .ranges
                .get(path)
                .ok_or(FolderDeltaError::BaseRange)?;
            if children.start != row + 1 {
                return Err(FolderDeltaError::BaseRange);
            }
            fixed.push_back((entry, row));
            row = children.end;
        } else {
            delta
                .removed
                .insert(u32::try_from(row).map_err(|_| FolderDeltaError::Capacity)?);
            row += 1;
        }
    }
    if row != range.end {
        return Err(FolderDeltaError::BaseRange);
    }

    let depth = parent
        .strip_prefix(root)
        .map_err(|_| FolderDeltaError::BaseRange)?
        .components()
        .count()
        + 1;
    let mut fixed_metadata = Vec::with_capacity(fixed.len());
    for (order, entry) in current.into_iter().enumerate() {
        if can_descend(&entry) {
            let (base, _) = fixed.pop_front().ok_or(FolderDeltaError::Topology)?;
            if !same_key(base, &entry) {
                return Err(FolderDeltaError::Topology);
            }
            fixed_metadata.push((base, entry.metadata));
        } else {
            let anchor = fixed.front().map_or(range.end, |(_, row)| *row);
            delta.added.push(AddedRow {
                anchor,
                depth,
                order,
                entry,
            });
        }
    }
    if !fixed.is_empty() {
        return Err(FolderDeltaError::Topology);
    }
    if delta.row_count() > MAX_DELTA_ROWS {
        return Err(FolderDeltaError::Capacity);
    }
    Ok((delta, fixed_metadata))
}

pub(super) enum SubtreeReplacement {
    Applied(RowDelta),
    Declined,
    NeedsRelist,
}

pub(super) fn replace_subtree(
    snapshot: &Snapshot,
    parent: &Path,
    current: Vec<Entry>,
    key: &Key,
    progress: &ScanProgress<'_>,
) -> Result<SubtreeReplacement, ScanAbort> {
    progress.check()?;
    let Some(range) = snapshot.ranges.get(parent) else {
        return Ok(SubtreeReplacement::Declined);
    };
    let Some(remaining) = MAX_DELTA_ROWS.checked_sub(range.len()) else {
        return Ok(SubtreeReplacement::Declined);
    };
    if current.len() > remaining || !snapshot.directories.contains_key(parent) {
        return Ok(SubtreeReplacement::Declined);
    }
    let (Ok(first), Ok(end)) = (u32::try_from(range.start), u32::try_from(range.end)) else {
        return Ok(SubtreeReplacement::Declined);
    };
    let Some(old) = snapshot.rows.range(range.clone()) else {
        return Ok(SubtreeReplacement::Declined);
    };
    let mut old_folders = 1;
    for (offset, entry) in old.enumerate() {
        let path = entry.path();
        if path.as_ref() == parent || !path.starts_with(parent) {
            return Ok(SubtreeReplacement::Declined);
        }
        if entry.kind() == crate::browser::EntryKind::Directory
            && entry.attributes() & REPARSE_POINT == 0
        {
            old_folders += 1;
            if old_folders > MAX_DIRECTORY_EVENT_FOLDERS
                || !snapshot.directories.contains_key(path.as_ref())
                || snapshot.ranges.get(path.as_ref()).is_none_or(|child| {
                    child.start != range.start + offset + 1
                        || child.end < child.start
                        || child.end > range.end
                })
            {
                return Ok(SubtreeReplacement::Declined);
            }
        }
    }

    let Ok(relative) = parent.strip_prefix(&key.root) else {
        return Ok(SubtreeReplacement::Declined);
    };
    let depth = relative.components().count() + 1;
    let mut scheduled_rows = current.len();
    let mut live_folders = 1;
    let mut added = Vec::with_capacity(scheduled_rows);
    let mut stack = vec![(parent.to_owned(), current.into_iter())];
    while let Some((folder, entries)) = stack.last_mut() {
        progress.check()?;
        let Some(entry) = entries.next() else {
            stack.pop();
            continue;
        };
        if entry.path.parent() != Some(folder.as_path()) {
            return Ok(SubtreeReplacement::NeedsRelist);
        }
        if can_descend(&entry) {
            live_folders += 1;
            if live_folders > MAX_DIRECTORY_EVENT_FOLDERS {
                return Ok(SubtreeReplacement::NeedsRelist);
            }
            // Descend only through the directory entry just read from its parent.
            let Some(children) =
                read_subtree_children(key, &entry.path, remaining - scheduled_rows, progress)?
            else {
                return Ok(SubtreeReplacement::NeedsRelist);
            };
            scheduled_rows += children.len();
            stack.push((entry.path.clone(), children.into_iter()));
        }
        // A single depth and increasing order keep this patch in native DFS order.
        added.push(AddedRow {
            anchor: range.start,
            depth,
            order: added.len(),
            entry,
        });
    }
    let mut delta = RowDelta {
        added,
        ..RowDelta::default()
    };
    delta.removed.insert_range(first..end);
    Ok(SubtreeReplacement::Applied(delta))
}

fn read_subtree_children(
    key: &Key,
    path: &Path,
    remaining: usize,
    progress: &ScanProgress<'_>,
) -> Result<Option<Vec<Entry>>, ScanAbort> {
    let processed = AtomicUsize::new(0);
    let prior_memory = progress.memory.load(Ordering::Relaxed);
    let limit = || (progress.limit)().saturating_sub(prior_memory);
    let over_capacity = || processed.load(Ordering::Relaxed) > remaining;
    let stop = || (progress.should_stop)() || over_capacity();
    let bounded = ScanProgress {
        memory: AtomicUsize::new(0),
        processed: &processed,
        should_stop: &stop,
        limit: &limit,
    };
    let read = read_dir(path, key.options(), &bounded);
    progress.check()?;
    match read {
        Ok((entries, None)) if entries.len() <= remaining => {
            progress.record(bounded.memory.into_inner(), entries.len())?;
            Ok(Some(entries))
        }
        // Capacity or an incomplete listing cannot prove a replacement.
        Ok(_) | Err(ScanAbort::MemoryLimit(_)) => Ok(None),
        Err(ScanAbort::Preempted) if over_capacity() => Ok(None),
        Err(error) => Err(error),
    }
}

impl RowDelta {
    pub(super) fn row_count(&self) -> usize {
        self.removed.len() as usize + self.added.len()
    }

    pub(super) fn memory(&self) -> usize {
        self.removed.serialized_size()
            + self.added.capacity() * size_of::<AddedRow>()
            + self
                .added
                .iter()
                .map(|row| row.entry.path.as_os_str().len() + row.entry.name.len())
                .sum::<usize>()
    }

    pub(super) fn merge_folders<'a>(folders: impl Iterator<Item = &'a Self>) -> Option<Self> {
        let mut merged = Self::default();
        for part in folders {
            if merged.row_count() + part.row_count() > MAX_DELTA_ROWS {
                return None;
            }
            merged.removed |= &part.removed;
            merged.added.extend(part.added.iter().cloned());
        }
        merged
            .added
            .sort_unstable_by_key(|entry| (entry.anchor, Reverse(entry.depth), entry.order));
        Some(merged)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;
    use crate::{browser::ListingOptions, search::merged_rows::merged_rows};

    #[test]
    fn replace_subtree_matches_live_dfs_for_rename_and_rejects_missing_base_listing() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "altove-subtree-delta-{}-{nonce}",
            std::process::id()
        )));
        let parent = fixture.0.join("branch");
        let old = parent.join("old");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("leaf.txt"), "leaf").unwrap();
        fs::write(parent.join("beside.txt"), "beside").unwrap();
        fs::write(fixture.0.join("outside.txt"), "outside").unwrap();

        let key = Key::new(fixture.0.clone(), ListingOptions::default());
        let scan = || {
            super::super::scan(
                &key,
                None,
                &super::super::Dirty::all(),
                &AtomicUsize::new(0),
                &|| false,
                &|| usize::MAX,
            )
            .unwrap()
        };
        let snapshot = scan();
        fs::rename(&old, parent.join("renamed")).unwrap();
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &AtomicUsize::new(0),
            should_stop: &|| false,
            limit: &|| usize::MAX,
        };
        let (current, error) = read_dir(&parent, key.options(), &progress).unwrap();
        assert!(error.is_none());
        let SubtreeReplacement::Applied(delta) =
            replace_subtree(&snapshot, &parent, current.clone(), &key, &progress).unwrap()
        else {
            panic!("complete branch was not replaced");
        };
        let live = scan();
        assert!(
            merged_rows(snapshot.rows.iter(), &delta)
                .map(|entry| entry.path())
                .eq(live.rows.iter().map(|entry| entry.path()))
        );

        fs::rename(parent.join("renamed"), parent.join("moved-again")).unwrap();
        assert!(matches!(
            replace_subtree(&snapshot, &parent, current.clone(), &key, &progress).unwrap(),
            SubtreeReplacement::NeedsRelist
        ));

        let mut incomplete = snapshot;
        Arc::make_mut(&mut incomplete.directories).remove(old.as_path());
        assert!(matches!(
            replace_subtree(&incomplete, &parent, current, &key, &progress).unwrap(),
            SubtreeReplacement::Declined
        ));
    }
}

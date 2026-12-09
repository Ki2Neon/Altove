use std::{
    cmp::Reverse,
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use super::{
    AddedRow, DirectoryListing, Key, MAX_DIRECTORY_EVENT_FOLDERS, MAX_METADATA_OVERRIDES, RowDelta,
    RowRef, ScanAbort, ScanProgress, Snapshot, can_descend, directory_reachable, entry_memory,
    read_listing, traversable_path,
};
use crate::browser::{Entry, EntryMetadata, REPARSE_POINT};
use crate::search::local_directory::file_id;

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

/// A sparse patch for strictly additive directory topology. The caller still
/// has to reconcile independent dirty descendants and fence the watch cursor.
pub(super) fn insert_subtrees<'a>(
    snapshot: &'a Snapshot,
    parent: &Path,
    current: &[Entry],
    current_ids: &[u64],
    key: &Key,
    progress: &ScanProgress<'_>,
) -> Result<Option<(RowDelta, FixedMetadata<'a>)>, ScanAbort> {
    progress.check()?;
    if current.len() != current_ids.len()
        || snapshot.branch_owner(parent).is_some()
        || snapshot.folder_deltas.contains_key(parent)
    {
        return Ok(None);
    }
    let (Some(base), Some(range), Ok(relative)) = (
        snapshot.directories.get(parent),
        snapshot.ranges.get(parent),
        parent.strip_prefix(&key.root),
    ) else {
        return Ok(None);
    };
    let Some(base_ids) = snapshot
        .file_identities
        .as_ref()
        .and_then(|identities| identities.files.get(parent))
        .filter(|ids| ids.len() == base.len())
    else {
        return Ok(None);
    };
    if current.len() <= base.len()
        || current.len() - base.len() > MAX_DELTA_ROWS
        || range.end > snapshot.rows.len()
        || range.start > range.end
    {
        return Ok(None);
    }

    let mut retained = base.iter().zip(base_ids.iter().copied()).peekable();
    let mut next_row = range.start;
    let mut new_rows = Vec::new();
    let mut new_names = HashSet::new();
    let mut fixed_metadata = Vec::new();
    for (entry, &id) in current.iter().zip(current_ids) {
        progress.check()?;
        if id == 0
            || entry.path.parent() != Some(parent)
            || entry.path.file_name() != Some(entry.name.as_os_str())
        {
            return Ok(None);
        }
        if let Some(&(old, old_id)) = retained.peek()
            && same_key(old, entry)
        {
            if id != old_id
                || snapshot
                    .rows
                    .get(next_row)
                    .is_none_or(|row| !same_key(row, entry))
                || u32::try_from(next_row)
                    .ok()
                    .is_none_or(|row| snapshot.delta.removed.contains(row))
            {
                return Ok(None);
            }
            retained.next();
            next_row += 1;
            if let Some(child) = traversable_path(old) {
                let Some(child_range) = snapshot.ranges.get(child) else {
                    return Ok(None);
                };
                if child_range.start != next_row
                    || child_range.end < next_row
                    || child_range.end > range.end
                {
                    return Ok(None);
                }
                next_row = child_range.end;
            }
            if snapshot
                .metadata
                .get(&entry.path)
                .cloned()
                .unwrap_or_else(|| old.metadata())
                != entry.metadata
            {
                if fixed_metadata.len() == MAX_METADATA_OVERRIDES {
                    return Ok(None);
                }
                fixed_metadata.push((old, entry.metadata.clone()));
            }
        } else {
            if new_rows.len() == MAX_DELTA_ROWS || !new_names.insert(entry.name.as_os_str()) {
                return Ok(None);
            }
            new_rows.push((next_row, entry, id));
        }
    }
    if retained.next().is_some()
        || next_row != range.end
        || base.iter().any(|row| new_names.contains(row.name()))
        || !new_rows.iter().any(|(_, entry, _)| can_descend(entry))
    {
        return Ok(None);
    }
    let overlaps = |candidate: &Path| {
        candidate.ancestors().any(|path| {
            path.parent() == Some(parent)
                && path
                    .file_name()
                    .is_some_and(|name| new_names.contains(name))
        })
    };
    if snapshot
        .folder_deltas
        .keys()
        .chain(snapshot.branch_deltas.keys())
        .any(|path| overlaps(path))
        || snapshot
            .row_deltas()
            .flat_map(|delta| &delta.added)
            .any(|old| overlaps(&old.entry.path))
    {
        return Ok(None);
    }

    let scanned = AtomicUsize::new(0);
    let available = || (progress.limit)().saturating_sub(progress.memory.load(Ordering::Relaxed));
    let staged = ScanProgress {
        memory: AtomicUsize::new(0),
        processed: &scanned,
        should_stop: progress.should_stop,
        limit: &available,
    };
    let depth = relative.components().count() + 1;
    let mut rows = Vec::new();
    let mut live_folders = 0;
    let mut scheduled = new_rows.len();
    for (anchor, entry, id) in new_rows {
        match append_new_tree(
            &mut rows,
            (anchor, depth, entry, id),
            &mut live_folders,
            &mut scheduled,
            key,
            &staged,
        ) {
            Ok(true) => {}
            Ok(false) | Err(ScanAbort::MemoryLimit(_)) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    progress.record(staged.memory.into_inner(), scanned.into_inner())?;
    Ok(Some((
        RowDelta {
            added: rows,
            ..RowDelta::default()
        },
        fixed_metadata,
    )))
}

type IdentifiedEntries = std::iter::Zip<std::vec::IntoIter<Entry>, std::vec::IntoIter<u64>>;

fn append_new_tree(
    rows: &mut Vec<AddedRow>,
    (anchor, depth, root, id): (usize, usize, &Entry, u64),
    live_folders: &mut usize,
    scheduled: &mut usize,
    key: &Key,
    progress: &ScanProgress<'_>,
) -> Result<bool, ScanAbort> {
    progress.record(entry_memory(root), 0)?;
    let mut first = Some((root.clone(), id));
    let mut stack = Vec::<(PathBuf, IdentifiedEntries)>::new();
    loop {
        progress.check()?;
        let (entry, id) = if let Some(first) = first.take() {
            first
        } else if let Some((parent, children)) = stack.last_mut() {
            let Some((entry, id)) = children.next() else {
                stack.pop();
                continue;
            };
            if id == 0 || entry.path.parent() != Some(parent.as_path()) {
                return Ok(false);
            }
            (entry, id)
        } else {
            return Ok(true);
        };
        if can_descend(&entry) {
            *live_folders += 1;
            if *live_folders > MAX_DIRECTORY_EVENT_FOLDERS
                || !matches!(directory_reachable(key, &entry.path), Ok(true))
                || file_id(&entry.path) != Some(id)
            {
                return Ok(false);
            }
            let Some((entries, Some(ids))) = read_subtree_children(
                key,
                &entry.path,
                MAX_DELTA_ROWS - *scheduled,
                progress,
                true,
            )?
            else {
                return Ok(false);
            };
            if ids.len() != entries.len()
                || file_id(&entry.path) != Some(id)
                || !matches!(directory_reachable(key, &entry.path), Ok(true))
            {
                return Ok(false);
            }
            *scheduled += entries.len();
            stack.push((entry.path.clone(), entries.into_iter().zip(ids)));
        }
        rows.push(AddedRow {
            anchor,
            depth,
            order: rows.len(),
            entry,
        });
    }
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
            let Some((children, _)) = read_subtree_children(
                key,
                &entry.path,
                remaining - scheduled_rows,
                progress,
                false,
            )?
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
    capture_ids: bool,
) -> Result<Option<(Vec<Entry>, Option<Vec<u64>>)>, ScanAbort> {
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
    let read = read_listing(path, key.options(), &bounded, capture_ids);
    progress.check()?;
    match read {
        Ok((entries, None, ids)) if entries.len() <= remaining => {
            progress.record(bounded.memory.into_inner(), entries.len())?;
            Ok(Some((entries, ids)))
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
    use crate::{
        browser::ListingOptions,
        search::{catalogue::read_dir, merged_rows::merged_rows},
    };

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> Fixture {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Fixture(std::env::temp_dir().join(format!(
            "altove-subtree-delta-{}-{nonce}",
            std::process::id()
        )))
    }

    #[test]
    fn replace_subtree_matches_live_dfs_for_rename_and_rejects_missing_base_listing() {
        let fixture = fixture();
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

    #[cfg(windows)]
    #[test]
    fn inserted_subtree_preserves_large_base_and_existing_child_tail() {
        use crate::{
            browser::EntryKind,
            search::catalogue::{checkpoint::FileIdentities, directory_layout},
        };

        let fixture = fixture();
        let root = &fixture.0;
        let old = root.join("a-old");
        let new = root.join("z-new");
        fs::create_dir_all(&old).unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let stop = || false;
        let limit = || usize::MAX;
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &AtomicUsize::new(0),
            should_stop: &stop,
            limit: &limit,
        };
        let (_, error, ids) = read_listing(root, key.options(), &progress, true).unwrap();
        assert!(error.is_none());
        let mut snapshot = super::super::scan(
            &key,
            None,
            &super::super::Dirty::all(),
            progress.processed,
            &stop,
            &limit,
        )
        .unwrap();
        let entries = (0..=MAX_DELTA_ROWS)
            .map(|number| {
                let name = format!("fake-{number:05}.txt");
                Entry::new(old.join(&name), name.into(), EntryKind::File)
            })
            .collect::<Arc<[_]>>();
        Arc::make_mut(&mut snapshot.directories)
            .insert(old.as_path().into(), DirectoryListing::dense(entries));
        let layout =
            directory_layout(root, &snapshot.directories, &Default::default(), &progress).unwrap();
        snapshot.rows = layout.rows;
        snapshot.ranges = layout.ranges;
        snapshot.file_identities = Some(Arc::new(FileIdentities {
            files: [(root.as_path().into(), ids.unwrap().into())].into(),
            denied: Default::default(),
        }));
        let anchor = snapshot.ranges[root.as_path()].end;
        assert!(anchor > MAX_DELTA_ROWS);
        let prior_tail = old.join("tail.txt");
        let prior = RowDelta {
            added: vec![AddedRow {
                anchor,
                depth: 2,
                order: 0,
                entry: Entry::new(prior_tail.clone(), "tail.txt".into(), EntryKind::File),
            }],
            ..RowDelta::default()
        };
        Arc::make_mut(&mut snapshot.folder_deltas).insert(old, prior.clone());
        snapshot.delta = Arc::new(prior.clone());

        let new_nested = new.join("nested");
        let new_leaf = new_nested.join("inside.txt");
        fs::create_dir_all(&new_nested).unwrap();
        fs::write(&new_leaf, "fresh").unwrap();
        let (live, error, live_ids) = read_listing(root, key.options(), &progress, true).unwrap();
        assert!(error.is_none());
        let mut live_ids = live_ids.unwrap();
        let (insert, _) = insert_subtrees(&snapshot, root, &live, &live_ids, &key, &progress)
            .unwrap()
            .expect("only the new subtree is walked");
        assert!(insert.removed.is_empty());
        assert!(insert.added.iter().all(|row| row.anchor == anchor));
        let combined = RowDelta::merge_folders([&prior, &insert].into_iter()).unwrap();
        let actual = merged_rows(snapshot.rows.iter(), &combined)
            .skip(anchor)
            .map(|row| row.path().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            [prior_tail, new, new_nested.clone(), new_leaf.clone()]
        );

        let old_index = live.iter().position(|row| row.name == "a-old").unwrap();
        live_ids[old_index] ^= 1;
        assert!(
            insert_subtrees(&snapshot, root, &live, &live_ids, &key, &progress)
                .unwrap()
                .is_none()
        );

        let mut first_change = super::super::Dirty {
            dirs: [root.clone()].into(),
            ..super::super::Dirty::default()
        };
        let spliced = super::super::reconcile_listings_with_pool(
            &key,
            &snapshot,
            &mut first_change,
            &stop,
            &limit,
            None,
        )
        .unwrap()
        .expect("the full reconciliation keeps the large base rows");
        assert!(Arc::ptr_eq(&spliced.rows, &snapshot.rows));
        let renamed = new_nested.join("renamed.txt");
        fs::rename(&new_leaf, &renamed).unwrap();
        let mut change = super::super::Dirty {
            dirs: [new_nested].into(),
            ..super::super::Dirty::default()
        };
        let updated = super::super::reconcile_listings_with_pool(
            &key,
            &spliced,
            &mut change,
            &stop,
            &limit,
            None,
        )
        .unwrap()
        .unwrap_or_else(|| {
            super::super::scan(
                &key,
                Some(&spliced),
                &change,
                progress.processed,
                &stop,
                &limit,
            )
            .unwrap()
        });
        let contains = |path: &Path| {
            merged_rows(updated.rows.iter(), &updated.delta).any(|row| row.matches_path(path))
        };
        assert!(!contains(&new_leaf));
        assert!(contains(&renamed));
    }

    #[cfg(windows)]
    #[test]
    fn inserted_subtree_rejects_removed_reordered_and_unopenable_entries() {
        use crate::search::catalogue::checkpoint::FileIdentities;

        let fixture = fixture();
        let root = &fixture.0;
        let old_left = root.join("a-old");
        let old_right = root.join("b-old");
        fs::create_dir_all(&old_left).unwrap();
        fs::create_dir(&old_right).unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let stop = || false;
        let limit = || usize::MAX;
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &AtomicUsize::new(0),
            should_stop: &stop,
            limit: &limit,
        };
        let (_, error, ids) = read_listing(root, key.options(), &progress, true).unwrap();
        assert!(error.is_none());
        let mut snapshot = super::super::scan(
            &key,
            None,
            &super::super::Dirty::all(),
            progress.processed,
            &stop,
            &limit,
        )
        .unwrap();
        snapshot.file_identities = Some(Arc::new(FileIdentities {
            files: [(root.as_path().into(), ids.unwrap().into())].into(),
            denied: Default::default(),
        }));
        let stale = root.join("z-new");
        fs::create_dir(&stale).unwrap();
        let (live, error, ids) = read_listing(root, key.options(), &progress, true).unwrap();
        assert!(error.is_none());
        let ids = ids.unwrap();
        let mut reordered = live.clone();
        let mut reordered_ids = ids.clone();
        reordered.swap(0, 1);
        reordered_ids.swap(0, 1);
        let attempt = |rows: &[Entry], ids: &[u64]| {
            insert_subtrees(&snapshot, root, rows, ids, &key, &progress).unwrap()
        };
        assert!(attempt(&reordered, &reordered_ids).is_none());
        assert!(attempt(&live[1..], &ids[1..]).is_none());
        assert!(attempt(&live, &ids[1..]).is_none());
        fs::rename(&stale, root.join("missing-from-live-listing")).unwrap();
        assert!(attempt(&live, &ids).is_none());
    }
}

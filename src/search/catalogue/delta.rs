use std::{cmp::Reverse, collections::VecDeque, path::Path};

use super::{AddedRow, RowDelta, Snapshot, can_descend};
use crate::browser::{Entry, EntryMetadata};

pub(super) const MAX_DELTA_ROWS: usize = 8_192;

pub(super) fn same_key(first: &Entry, second: &Entry) -> bool {
    first.path == second.path
        && first.name == second.name
        && first.kind == second.kind
        && first.metadata.attributes == second.metadata.attributes
}

type FixedMetadata<'a> = Vec<(&'a Entry, EntryMetadata)>;

pub(super) enum FolderDeltaError {
    Capacity,
    BaseRange,
    Topology,
}

pub(super) fn folder_delta<'a>(
    snapshot: &Snapshot,
    base: &'a [Entry],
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
    for entry in base {
        if can_descend(entry) {
            let children = snapshot
                .ranges
                .get(&entry.path)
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

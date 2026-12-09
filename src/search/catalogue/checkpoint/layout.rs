use smallvec::SmallVec;
use std::{ops::Range, path::Path, sync::Arc};

use super::super::{
    Coverage, DirectoryKey, DirectoryLayout, DirectoryListing, DirectoryRanges, OrderedRows,
    RowLocation,
};

#[derive(Clone, Copy)]
pub(super) struct Run {
    pub(super) first: u32,
    pub(super) len: u16,
}

pub(super) struct RecordOrder {
    pub(super) range: Option<Range<usize>>,
    pub(super) runs: Runs,
}

pub(super) type Runs = SmallVec<[Run; 2]>;

const UNASSIGNED: u32 = u32::MAX;

pub(super) struct LayoutBuilder {
    positions: Vec<RowLocation>,
    listings: Vec<Arc<DirectoryListing>>,
    ranges: DirectoryRanges,
    assigned: usize,
}

impl LayoutBuilder {
    pub(super) fn new(total_rows: usize, folders: usize) -> Option<Self> {
        u32::try_from(total_rows).ok()?;
        let mut positions = Vec::new();
        positions.try_reserve_exact(total_rows).ok()?;
        positions.resize(
            total_rows,
            RowLocation {
                listing: UNASSIGNED,
                offset: 0,
            },
        );
        let mut listings = Vec::new();
        listings.try_reserve_exact(folders).ok()?;
        let mut ranges = DirectoryRanges::new();
        ranges.try_reserve(folders).ok()?;
        Some(Self {
            positions,
            listings,
            ranges,
            assigned: 0,
        })
    }

    pub(super) fn add_directory(
        &mut self,
        path: &DirectoryKey,
        entries: &Arc<DirectoryListing>,
        order: &RecordOrder,
    ) -> Option<()> {
        let range = order.range.clone()?;
        if range.is_empty() != entries.is_empty()
            || order.runs.first().map(|run| run.first as usize)
                != (!entries.is_empty()).then_some(range.start)
        {
            return None;
        }
        let listing = u32::try_from(self.listings.len())
            .ok()
            .filter(|&index| index != UNASSIGNED)?;
        let row_count = u32::try_from(entries.len()).ok()?;
        let mut local = 0_u32;
        let mut previous_end = range.start;
        for run in &order.runs {
            let first = run.first as usize;
            let end = first.checked_add(usize::from(run.len))?;
            let local_end = local.checked_add(u32::from(run.len))?;
            if first < previous_end || end > range.end || run.len == 0 || local_end > row_count {
                return None;
            }
            for slot in self.positions.get_mut(first..end)? {
                if slot.listing != UNASSIGNED {
                    return None;
                }
                *slot = RowLocation {
                    listing,
                    offset: local,
                };
                local += 1;
            }
            previous_end = end;
        }
        if local != row_count {
            return None;
        }
        self.add_range(path, range)?;
        self.assigned += entries.len();
        self.listings.push(entries.clone());
        Some(())
    }

    pub(super) fn add_denied(&mut self, path: &DirectoryKey, order: &RecordOrder) -> Option<()> {
        let range = order.range.clone()?;
        if !range.is_empty() || !order.runs.is_empty() {
            return None;
        }
        self.add_range(path, range)
    }

    fn add_range(&mut self, path: &DirectoryKey, range: Range<usize>) -> Option<()> {
        if range.end < range.start || range.end > self.positions.len() {
            return None;
        }
        self.ranges
            .insert(path.clone(), range)
            .is_none()
            .then_some(())
    }

    pub(super) fn finish(self, root: &Path, denied_count: usize) -> Option<DirectoryLayout> {
        if self.assigned != self.positions.len()
            || self.ranges.get(root) != Some(&(0..self.positions.len()))
        {
            return None;
        }
        Some(DirectoryLayout {
            ranges: Arc::new(self.ranges),
            rows: Arc::new(OrderedRows::from_listings(self.listings, self.positions)),
            coverage: Coverage {
                denied: denied_count,
                warning: None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::{Entry, EntryKind};

    fn order(range: Range<usize>, runs: &[(u32, u16)]) -> RecordOrder {
        RecordOrder {
            range: Some(range),
            runs: runs
                .iter()
                .map(|&(first, len)| Run { first, len })
                .collect(),
        }
    }

    #[test]
    fn saved_layout_places_interleaved_listings_in_dfs_order() {
        let root = Path::new("root");
        let root_key = DirectoryKey::from(root);
        let child = root.join("child");
        let child_key = DirectoryKey::from(child.as_path());
        let denied = root.join("denied");
        let denied_key = DirectoryKey::from(denied.as_path());
        let parent_rows = DirectoryListing::dense(Arc::from([
            Entry::new(child.clone(), "child".into(), EntryKind::Directory),
            Entry::new(root.join("end"), "end".into(), EntryKind::File),
            Entry::new(denied.clone(), "denied".into(), EntryKind::Directory),
        ]));
        let child_rows = DirectoryListing::dense(Arc::from([
            Entry::new(child.join("a"), "a".into(), EntryKind::File),
            Entry::new(child.join("b"), "b".into(), EntryKind::File),
        ]));

        let mut builder = LayoutBuilder::new(5, 2).unwrap();
        builder
            .add_directory(&child_key, &child_rows, &order(1..3, &[(1, 2)]))
            .unwrap();
        builder
            .add_directory(&root_key, &parent_rows, &order(0..5, &[(0, 1), (3, 2)]))
            .unwrap();
        builder.add_denied(&denied_key, &order(5..5, &[])).unwrap();
        let layout = builder.finish(root, 1).unwrap();
        assert_eq!(layout.coverage.denied, 1);
        assert_eq!(layout.ranges[child.as_path()], 1..3);
        assert_eq!(layout.ranges[denied.as_path()], 5..5);
        assert!(
            layout
                .rows
                .iter()
                .map(|row| row.name().to_str().unwrap())
                .eq(["child", "a", "b", "end", "denied"])
        );

        let mut duplicate = LayoutBuilder::new(5, 2).unwrap();
        duplicate
            .add_directory(&child_key, &child_rows, &order(1..3, &[(1, 2)]))
            .unwrap();
        assert!(
            duplicate
                .add_directory(&root_key, &parent_rows, &order(0..5, &[(0, 2), (3, 1)]))
                .is_none()
        );

        let mut missing = LayoutBuilder::new(5, 2).unwrap();
        missing
            .add_directory(&root_key, &parent_rows, &order(0..5, &[(0, 1), (3, 2)]))
            .unwrap();
        assert!(missing.finish(root, 0).is_none());
    }
}

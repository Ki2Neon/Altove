use super::{catalogue::RowDelta, rows::RowRef};

pub(super) fn merged_rows<'a>(
    entries: impl Iterator<Item = RowRef<'a>> + 'a,
    delta: &'a RowDelta,
) -> impl Iterator<Item = RowRef<'a>> {
    let mut base = entries.enumerate().peekable();
    let mut added = delta.added.iter().peekable();
    let mut removed = delta.removed.iter().map(|row| row as usize).peekable();

    std::iter::from_fn(move || {
        loop {
            if let Some(next) =
                added.next_if(|added| base.peek().is_none_or(|(row, _)| added.anchor <= *row))
            {
                return Some(RowRef::from(&next.entry));
            }
            let (row, entry) = base.next()?;
            if removed.next_if_eq(&row).is_none() {
                return Some(entry);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        browser::{Entry, EntryKind},
        search::catalogue::AddedRow,
    };

    fn entry(name: &str) -> Entry {
        Entry::new(name.into(), name.into(), EntryKind::File)
    }

    fn added(anchor: usize, depth: usize, order: usize, name: &str) -> AddedRow {
        AddedRow {
            anchor,
            depth,
            order,
            entry: entry(name),
        }
    }

    #[test]
    fn merges_additions_before_base_rows_and_at_end() {
        let entries = [entry("removed-first"), entry("base"), entry("removed-last")];
        let delta = RowDelta {
            removed: [0, 2].into_iter().collect(),
            added: vec![
                added(0, 1, 0, "start"),
                added(1, 2, 10, "deeper"),
                added(1, 1, 0, "before"),
                added(1, 1, 1, "also-before"),
                added(2, 1, 0, "replace-last"),
                added(3, 1, 0, "end"),
            ],
        };
        let actual: Vec<_> = merged_rows(entries.iter().map(RowRef::from), &delta)
            .map(|entry| entry.name().to_str().unwrap())
            .collect();
        assert_eq!(
            actual,
            [
                "start",
                "deeper",
                "before",
                "also-before",
                "base",
                "replace-last",
                "end"
            ]
        );
    }

    #[test]
    fn handles_empty_base_and_all_base_rows_removed() {
        assert!(
            merged_rows(std::iter::empty(), &RowDelta::default())
                .next()
                .is_none()
        );

        let delta = RowDelta {
            added: vec![added(0, 1, 0, "only")],
            ..RowDelta::default()
        };
        assert_eq!(
            merged_rows(std::iter::empty(), &delta)
                .map(|row| row.name().to_str().unwrap())
                .next(),
            Some("only")
        );

        let entries = [entry("removed")];
        let delta = RowDelta {
            removed: [0].into_iter().collect(),
            ..RowDelta::default()
        };
        assert!(
            merged_rows(entries.iter().map(RowRef::from), &delta)
                .next()
                .is_none()
        );
    }
}

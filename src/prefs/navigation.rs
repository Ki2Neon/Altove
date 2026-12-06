use std::{collections::HashSet, path::Path};

use serde::{Deserialize, Serialize};

use super::StoredPath;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KnownLocation {
    Desktop,
    Documents,
    Downloads,
    Pictures,
    Music,
    Videos,
}

impl KnownLocation {
    pub(crate) const ALL: [Self; 6] = [
        Self::Desktop,
        Self::Documents,
        Self::Downloads,
        Self::Pictures,
        Self::Music,
        Self::Videos,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Desktop => "デスクトップ",
            Self::Documents => "ドキュメント",
            Self::Downloads => "ダウンロード",
            Self::Pictures => "ピクチャ",
            Self::Music => "ミュージック",
            Self::Videos => "ビデオ",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Shortcut {
    pub(crate) id: u64,
    #[serde(flatten)]
    pub(crate) kind: ShortcutKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ShortcutKind {
    Known {
        location: KnownLocation,
    },
    Folder {
        path: StoredPath,
    },
    Group {
        name: String,
        children: Vec<Shortcut>,
    },
    Separator,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct QuickAccess {
    pub(crate) entries: Vec<Shortcut>,
    next_id: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ShortcutDrop {
    Before(u64),
    After(u64),
    Into(u64),
    End,
}

impl Default for QuickAccess {
    fn default() -> Self {
        let mut access = Self {
            entries: Vec::new(),
            next_id: 1,
        };
        for location in KnownLocation::ALL {
            access.add(ShortcutKind::Known { location });
        }
        access
    }
}

impl QuickAccess {
    pub(crate) fn add(&mut self, kind: ShortcutKind) {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(Shortcut { id, kind });
    }

    pub(crate) fn add_folder(&mut self, path: &Path) {
        self.insert_folder(path, ShortcutDrop::End);
    }

    pub(crate) fn can_insert(&self, drop: ShortcutDrop) -> bool {
        match drop {
            ShortcutDrop::End => true,
            ShortcutDrop::Before(target) | ShortcutDrop::After(target) => {
                find(&self.entries, target).is_some()
            }
            ShortcutDrop::Into(target) => find(&self.entries, target)
                .is_some_and(|item| matches!(item.kind, ShortcutKind::Group { .. })),
        }
    }

    pub(crate) fn insert_folder(&mut self, path: &Path, drop: ShortcutDrop) -> Option<u64> {
        let path = StoredPath::from_path(path);
        if !path.path().is_absolute()
            || self.entries.iter().any(|item| item.has_path(&path))
            || !self.can_insert(drop)
        {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        let item = Shortcut {
            id,
            kind: ShortcutKind::Folder { path },
        };
        match drop {
            ShortcutDrop::End => self.entries.push(item),
            ShortcutDrop::Before(target) | ShortcutDrop::After(target) => {
                let (entries, index) = find_parent(&mut self.entries, target)
                    .expect("validated insertion target exists");
                entries.insert(
                    index + usize::from(matches!(drop, ShortcutDrop::After(_))),
                    item,
                );
            }
            ShortcutDrop::Into(target) => {
                let (entries, index) = find_parent(&mut self.entries, target)
                    .expect("validated insertion group exists");
                let ShortcutKind::Group { children, .. } = &mut entries[index].kind else {
                    unreachable!("validated insertion target is a group");
                };
                children.push(item);
            }
        }
        Some(id)
    }

    pub(crate) fn remove(&mut self, id: u64) {
        if let Some((entries, index)) = find_parent(&mut self.entries, id) {
            let removed = entries.remove(index);
            if let ShortcutKind::Group { children, .. } = removed.kind {
                entries.splice(index..index, children);
            }
        }
    }

    pub(crate) fn rename_group(&mut self, id: u64, label: String) {
        if let Some((entries, index)) = find_parent(&mut self.entries, id)
            && let ShortcutKind::Group { name, .. } = &mut entries[index].kind
        {
            *name = label;
        }
    }

    pub(crate) fn can_move(&self, id: u64, drop: ShortcutDrop) -> bool {
        let Some(source) = find(&self.entries, id) else {
            return false;
        };
        match drop {
            ShortcutDrop::End => true,
            ShortcutDrop::Before(target) | ShortcutDrop::After(target) => {
                !source.contains(target) && find(&self.entries, target).is_some()
            }
            ShortcutDrop::Into(target) => {
                !source.contains(target)
                    && find(&self.entries, target)
                        .is_some_and(|node| matches!(node.kind, ShortcutKind::Group { .. }))
            }
        }
    }

    pub(crate) fn move_item(&mut self, id: u64, drop: ShortcutDrop) -> bool {
        if !self.can_move(id, drop) {
            return false;
        }
        let Some((entries, index)) = find_parent(&mut self.entries, id) else {
            return false;
        };
        let item = entries.remove(index);
        match drop {
            ShortcutDrop::End => self.entries.push(item),
            ShortcutDrop::Before(target) | ShortcutDrop::After(target) => {
                let (entries, index) = find_parent(&mut self.entries, target)
                    .expect("validated drop destination is outside the moved shortcut");
                entries.insert(
                    index + usize::from(matches!(drop, ShortcutDrop::After(_))),
                    item,
                );
            }
            ShortcutDrop::Into(target) => {
                let (entries, index) = find_parent(&mut self.entries, target)
                    .expect("validated group is outside the moved shortcut");
                let ShortcutKind::Group { children, .. } = &mut entries[index].kind else {
                    unreachable!("validated destination is a group");
                };
                children.push(item);
            }
        }
        true
    }

    pub(super) fn normalize(&mut self) {
        // The eventual counter stays above valid saved IDs and below integer overflow.
        fn collect(entries: &[Shortcut], ids: &mut HashSet<u64>) {
            for item in entries {
                if (1..u64::MAX / 2).contains(&item.id) {
                    ids.insert(item.id);
                }
                if let ShortcutKind::Group { children, .. } = &item.kind {
                    collect(children, ids);
                }
            }
        }
        fn repair(entries: &mut [Shortcut], remaining: &mut HashSet<u64>, next: &mut u64) {
            for item in entries {
                if !remaining.remove(&item.id) {
                    item.id = *next;
                    *next += 1;
                }
                if let ShortcutKind::Group { children, .. } = &mut item.kind {
                    repair(children, remaining, next);
                }
            }
        }
        let mut ids = HashSet::new();
        collect(&self.entries, &mut ids);
        let mut next =
            (ids.iter().max().copied().unwrap_or(0) + 1).max(self.next_id.clamp(1, u64::MAX / 2));
        repair(&mut self.entries, &mut ids, &mut next);
        self.next_id = next;
    }
}

impl Shortcut {
    fn contains(&self, id: u64) -> bool {
        self.id == id
            || matches!(&self.kind, ShortcutKind::Group { children, .. } if find(children, id).is_some())
    }

    fn has_path(&self, candidate: &StoredPath) -> bool {
        match &self.kind {
            ShortcutKind::Folder { path } => path == candidate,
            ShortcutKind::Group { children, .. } => {
                children.iter().any(|child| child.has_path(candidate))
            }
            _ => false,
        }
    }
}

fn find(entries: &[Shortcut], id: u64) -> Option<&Shortcut> {
    for item in entries {
        if item.id == id {
            return Some(item);
        }
        if let ShortcutKind::Group { children, .. } = &item.kind
            && let Some(child) = find(children, id)
        {
            return Some(child);
        }
    }
    None
}

fn find_parent(entries: &mut Vec<Shortcut>, id: u64) -> Option<(&mut Vec<Shortcut>, usize)> {
    if let Some(index) = entries.iter().position(|item| item.id == id) {
        return Some((entries, index));
    }
    for item in entries {
        if let ShortcutKind::Group { children, .. } = &mut item.kind
            && let Some(found) = find_parent(children, id)
        {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_pins_use_group_and_row_boundaries_without_duplicate_ids() {
        let mut tree = QuickAccess {
            entries: vec![],
            next_id: 1,
        };
        tree.add(ShortcutKind::Group {
            name: "group".into(),
            children: vec![],
        });
        let folder = Path::new(r"C:\folder");
        let before = Path::new(r"C:\before");
        let after = Path::new(r"C:\after");
        let last = Path::new(r"C:\last");
        assert_eq!(tree.insert_folder(folder, ShortcutDrop::Into(1)), Some(2));
        assert_eq!(tree.insert_folder(folder, ShortcutDrop::End), None);
        assert_eq!(tree.insert_folder(after, ShortcutDrop::Into(2)), None);
        assert_eq!(tree.insert_folder(after, ShortcutDrop::After(99)), None);
        assert_eq!(
            tree.insert_folder(Path::new("relative"), ShortcutDrop::End),
            None
        );
        assert_eq!(tree.insert_folder(before, ShortcutDrop::Before(2)), Some(3));
        assert_eq!(tree.insert_folder(after, ShortcutDrop::After(2)), Some(4));
        assert_eq!(tree.insert_folder(last, ShortcutDrop::End), Some(5));
        assert_eq!(
            tree.entries.iter().map(|row| row.id).collect::<Vec<_>>(),
            [1, 5]
        );
        let ShortcutKind::Group { children, .. } = &tree.entries[0].kind else {
            panic!("expected group")
        };
        assert_eq!(
            children.iter().map(|row| row.id).collect::<Vec<_>>(),
            [3, 2, 4]
        );
    }

    #[test]
    fn moves_across_levels_without_allowing_cycles() {
        let mut tree = QuickAccess {
            entries: vec![],
            next_id: 1,
        };
        tree.add(ShortcutKind::Separator);
        for name in ["outer", "inner"] {
            tree.add(ShortcutKind::Group {
                name: name.into(),
                children: vec![],
            });
        }
        assert!(tree.move_item(3, ShortcutDrop::Into(2)));
        let nested = tree.clone();
        assert!(!tree.move_item(2, ShortcutDrop::Into(3)));
        assert!(!tree.move_item(3, ShortcutDrop::Before(3)));
        assert!(!tree.move_item(1, ShortcutDrop::Into(1)));
        assert!(!tree.move_item(1, ShortcutDrop::After(4)));
        assert_eq!(tree, nested);
        assert!(tree.move_item(1, ShortcutDrop::Into(3)));
        assert!(tree.move_item(1, ShortcutDrop::Before(2)));
        tree.remove(2);
        assert_eq!(
            tree.entries.iter().map(|item| item.id).collect::<Vec<_>>(),
            vec![1, 3]
        );
        assert!(tree.move_item(1, ShortcutDrop::End));
        assert_eq!(
            tree.entries.iter().map(|item| item.id).collect::<Vec<_>>(),
            vec![3, 1]
        );
    }
}

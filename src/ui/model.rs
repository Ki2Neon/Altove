use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::{
    browser::{Entry, EntryKind},
    presentation::{AssetTarget, Place, ShellRow},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Location {
    Folder(PathBuf),
    Home,
    ThisPc,
    Network,
    RecycleBin,
    Shell { pidl: Vec<u8>, name: OsString },
}

impl Location {
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Folder(path) => Some(path),
            _ => None,
        }
    }

    pub fn place(&self) -> Option<Place> {
        match self {
            Self::ThisPc => Some(Place::ThisPc),
            Self::Network => Some(Place::Network),
            Self::RecycleBin => Some(Place::RecycleBin),
            Self::Shell { pidl, .. } => Some(Place::Shell(pidl.clone())),
            _ => None,
        }
    }

    pub fn label(&self) -> &OsStr {
        match self {
            Self::Folder(path) => path.file_name().unwrap_or(path.as_os_str()),
            Self::Home => OsStr::new("ホーム"),
            Self::ThisPc => OsStr::new("PC"),
            Self::Network => OsStr::new("ネットワーク"),
            Self::RecycleBin => OsStr::new("ごみ箱"),
            Self::Shell { name, .. } => name,
        }
    }

    pub fn address(&self) -> String {
        self.path()
            .map_or_else(|| self.label(), Path::as_os_str)
            .to_string_lossy()
            .into_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum ItemId {
    File(PathBuf),
    Shell(Vec<u8>),
}

impl ItemId {
    pub fn asset(&self) -> AssetTarget {
        match self {
            Self::File(path) => AssetTarget::Path(path.clone()),
            Self::Shell(pidl) => AssetTarget::Shell(pidl.clone()),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Item<'a> {
    File(&'a Entry),
    Shell(&'a ShellRow),
}

impl<'a> Item<'a> {
    pub fn id(self) -> ItemId {
        match self {
            Self::File(item) => ItemId::File(item.path.clone()),
            Self::Shell(item) => {
                if item.pidl.is_empty()
                    && let Some(path) = &item.path
                {
                    ItemId::File(path.clone())
                } else {
                    ItemId::Shell(item.pidl.clone())
                }
            }
        }
    }

    pub fn name(self) -> &'a OsStr {
        match self {
            Self::File(item) => &item.name,
            Self::Shell(item) => &item.name,
        }
    }

    pub fn path(self) -> Option<&'a Path> {
        match self {
            Self::File(item) => Some(&item.path),
            Self::Shell(item) => item.path.as_deref(),
        }
    }

    pub fn original(self) -> Option<&'a Path> {
        match self {
            Self::Shell(item) => item.original.as_deref(),
            _ => None,
        }
    }

    pub fn directory(self) -> bool {
        match self {
            Self::File(item) => item.kind == EntryKind::Directory,
            Self::Shell(item) => item.directory,
        }
    }

    pub fn size(self) -> Option<u64> {
        match self {
            Self::File(item) => item.metadata.size,
            Self::Shell(item) => item.size,
        }
    }

    pub fn modified(self) -> Option<SystemTime> {
        match self {
            Self::File(item) => item.metadata.modified,
            Self::Shell(item) => item.modified,
        }
    }

    pub fn created(self) -> Option<SystemTime> {
        match self {
            Self::File(item) => item.metadata.created,
            Self::Shell(_) => None,
        }
    }

    pub fn location(self) -> Option<Location> {
        if !self.directory() {
            return None;
        }
        if let Some(path) = self.path() {
            return Some(Location::Folder(path.to_path_buf()));
        }
        let Self::Shell(row) = self else { return None };
        Some(Location::Shell {
            pidl: row.pidl.clone(),
            name: row.name.clone(),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Items<'a> {
    Files(&'a [Entry]),
    Shell(&'a [ShellRow]),
}

impl<'a> Items<'a> {
    pub fn len(self) -> usize {
        match self {
            Self::Files(items) => items.len(),
            Self::Shell(items) => items.len(),
        }
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    pub fn get(self, index: usize) -> Option<Item<'a>> {
        match self {
            Self::Files(items) => items.get(index).map(Item::File),
            Self::Shell(items) => items.get(index).map(Item::Shell),
        }
    }

    pub fn iter(self) -> impl Iterator<Item = Item<'a>> {
        (0..self.len()).filter_map(move |index| self.get(index))
    }
}

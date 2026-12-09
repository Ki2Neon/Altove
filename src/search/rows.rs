use std::{
    borrow::Cow,
    ffi::OsStr,
    num::NonZeroU32,
    ops::Range,
    path::Path,
    sync::{Arc, Weak},
    time::{SystemTime, UNIX_EPOCH},
};

use rayon::iter::Either;

use super::local_directory::{ChildPaths, DirectoryName, DirectoryRow};
use crate::browser::{Entry, EntryKind, EntryMetadata};

pub(super) struct DirectoryListing(ListingData);

enum ListingData {
    #[cfg(test)]
    Dense(Arc<[Entry]>),
    Packed(PackedListing),
}

struct PackedListing {
    parent: ChildPaths,
    names: Box<[u8]>,
    rows: Box<[PackedRow]>,
    directories: Box<[Arc<Path>]>,
    directory_bytes: usize,
}

struct PackedRow {
    name_start: u32,
    directory: Option<NonZeroU32>,
    attributes: u32,
    kind: EntryKind,
    detail_flags: u8,
    details: PackedDetails,
}

struct PackedDetails {
    created: SystemTime,
    modified: SystemTime,
    size: u64,
}

const HAS_CREATED: u8 = 1;
const HAS_MODIFIED: u8 = 2;
const HAS_SIZE: u8 = 4;

impl PackedListing {
    fn name(&self, index: usize) -> &OsStr {
        let start = self.rows[index].name_start as usize;
        let end = self
            .rows
            .get(index + 1)
            .map_or(self.names.len(), |row| row.name_start as usize);
        // Row offsets delimit whole names appended as ASCII or copied from
        // an OsStr in this process, including names validated by the decoder.
        unsafe { OsStr::from_encoded_bytes_unchecked(&self.names[start..end]) }
    }
}

pub(super) struct ListingBuilder {
    parent: ChildPaths,
    names: Vec<u8>,
    rows: Vec<PackedRow>,
    directories: Vec<Arc<Path>>,
    directory_bytes: usize,
}

impl ListingBuilder {
    pub(super) fn new(parent: &Path) -> Self {
        Self::with_capacity(parent, 0)
    }

    pub(super) fn with_capacity(parent: &Path, rows: usize) -> Self {
        Self {
            parent: ChildPaths::new(parent),
            names: Vec::new(),
            rows: Vec::with_capacity(rows),
            directories: Vec::new(),
            directory_bytes: 0,
        }
    }

    pub(super) fn push(&mut self, row: DirectoryRow<'_>) -> Option<()> {
        let name_start = u32::try_from(self.names.len()).ok()?;
        let directory = if row.kind == EntryKind::Directory {
            let index = u32::try_from(self.directories.len()).ok()?.checked_add(1)?;
            NonZeroU32::new(index)
        } else {
            None
        };
        match row.name {
            DirectoryName::Os(name) => self.names.extend_from_slice(name.as_encoded_bytes()),
            #[cfg(windows)]
            DirectoryName::Wide(name) => {
                use std::{ffi::OsString, os::windows::ffi::OsStringExt};

                if name.iter().all(|&unit| unit <= 0x7f) {
                    self.names.extend(name.iter().map(|&unit| unit as u8));
                } else {
                    self.names
                        .extend_from_slice(OsString::from_wide(name).as_encoded_bytes());
                }
            }
        }
        if directory.is_some() {
            // This span contains one complete encoded name just appended above.
            let name =
                unsafe { OsStr::from_encoded_bytes_unchecked(&self.names[name_start as usize..]) };
            let path: Arc<Path> = self.parent.join(name).into();
            self.directory_bytes += directory_key_memory(&path);
            self.directories.push(path);
        }
        let metadata = row.metadata;
        let detail_flags = (u8::from(metadata.created.is_some()) * HAS_CREATED)
            | (u8::from(metadata.modified.is_some()) * HAS_MODIFIED)
            | (u8::from(metadata.size.is_some()) * HAS_SIZE);
        self.rows.push(PackedRow {
            name_start,
            directory,
            attributes: metadata.attributes,
            kind: row.kind,
            detail_flags,
            details: PackedDetails {
                created: metadata.created.unwrap_or(UNIX_EPOCH),
                modified: metadata.modified.unwrap_or(UNIX_EPOCH),
                size: metadata.size.unwrap_or_default(),
            },
        });
        Some(())
    }

    pub(super) fn append(&mut self, mut next: Self) -> Option<()> {
        let same_parent = match (&self.parent, &next.parent) {
            (ChildPaths::Prefix(first), ChildPaths::Prefix(next)) => first == next,
            #[cfg(windows)]
            (ChildPaths::Verbatim(first), ChildPaths::Verbatim(next)) => {
                first.as_os_str() == next.as_os_str()
            }
            #[cfg(windows)]
            _ => false,
        };
        if !same_parent {
            return None;
        }
        let name_base = u32::try_from(self.names.len()).ok()?;
        let directory_base = u32::try_from(self.directories.len()).ok()?;
        u32::try_from(self.names.len().checked_add(next.names.len())?).ok()?;
        u32::try_from(self.directories.len().checked_add(next.directories.len())?).ok()?;
        let directory_bytes = self.directory_bytes.checked_add(next.directory_bytes)?;

        // The arena bounds above also bound every start and one-based index.
        for row in &mut next.rows {
            row.name_start += name_base;
            row.directory = row.directory.map(|index| {
                index
                    .checked_add(directory_base)
                    .expect("combined directory index fits")
            });
        }
        self.names.append(&mut next.names);
        self.rows.append(&mut next.rows);
        self.directories.append(&mut next.directories);
        self.directory_bytes = directory_bytes;
        Some(())
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn memory(&self) -> usize {
        listing_header_memory()
            + parent_memory(&self.parent)
            + self.directory_bytes
            + self.names.capacity()
            + self.rows.capacity() * size_of::<PackedRow>()
            + self.directories.capacity() * size_of::<Arc<Path>>()
    }

    pub(super) fn finish(self) -> Arc<DirectoryListing> {
        Arc::new(DirectoryListing(ListingData::Packed(PackedListing {
            parent: self.parent,
            names: self.names.into_boxed_slice(),
            rows: self.rows.into_boxed_slice(),
            directories: self.directories.into_boxed_slice(),
            directory_bytes: self.directory_bytes,
        })))
    }
}

fn listing_header_memory() -> usize {
    size_of::<DirectoryListing>() + size_of::<usize>() * 2
}

pub(super) fn directory_key_memory(path: &Path) -> usize {
    // The shared allocation contains two reference counts and the path bytes.
    let word = size_of::<usize>();
    2 * word + path.as_os_str().len().div_ceil(word) * word
}

fn parent_memory(parent: &ChildPaths) -> usize {
    match parent {
        ChildPaths::Prefix(prefix) => prefix.capacity(),
        #[cfg(windows)]
        ChildPaths::Verbatim(path) => path.capacity(),
    }
}

impl DirectoryListing {
    #[cfg(test)]
    pub(super) fn dense(entries: Arc<[Entry]>) -> Arc<Self> {
        Arc::new(Self(ListingData::Dense(entries)))
    }

    pub(super) fn len(&self) -> usize {
        match &self.0 {
            #[cfg(test)]
            ListingData::Dense(entries) => entries.len(),
            ListingData::Packed(listing) => listing.rows.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn memory(&self) -> usize {
        listing_header_memory()
            + match &self.0 {
                #[cfg(test)]
                ListingData::Dense(entries) => {
                    size_of::<usize>() * 2
                        + entries
                            .iter()
                            .map(|entry| {
                                size_of::<Entry>()
                                    + entry.name.capacity()
                                    + entry.path.capacity()
                                    + 32
                            })
                            .sum::<usize>()
                }
                ListingData::Packed(listing) => {
                    parent_memory(&listing.parent)
                        + listing.directory_bytes
                        + listing.names.len()
                        + size_of_val(&*listing.rows)
                        + size_of_val(&*listing.directories)
                }
            }
    }

    pub(super) fn get(&self, index: usize) -> Option<RowRef<'_>> {
        match &self.0 {
            #[cfg(test)]
            ListingData::Dense(entries) => entries.get(index).map(RowRef::from),
            ListingData::Packed(listing) => {
                (index < listing.rows.len()).then_some(RowRef(RowSource::Packed(listing, index)))
            }
        }
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = RowRef<'_>> + DoubleEndedIterator {
        (0..self.len()).map(|index| self.get(index).expect("directory row in range"))
    }
}

#[derive(Clone, Copy)]
pub(super) struct RowRef<'a>(RowSource<'a>);

#[derive(Clone, Copy)]
enum RowSource<'a> {
    Dense(&'a Entry),
    Packed(&'a PackedListing, usize),
}

impl<'a> From<&'a Entry> for RowRef<'a> {
    fn from(entry: &'a Entry) -> Self {
        Self(RowSource::Dense(entry))
    }
}

impl<'a> RowRef<'a> {
    pub(super) fn as_entry(self) -> Option<&'a Entry> {
        match self.0 {
            RowSource::Dense(entry) => Some(entry),
            RowSource::Packed(_, _) => None,
        }
    }

    pub(super) fn name(self) -> &'a OsStr {
        match self.0 {
            RowSource::Dense(entry) => &entry.name,
            RowSource::Packed(listing, index) => listing.name(index),
        }
    }

    pub(super) fn kind(self) -> EntryKind {
        match self.0 {
            RowSource::Dense(entry) => entry.kind,
            RowSource::Packed(listing, index) => listing.rows[index].kind,
        }
    }

    pub(super) fn attributes(self) -> u32 {
        match self.0 {
            RowSource::Dense(entry) => entry.metadata.attributes,
            RowSource::Packed(listing, index) => listing.rows[index].attributes,
        }
    }

    pub(super) fn metadata(self) -> EntryMetadata {
        match self.0 {
            RowSource::Dense(entry) => entry.metadata.clone(),
            RowSource::Packed(listing, index) => {
                let row = &listing.rows[index];
                let details = &row.details;
                EntryMetadata {
                    created: (row.detail_flags & HAS_CREATED != 0).then_some(details.created),
                    modified: (row.detail_flags & HAS_MODIFIED != 0).then_some(details.modified),
                    size: (row.detail_flags & HAS_SIZE != 0).then_some(details.size),
                    attributes: row.attributes,
                }
            }
        }
    }

    pub(super) fn compact_parent(self) -> Option<&'a Path> {
        let RowSource::Packed(listing, _) = self.0 else {
            return None;
        };
        match &listing.parent {
            ChildPaths::Prefix(prefix) => Some(Path::new(prefix)),
            #[cfg(windows)]
            ChildPaths::Verbatim(_) => None,
        }
    }

    pub(super) fn directory_path(self) -> Option<&'a Path> {
        match self.0 {
            RowSource::Dense(entry) => {
                (entry.kind == EntryKind::Directory).then_some(entry.path.as_path())
            }
            RowSource::Packed(listing, index) => listing.rows[index]
                .directory
                .map(|directory| listing.directories[directory.get() as usize - 1].as_ref()),
        }
    }

    pub(super) fn shared_directory_path(self) -> Option<Arc<Path>> {
        match self.0 {
            RowSource::Dense(entry) => (entry.kind == EntryKind::Directory)
                .then(|| Arc::<Path>::from(entry.path.as_path())),
            RowSource::Packed(listing, index) => listing.rows[index]
                .directory
                .map(|directory| listing.directories[directory.get() as usize - 1].clone()),
        }
    }

    pub(super) fn matches_path(self, path: &Path) -> bool {
        if let Some(entry) = self.as_entry() {
            return entry.path == path;
        }
        if let Some(directory) = self.directory_path() {
            return directory == path;
        }
        if let Some(parent) = self.compact_parent() {
            return path.parent() == Some(parent) && path.file_name() == Some(self.name());
        }
        self.path().as_ref() == path
    }

    pub(super) fn path(self) -> Cow<'a, Path> {
        match self.0 {
            RowSource::Dense(entry) => Cow::Borrowed(&entry.path),
            RowSource::Packed(listing, index) => self.directory_path().map_or_else(
                || Cow::Owned(listing.parent.join(listing.name(index))),
                Cow::Borrowed,
            ),
        }
    }

    pub(super) fn to_entry(self) -> Entry {
        match self.0 {
            RowSource::Dense(entry) => entry.clone(),
            RowSource::Packed(_, _) => Entry {
                path: self.path().into_owned(),
                name: self.name().to_owned(),
                kind: self.kind(),
                metadata: self.metadata(),
            },
        }
    }
}

#[cfg(test)]
impl PartialEq<&Entry> for RowRef<'_> {
    fn eq(&self, other: &&Entry) -> bool {
        self.name() == other.name
            && self.kind() == other.kind
            && self.metadata() == other.metadata
            && self.path().as_ref() == other.path
    }
}

#[cfg(test)]
impl std::fmt::Debug for RowRef<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.to_entry(), formatter)
    }
}

#[derive(Clone, Copy)]
pub(super) struct RowLocation {
    pub(super) listing: u32,
    pub(super) offset: u32,
}

#[derive(Default)]
pub(super) struct OrderedRows {
    listings: Box<[Arc<DirectoryListing>]>,
    positions: Box<[RowLocation]>,
}

impl OrderedRows {
    #[cfg(test)]
    pub(super) fn new(listings: Vec<Arc<[Entry]>>, positions: Vec<RowLocation>) -> Self {
        Self::from_listings(
            listings.into_iter().map(DirectoryListing::dense).collect(),
            positions,
        )
    }

    pub(super) fn from_listings(
        listings: Vec<Arc<DirectoryListing>>,
        positions: Vec<RowLocation>,
    ) -> Self {
        Self {
            listings: listings.into_boxed_slice(),
            positions: positions.into_boxed_slice(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.positions.len()
    }

    pub(super) fn get(&self, row: usize) -> Option<RowRef<'_>> {
        self.positions.get(row).and_then(|location| {
            self.listings[location.listing as usize].get(location.offset as usize)
        })
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = RowRef<'_>> + DoubleEndedIterator {
        self.iter_positions(&self.positions)
    }

    pub(super) fn range(
        &self,
        range: Range<usize>,
    ) -> Option<impl ExactSizeIterator<Item = RowRef<'_>> + DoubleEndedIterator> {
        Some(self.iter_positions(self.positions.get(range)?))
    }

    fn iter_positions<'a>(
        &'a self,
        positions: &'a [RowLocation],
    ) -> impl ExactSizeIterator<Item = RowRef<'a>> + DoubleEndedIterator {
        positions.iter().map(|location| {
            self.listings[location.listing as usize]
                .get(location.offset as usize)
                .expect("ordered row in range")
        })
    }
}

#[derive(Clone)]
pub(super) enum Rows {
    Listing(Arc<[Entry]>),
    Tree(Arc<OrderedRows>),
}

impl Rows {
    pub(super) fn view(&self) -> RowView<'_> {
        match self {
            Self::Listing(rows) => RowView::Listing(rows),
            Self::Tree(rows) => RowView::Tree(rows),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.view().len()
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = RowRef<'_>> + DoubleEndedIterator {
        match self {
            Self::Listing(rows) => Either::Left(rows.iter().map(RowRef::from)),
            Self::Tree(rows) => Either::Right(rows.iter()),
        }
    }

    pub(super) fn range(
        &self,
        range: Range<usize>,
    ) -> Option<impl ExactSizeIterator<Item = RowRef<'_>> + DoubleEndedIterator> {
        Some(match self {
            Self::Listing(rows) => Either::Left(rows.get(range)?.iter().map(RowRef::from)),
            Self::Tree(rows) => Either::Right(rows.range(range)?),
        })
    }

    pub(super) fn downgrade(&self) -> WeakRows {
        match self {
            Self::Listing(rows) => WeakRows::Listing(Arc::downgrade(rows)),
            Self::Tree(rows) => WeakRows::Tree(Arc::downgrade(rows)),
        }
    }
}

#[derive(Clone)]
pub(super) enum WeakRows {
    Listing(Weak<[Entry]>),
    Tree(Weak<OrderedRows>),
}

impl WeakRows {
    pub(super) fn upgrade(&self) -> Option<Rows> {
        match self {
            Self::Listing(rows) => rows.upgrade().map(Rows::Listing),
            Self::Tree(rows) => rows.upgrade().map(Rows::Tree),
        }
    }

    pub(super) fn strong_count(&self) -> usize {
        match self {
            Self::Listing(rows) => rows.strong_count(),
            Self::Tree(rows) => rows.strong_count(),
        }
    }

    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Listing(rows), Self::Listing(other)) => Weak::ptr_eq(rows, other),
            (Self::Tree(rows), Self::Tree(other)) => Weak::ptr_eq(rows, other),
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum RowView<'a> {
    Listing(&'a [Entry]),
    Tree(&'a OrderedRows),
}

impl<'a> RowView<'a> {
    pub(super) fn len(self) -> usize {
        match self {
            Self::Listing(rows) => rows.len(),
            Self::Tree(rows) => rows.len(),
        }
    }

    pub(super) fn get(self, row: usize) -> Option<RowRef<'a>> {
        match self {
            Self::Listing(rows) => rows.get(row).map(RowRef::from),
            Self::Tree(rows) => rows.get(row),
        }
    }
}

#[cfg(all(test, windows))]
#[test]
fn packed_listing_preserves_names_paths_and_metadata() {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let parent = Path::new(r"C:\parent");
    let mut builder = ListingBuilder::new(parent);
    let file_metadata = EntryMetadata {
        size: Some(0),
        attributes: 0x20,
        ..EntryMetadata::default()
    };
    let cases: &[(EntryKind, &[u16])] = &[
        (EntryKind::File, &[b'a' as u16, b'.' as u16, b'b' as u16]),
        (EntryKind::File, &[0xd800]),
        (EntryKind::Directory, &[0x8cc7, 0x6599]),
    ];
    for (kind, name) in cases {
        builder
            .push(DirectoryRow {
                name: DirectoryName::Wide(name),
                kind: *kind,
                metadata: file_metadata.clone(),
                file_id: None,
            })
            .unwrap();
    }
    let reserved = builder.memory();
    let listing = builder.finish();
    assert!(listing.memory() <= reserved);
    assert_eq!(listing.len(), cases.len());
    assert!(listing.get(cases.len()).is_none());
    for (row, (kind, name)) in listing.iter().zip(cases) {
        let expected = parent.join(std::ffi::OsString::from_wide(name));
        assert!(row.name().encode_wide().eq(name.iter().copied()));
        assert_eq!(row.kind(), *kind);
        assert_eq!(row.metadata(), file_metadata);
        assert_eq!(row.path().as_ref(), expected);
        if *kind == EntryKind::Directory {
            assert_eq!(row.directory_path(), Some(expected.as_path()));
        } else {
            assert!(row.directory_path().is_none());
        }
    }
}

#[cfg(all(test, windows))]
#[test]
fn packed_listing_append_keeps_separate_names_and_directory_offsets() {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let parent = Path::new(r"C:\parent");
    let mut start = ListingBuilder::with_capacity(parent, 2);
    let mut next = ListingBuilder::with_capacity(parent, 2);
    for (page, name, directory) in [
        (&mut start, &[0xd800][..], OsStr::new("one")),
        (&mut next, &[0xdc00][..], OsStr::new("two")),
    ] {
        page.push(DirectoryRow {
            name: DirectoryName::Wide(name),
            kind: EntryKind::File,
            metadata: EntryMetadata::default(),
            file_id: None,
        })
        .unwrap();
        page.push(DirectoryRow {
            name: DirectoryName::Os(directory),
            kind: EntryKind::Directory,
            metadata: EntryMetadata::default(),
            file_id: None,
        })
        .unwrap();
    }
    assert!(
        start
            .append(ListingBuilder::new(Path::new(r"C:\other")))
            .is_none()
    );
    assert_eq!(start.len(), 2);
    start.append(next).unwrap();
    let merged = start.finish();
    for (index, code, directory) in [(0, 0xd800, "one"), (2, 0xdc00, "two")] {
        let file = merged.get(index).unwrap();
        assert!(file.name().encode_wide().eq([code]));
        assert_eq!(
            file.path().as_ref(),
            parent.join(std::ffi::OsString::from_wide(&[code]))
        );
        assert_eq!(
            merged.get(index + 1).unwrap().directory_path(),
            Some(parent.join(directory).as_path())
        );
    }
}

#[cfg(test)]
#[test]
fn packed_rows_preserve_optional_values_and_attributes() {
    use std::time::Duration;

    #[cfg(all(windows, target_pointer_width = "64"))]
    {
        assert_eq!(size_of::<PackedRow>(), 40);
        assert_eq!(size_of::<PackedDetails>(), 24);
    }
    let cases = [
        EntryMetadata::default(),
        EntryMetadata {
            created: Some(UNIX_EPOCH),
            modified: None,
            size: Some(0),
            attributes: crate::browser::REPARSE_POINT,
        },
        EntryMetadata {
            created: UNIX_EPOCH.checked_sub(Duration::from_secs(1)),
            modified: UNIX_EPOCH.checked_add(Duration::from_secs(1)),
            size: Some(u64::MAX),
            attributes: u32::MAX,
        },
    ];
    let root = Path::new("directory");
    let mut listing = ListingBuilder::new(root);
    for metadata in &cases {
        let mut page = ListingBuilder::with_capacity(root, 1);
        page.push(DirectoryRow {
            name: DirectoryName::Os(OsStr::new("file")),
            kind: EntryKind::File,
            metadata: metadata.clone(),
            file_id: None,
        })
        .unwrap();
        listing.append(page).unwrap();
    }
    let allocation = listing.memory();
    let listing = listing.finish();
    assert!(listing.memory() <= allocation);
    for (row, expected) in listing.iter().zip(cases) {
        assert_eq!(row.attributes(), expected.attributes);
        assert_eq!(row.metadata(), expected);
    }
}

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io,
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{
    Directories, DirectoryKey, DirectoryListing, DirectoryRanges, EntryKind, EntryMetadata,
    ListingBuilder, RowLocation, RowRef, ScanProgress, Snapshot, directory_range_memory,
    identity_memory, listing_memory, row_can_descend,
};
use crate::search::{
    disk_index, journal,
    local_directory::{DirectoryName, DirectoryRow},
    resident_watch,
    rows::directory_key_memory,
};

mod layout;
#[cfg(any(test, all(windows, feature = "search-perf")))]
pub(super) mod projection;
use layout::{LayoutBuilder, RecordOrder, Run, Runs};

const LEGACY_VERSION: u8 = 2;
const COMPACT_VERSION: u8 = 3;
const VERSION: u8 = 4;
const PAGE_ROWS: usize = 256;
const BUNDLE_BYTES: usize = 1024 * 1024;
const WIDE_STRING: u32 = 1 << 31;
const HAS_SIZE: u8 = 1 << 2;
const CREATED_SHIFT: u8 = 3;
const MODIFIED_SHIFT: u8 = 5;
const TIME_MASK: u8 = 0b11;
const RESERVED_FLAG: u8 = 1 << 7;

#[derive(Serialize, Deserialize)]
pub(super) struct Stamp {
    pub(super) watch: resident_watch::Checkpoint,
    pub(super) journal: Option<journal::Position>,
    version: u8,
    directories: usize,
    pub(super) rows: usize,
    memory: usize,
}

impl Stamp {
    pub(super) fn new(
        snapshot: &Snapshot,
        watch: resident_watch::Checkpoint,
        journal: Option<journal::Position>,
    ) -> Self {
        Self {
            watch,
            journal,
            version: VERSION,
            directories: snapshot.directories.len(),
            rows: snapshot.rows.len(),
            memory: snapshot.memory,
        }
    }

    pub(super) fn parse(raw: &[u8], limit: usize) -> Option<Self> {
        let stamp: Self = serde_json::from_slice(raw).ok()?;
        (matches!(stamp.version, LEGACY_VERSION | COMPACT_VERSION | VERSION)
            && stamp.memory <= limit
            && stamp.directories > 0)
            .then_some(stamp)
    }
}

pub(super) type Identities = HashMap<DirectoryKey, Arc<[u64]>>;

pub(super) struct FileIdentities {
    pub(super) files: Identities,
    pub(super) denied: HashMap<PathBuf, i32>,
}

pub(super) fn pages<'a>(
    root: &'a Path,
    dirs: &'a Directories,
    ids: &'a FileIdentities,
    ranges: &'a DirectoryRanges,
) -> impl Iterator<Item = Vec<u8>> + 'a {
    let mut records = records(root, dirs, ids, ranges).peekable();
    std::iter::from_fn(move || {
        records.peek()?;
        let mut bytes = Vec::with_capacity(BUNDLE_BYTES);
        while let Some(record) = records.peek() {
            if !bytes.is_empty() && bytes.len() + size_of::<u32>() + record.len() > BUNDLE_BYTES {
                break;
            }
            let record = records.next().expect("peeked a record");
            bytes.extend_from_slice(&(record.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&record);
        }
        Some(bytes)
    })
}

fn records<'a>(
    root: &'a Path,
    dirs: &'a Directories,
    ids: &'a FileIdentities,
    ranges: &'a DirectoryRanges,
) -> impl Iterator<Item = Vec<u8>> + 'a {
    let mut directories: Vec<_> = dirs
        .iter()
        .map(|(path, rows)| (ranges[path].start, path, rows))
        .collect();
    // A fresh checkpoint puts nearby DFS positions in nearby bundles.
    directories.sort_unstable_by_key(|&(start, _, _)| start);
    let entries = directories.into_iter().flat_map(move |(_, path, rows)| {
        let file_ids = &ids.files[path];
        let range = &ranges[path];
        let mut position = range.start;
        let path = path.strip_prefix(root).expect("checkpoint path in scope");
        let blocks = rows.len().div_ceil(PAGE_ROWS).max(1);
        (0..blocks).map(move |block| {
            let start = block * PAGE_ROWS;
            let end = (start + PAGE_ROWS).min(rows.len());
            let mut output = Vec::with_capacity((end - start) * 72 + 64);
            string(&mut output, path.as_os_str());
            output.extend_from_slice(&0_i32.to_le_bytes());
            output.extend_from_slice(&(start as u32).to_le_bytes());
            output.extend_from_slice(&((end - start) as u16).to_le_bytes());
            let page = || rows.iter().skip(start).take(end - start);
            for (row, id) in page().zip(&file_ids[start..end]) {
                output.extend_from_slice(&id.to_le_bytes());
                output.extend_from_slice(&row.attributes().to_le_bytes());
                let mut flags = match row.kind() {
                    EntryKind::Directory => 0,
                    EntryKind::File => 1,
                    EntryKind::Other => 2,
                };
                let flags_offset = output.len();
                output.push(0);
                let metadata = row.metadata();
                if let Some(size) = metadata.size {
                    flags |= HAS_SIZE;
                    output.extend_from_slice(&size.to_le_bytes());
                }
                flags |= time(&mut output, metadata.created) << CREATED_SHIFT;
                flags |= time(&mut output, metadata.modified) << MODIFIED_SHIFT;
                output[flags_offset] = flags;
                string(&mut output, row.name());
            }
            if start == 0 {
                write_range(&mut output, range);
            }
            write_runs(&mut output, page(), &mut position, ranges);
            if end == rows.len() {
                debug_assert_eq!(position, range.end);
            }
            output
        })
    });
    entries.chain(ids.denied.iter().map(move |(path, code)| {
        let mut output = Vec::new();
        let range = &ranges[path.as_path()];
        let path = path
            .strip_prefix(root)
            .expect("checkpoint frontier in scope");
        string(&mut output, path.as_os_str());
        output.extend_from_slice(&code.to_le_bytes());
        output.extend_from_slice(&0_u32.to_le_bytes());
        output.extend_from_slice(&0_u16.to_le_bytes());
        write_range(&mut output, range);
        output.extend_from_slice(&0_u16.to_le_bytes());
        output
    }))
}

fn write_range(output: &mut Vec<u8>, range: &Range<usize>) {
    output.extend_from_slice(&(range.start as u32).to_le_bytes());
    output.extend_from_slice(&(range.end as u32).to_le_bytes());
}

fn write_runs<'a>(
    output: &mut Vec<u8>,
    rows: impl Iterator<Item = RowRef<'a>>,
    position: &mut usize,
    ranges: &DirectoryRanges,
) {
    let run_count_offset = output.len();
    output.extend_from_slice(&0_u16.to_le_bytes());
    let mut run_count = 0_u16;
    let mut first = *position;
    let mut len = 0_u16;
    for row in rows {
        len += 1;
        *position += 1;
        if row_can_descend(row) {
            let children = &ranges[row.directory_path().expect("directory row path")];
            debug_assert_eq!(children.start, *position);
            if children.end != *position {
                output.extend_from_slice(&(first as u32).to_le_bytes());
                output.extend_from_slice(&len.to_le_bytes());
                run_count += 1;
                *position = children.end;
                first = *position;
                len = 0;
            }
        }
    }
    if len != 0 {
        output.extend_from_slice(&(first as u32).to_le_bytes());
        output.extend_from_slice(&len.to_le_bytes());
        run_count += 1;
    }
    output[run_count_offset..run_count_offset + size_of::<u16>()]
        .copy_from_slice(&run_count.to_le_bytes());
}

fn string(output: &mut Vec<u8>, value: &std::ffi::OsStr) {
    if let Some(text) = value.to_str() {
        output.extend_from_slice(&(text.len() as u32).to_le_bytes());
        output.extend_from_slice(text.as_bytes());
        return;
    }
    #[cfg(windows)]
    let units = {
        use std::os::windows::ffi::OsStrExt;
        value.encode_wide()
    };
    #[cfg(not(windows))]
    let units = value.to_str().unwrap_or_default().encode_utf16();
    output.extend_from_slice(&(WIDE_STRING | units.clone().count() as u32).to_le_bytes());
    for unit in units {
        output.extend_from_slice(&unit.to_le_bytes());
    }
}

fn time(output: &mut Vec<u8>, value: Option<SystemTime>) -> u8 {
    let Some(value) = value else {
        return 0;
    };
    let (duration, before_epoch) = match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration, false),
        Err(error) => (error.duration(), true),
    };
    if let Ok(nanos) = i64::try_from(duration.as_nanos()) {
        let nanos = if before_epoch { -nanos } else { nanos };
        output.extend_from_slice(&nanos.to_le_bytes());
        return 1;
    }
    output.extend_from_slice(&duration.as_secs().to_le_bytes());
    output.extend_from_slice(&duration.subsec_nanos().to_le_bytes());
    if before_epoch { 3 } else { 2 }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (value, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*value)
    }

    fn bytes(&mut self, length: usize) -> Option<&'a [u8]> {
        let (bytes, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(bytes)
    }

    fn string<const COMPACT: bool>(&mut self) -> Option<OsString> {
        self.name::<COMPACT, _>(|name| {
            Some(match name {
                DirectoryName::Os(name) => name.to_owned(),
                #[cfg(windows)]
                DirectoryName::Wide(units) => {
                    use std::os::windows::ffi::OsStringExt;
                    OsString::from_wide(units)
                }
            })
        })
    }

    fn name<const COMPACT: bool, T>(
        &mut self,
        consume: impl FnOnce(DirectoryName<'_>) -> Option<T>,
    ) -> Option<T> {
        let length = if COMPACT {
            let length = u32::from_le_bytes(self.take()?);
            if length & WIDE_STRING == 0 {
                let bytes = self.bytes(length as usize)?;
                if bytes.contains(&0) {
                    return None;
                }
                return consume(DirectoryName::Os(OsStr::new(
                    std::str::from_utf8(bytes).ok()?,
                )));
            }
            (length & !WIDE_STRING) as usize
        } else {
            usize::from(u16::from_le_bytes(self.take()?))
        };
        let bytes = self.bytes(length.checked_mul(2)?)?;
        let mut inline = [0_u16; 256];
        let mut long = Vec::new();
        let units = if length <= inline.len() {
            &mut inline[..length]
        } else {
            long.resize(length, 0);
            &mut long
        };
        for (unit, pair) in units.iter_mut().zip(bytes.chunks_exact(2)) {
            *unit = u16::from_le_bytes([pair[0], pair[1]]);
        }
        if units.contains(&0) {
            return None;
        }
        #[cfg(windows)]
        {
            consume(DirectoryName::Wide(units))
        }
        #[cfg(not(windows))]
        {
            consume(DirectoryName::Os(OsStr::new(
                &String::from_utf16(units).ok()?,
            )))
        }
    }

    fn legacy_time(&mut self) -> Option<Option<SystemTime>> {
        let [sign] = self.take()?;
        if sign == 0 {
            return Some(None);
        }
        match sign {
            1 => self.wide_time(false),
            2 => self.wide_time(true),
            _ => None,
        }
    }

    fn time(&mut self, code: u8) -> Option<Option<SystemTime>> {
        match code {
            0 => Some(None),
            1 => {
                let nanos = i64::from_le_bytes(self.take()?);
                let duration = Duration::from_nanos(nanos.unsigned_abs());
                from_epoch(duration, nanos.is_negative()).map(Some)
            }
            2 => self.wide_time(false),
            3 => self.wide_time(true),
            _ => None,
        }
    }

    fn wide_time(&mut self, before_epoch: bool) -> Option<Option<SystemTime>> {
        let seconds = u64::from_le_bytes(self.take()?);
        let nanos = u32::from_le_bytes(self.take()?);
        if nanos >= 1_000_000_000 {
            return None;
        }
        from_epoch(Duration::new(seconds, nanos), before_epoch).map(Some)
    }
}

fn from_epoch(duration: Duration, before_epoch: bool) -> Option<SystemTime> {
    if before_epoch {
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(duration)
    }
}

struct Page {
    path: DirectoryKey,
    start: usize,
    data: PageData,
    order: Option<RecordOrder>,
}

enum PageData {
    Complete {
        rows: Arc<DirectoryListing>,
        ids: Arc<[u64]>,
    },
    NeedsJoin {
        rows: Box<ListingBuilder>,
        ids: Vec<u64>,
    },
    Denied(i32),
}

impl Page {
    fn memory(&self) -> usize {
        match &self.data {
            PageData::Complete { rows, ids } => {
                restored_listing_memory(&self.path, rows, ids.len())
            }
            PageData::NeedsJoin { rows, ids } => {
                let path_bytes = if self.start == 0 {
                    directory_range_memory(&self.path) + identity_memory(0)
                } else {
                    directory_key_memory(&self.path)
                };
                path_bytes + retained_builder_memory(rows, ids.capacity())
            }
            PageData::Denied(_) => {
                directory_range_memory(&self.path)
                    + size_of::<(PathBuf, i32)>()
                    + self.path.as_os_str().len()
            }
        }
    }
}

fn retained_builder_memory(rows: &ListingBuilder, ids_capacity: usize) -> usize {
    rows.memory() + size_of::<RowLocation>() * rows.len() + size_of::<u64>() * ids_capacity
}

fn restored_listing_memory(path: &Path, rows: &DirectoryListing, ids: usize) -> usize {
    directory_range_memory(path) + identity_memory(ids) + listing_memory(rows)
}

fn valid_entry_name(name: &DirectoryName<'_>) -> bool {
    match name {
        DirectoryName::Os(name) => {
            let bytes = name.as_encoded_bytes();
            !matches!(bytes, b"" | b"." | b"..")
                && !bytes
                    .iter()
                    .any(|&byte| matches!(byte, b'/' | b':') || (cfg!(windows) && byte == b'\\'))
        }
        #[cfg(windows)]
        DirectoryName::Wide(units) => {
            !matches!(*units, [] | [46] | [46, 46])
                && !units.iter().any(|&unit| matches!(unit, 47 | 58 | 92))
        }
    }
}

fn parse_page<const COMPACT: bool, const LAYOUT: bool>(
    root: &Path,
    bytes: &[u8],
    total_rows: usize,
    progress: &ScanProgress<'_>,
) -> Option<Page> {
    let mut reader = Reader(bytes);
    let relative = PathBuf::from(reader.string::<COMPACT>()?);
    if !relative.components().all(
        |part| matches!(part, Component::Normal(name) if !name.as_encoded_bytes().contains(&b':')),
    ) {
        return None;
    }
    let path = if relative.as_os_str().is_empty() {
        DirectoryKey::from(root)
    } else {
        DirectoryKey::from(root.join(relative))
    };
    let code = i32::from_le_bytes(reader.take()?);
    let start = u32::from_le_bytes(reader.take()?) as usize;
    let count = usize::from(u16::from_le_bytes(reader.take()?));
    if count > PAGE_ROWS
        || (code != 0
            && (count != 0
                || start != 0
                || io::Error::from_raw_os_error(code).kind() != io::ErrorKind::PermissionDenied))
    {
        return None;
    }
    let mut rows = (code == 0).then(|| ListingBuilder::with_capacity(&path, count));
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        let id = u64::from_le_bytes(reader.take()?);
        if id == 0 {
            return None;
        }
        let attributes = u32::from_le_bytes(reader.take()?);
        let [flags] = reader.take()?;
        if COMPACT && flags & RESERVED_FLAG != 0 {
            return None;
        }
        let kind = match if COMPACT { flags & 0b11 } else { flags } {
            0 => EntryKind::Directory,
            1 => EntryKind::File,
            2 => EntryKind::Other,
            _ => return None,
        };
        let size = if COMPACT {
            if flags & HAS_SIZE != 0 {
                Some(u64::from_le_bytes(reader.take()?))
            } else {
                None
            }
        } else {
            match reader.take()? {
                [0] => None,
                [1] => Some(u64::from_le_bytes(reader.take()?)),
                _ => return None,
            }
        };
        let (created, modified) = if COMPACT {
            (
                reader.time((flags >> CREATED_SHIFT) & TIME_MASK)?,
                reader.time((flags >> MODIFIED_SHIFT) & TIME_MASK)?,
            )
        } else {
            (reader.legacy_time()?, reader.legacy_time()?)
        };
        let rows = rows.as_mut()?;
        reader.name::<COMPACT, _>(|name| {
            if !valid_entry_name(&name) {
                return None;
            }
            rows.push(DirectoryRow {
                name,
                kind,
                metadata: EntryMetadata {
                    attributes,
                    size,
                    created,
                    modified,
                },
                file_id: Some(id),
            })
        })?;
        ids.push(id);
    }
    let order = if LAYOUT {
        Some(parse_order(&mut reader, start, count, total_rows)?)
    } else {
        None
    };
    if !reader.0.is_empty() {
        return None;
    }
    // Continuations always start on a full page boundary. Short ordinary
    // records already hold the complete listing and can leave the decoder shared.
    let data = match rows {
        None => PageData::Denied(code),
        Some(rows) if start == 0 && count < PAGE_ROWS => PageData::Complete {
            rows: rows.finish(),
            ids: ids.into(),
        },
        Some(rows) => PageData::NeedsJoin {
            rows: Box::new(rows),
            ids,
        },
    };
    let page = Page {
        path,
        start,
        data,
        order,
    };
    progress.record(page.memory(), count).ok()?;
    Some(page)
}

fn parse_order(
    reader: &mut Reader<'_>,
    start: usize,
    count: usize,
    total_rows: usize,
) -> Option<RecordOrder> {
    let range = if start == 0 {
        let first = u32::from_le_bytes(reader.take()?) as usize;
        let end = u32::from_le_bytes(reader.take()?) as usize;
        if first > end || end > total_rows {
            return None;
        }
        Some(first..end)
    } else {
        if !start.is_multiple_of(PAGE_ROWS) || count == 0 {
            return None;
        }
        None
    };
    let run_count = usize::from(u16::from_le_bytes(reader.take()?));
    if run_count > count {
        return None;
    }
    let mut runs = Runs::with_capacity(run_count);
    let mut previous_end = None;
    let mut row_count = 0;
    for _ in 0..run_count {
        let first = u32::from_le_bytes(reader.take()?);
        let len = u16::from_le_bytes(reader.take()?);
        let end = first.checked_add(u32::from(len))?;
        if len == 0
            || end as usize > total_rows
            || previous_end.is_some_and(|previous| previous >= first)
            || range
                .as_ref()
                .is_some_and(|range| (first as usize) < range.start || end as usize > range.end)
        {
            return None;
        }
        row_count += usize::from(len);
        if row_count > count {
            return None;
        }
        previous_end = Some(end);
        runs.push(Run { first, len });
    }
    (row_count == count).then_some(RecordOrder { range, runs })
}

fn parse_bundle<const COMPACT: bool, const LAYOUT: bool>(
    root: &Path,
    bytes: &[u8],
    total_rows: usize,
    progress: &ScanProgress<'_>,
) -> Option<Vec<Page>> {
    let mut reader = Reader(bytes);
    let mut pages = Vec::new();
    while !reader.0.is_empty() {
        let size = u32::from_le_bytes(reader.take()?) as usize;
        let (record, remaining) = reader.0.split_at_checked(size)?;
        reader.0 = remaining;
        pages.push(parse_page::<COMPACT, LAYOUT>(
            root, record, total_rows, progress,
        )?);
    }
    (!pages.is_empty()).then_some(pages)
}

pub(super) fn restore(
    root: &Path,
    stamp: &Stamp,
    pages: disk_index::CataloguePages<'_>,
    should_stop: &(dyn Fn() -> bool + Sync),
    limit: &(dyn Fn() -> usize + Sync),
) -> Result<Option<Snapshot>, String> {
    let processed = AtomicUsize::new(0);
    let progress = ScanProgress {
        memory: AtomicUsize::new(0),
        processed: &processed,
        should_stop,
        limit,
    };
    let pool = super::directory_pool();
    let decoding = super::catalogue_timing();
    let pages = match stamp.version {
        VERSION => pages.decode(
            |bytes| parse_bundle::<true, true>(root, bytes, stamp.rows, &progress),
            pool,
        )?,
        COMPACT_VERSION => pages.decode(
            |bytes| parse_bundle::<true, false>(root, bytes, stamp.rows, &progress),
            pool,
        )?,
        LEGACY_VERSION => pages.decode(
            |bytes| parse_bundle::<false, false>(root, bytes, stamp.rows, &progress),
            pool,
        )?,
        _ => return Ok(None),
    };
    let Some(pages) = pages else {
        return Ok(None);
    };
    if let Some(started) = decoding {
        eprintln!(
            "altove_perf search_checkpoint_pages {:.3} {}",
            super::elapsed_ms(started),
            pages.len(),
        );
    }
    let assembly = super::catalogue_timing();
    let snapshot = assemble(root, stamp, pages, progress);
    if let Some(started) = assembly.filter(|_| snapshot.is_some()) {
        eprintln!(
            "altove_perf search_checkpoint_assemble {:.3} {}",
            super::elapsed_ms(started),
            stamp.directories,
        );
    }
    Ok(snapshot)
}

fn assemble(
    root: &Path,
    stamp: &Stamp,
    pages: Vec<Vec<Page>>,
    progress: ScanProgress<'_>,
) -> Option<Snapshot> {
    if progress.processed.load(Ordering::Relaxed) != stamp.rows {
        return None;
    }
    let count = pages.iter().map(Vec::len).sum();
    let capacity = stamp.directories.min(count);
    let pool = (capacity >= crate::search::PARALLEL_THRESHOLD)
        .then(super::directory_pool)
        .flatten()
        .filter(|_| {
            // The staging vector shares the path allocations already counted
            // when the pages were decoded.
            let staging = count.saturating_mul(size_of::<RestoredFolder>());
            let memory = progress
                .memory
                .load(Ordering::Relaxed)
                .saturating_add(staging);
            progress.check_memory(memory).is_ok()
        });
    let mut pages = pages.into_iter().flatten().peekable();
    let folders = std::iter::from_fn(|| {
        let page = pages.next()?;
        Some(
            progress
                .check()
                .ok()
                .and_then(|()| read_folder(page, &mut pages, &progress)),
        )
    });
    let mut layout = if stamp.version == VERSION {
        Some(LayoutBuilder::new(stamp.rows, capacity)?)
    } else {
        None
    };
    let (directories, files, denied) = if let Some(pool) = pool {
        let mut staged = Vec::new();
        staged.try_reserve_exact(count).ok()?;
        for folder in folders {
            staged.push(folder?);
        }
        let folders = staged;
        let (entries, (files, loaded_order)) = pool.install(|| {
            rayon::join(
                || {
                    timed_assembly("listings", || {
                        let mut directories = HashMap::with_capacity(capacity);
                        let mut denied = HashMap::new();
                        for (index, folder) in folders.iter().enumerate() {
                            if index.is_multiple_of(1_024) {
                                progress.check().ok()?;
                            }
                            match &folder.data {
                                FolderData::Listed { rows, .. } => {
                                    directories.insert(folder.path.clone(), rows.clone());
                                }
                                FolderData::Denied(error) => {
                                    denied.insert(folder.path.to_path_buf(), *error);
                                }
                            }
                        }
                        Some((directories, denied))
                    })
                },
                || {
                    rayon::join(
                        || {
                            timed_assembly("identities", || {
                                let mut files = HashMap::with_capacity(capacity);
                                for (index, folder) in folders.iter().enumerate() {
                                    if index.is_multiple_of(1_024) {
                                        progress.check().ok()?;
                                    }
                                    if let FolderData::Listed { ids, .. } = &folder.data {
                                        files.insert(folder.path.clone(), ids.clone());
                                    }
                                }
                                Some(files)
                            })
                        },
                        || {
                            timed_assembly("order", || {
                                let mut layout = layout.take();
                                if let Some(builder) = &mut layout {
                                    for (index, folder) in folders.iter().enumerate() {
                                        if index.is_multiple_of(1_024) {
                                            progress.check().ok()?;
                                        }
                                        folder.add_order(builder)?;
                                    }
                                }
                                Some(layout)
                            })
                        },
                    )
                },
            )
        });
        let (directories, denied) = entries?;
        layout = loaded_order?;
        if directories.len().checked_add(denied.len())? != folders.len()
            || denied
                .keys()
                .any(|path| directories.contains_key(path.as_path()))
        {
            return None;
        }
        (directories, files?, denied)
    } else {
        let mut directories = HashMap::with_capacity(capacity);
        let mut files = HashMap::with_capacity(capacity);
        let mut denied = HashMap::new();
        for folder in folders {
            let folder = folder?;
            if let Some(layout) = &mut layout {
                folder.add_order(layout)?;
            }
            match folder.data {
                FolderData::Listed { rows, ids } => {
                    if denied.contains_key(folder.path.as_ref())
                        || files.insert(folder.path.clone(), ids).is_some()
                    {
                        return None;
                    }
                    directories.insert(folder.path, rows);
                }
                FolderData::Denied(error) => {
                    if directories.contains_key(&folder.path)
                        || denied.insert(folder.path.to_path_buf(), error).is_some()
                    {
                        return None;
                    }
                }
            }
        }
        (directories, files, denied)
    };
    progress.check().ok()?;
    if directories.len() != stamp.directories || !directories.contains_key(root) {
        return None;
    }
    let (ranges, rows, coverage) = if let Some(layout) = layout {
        let layout = layout.finish(root, denied.len())?;
        (layout.ranges, layout.rows, layout.coverage)
    } else {
        (Arc::default(), Arc::default(), Default::default())
    };
    Some(Snapshot {
        directories: Arc::new(directories),
        ranges,
        rows,
        metadata: Arc::default(),
        metadata_memory: 0,
        folder_deltas: Arc::default(),
        branch_deltas: Arc::default(),
        delta: Arc::default(),
        delta_memory: 0,
        coverage,
        memory: progress.memory.into_inner(),
        file_identities: Some(Arc::new(FileIdentities { files, denied })),
        restored: true,
    })
}

fn timed_assembly<T>(part: &str, assemble: impl FnOnce() -> T) -> T {
    let started = super::catalogue_timing();
    let value = assemble();
    if let Some(started) = started {
        eprintln!(
            "altove_perf search_checkpoint_assembly_part {part} {:.3}",
            super::elapsed_ms(started),
        );
    }
    value
}

struct RestoredFolder {
    path: DirectoryKey,
    data: FolderData,
    order: Option<RecordOrder>,
}

enum FolderData {
    Listed {
        rows: Arc<DirectoryListing>,
        ids: Arc<[u64]>,
    },
    Denied(i32),
}

impl RestoredFolder {
    fn add_order(&self, layout: &mut LayoutBuilder) -> Option<()> {
        let order = self.order.as_ref()?;
        match &self.data {
            FolderData::Listed { rows, .. } => layout.add_directory(&self.path, rows, order),
            FolderData::Denied(_) => layout.add_denied(&self.path, order),
        }
    }
}

fn read_folder(
    page: Page,
    pages: &mut std::iter::Peekable<impl Iterator<Item = Page>>,
    progress: &ScanProgress<'_>,
) -> Option<RestoredFolder> {
    if page.start != 0 {
        return None;
    }
    let Page {
        path,
        data,
        mut order,
        ..
    } = page;
    let data = match data {
        PageData::Denied(error) => FolderData::Denied(error),
        PageData::Complete { rows, ids } => FolderData::Listed { rows, ids },
        PageData::NeedsJoin { mut rows, mut ids } => {
            let path_bytes = directory_range_memory(&path) + identity_memory(0);
            let mut charged = path_bytes + retained_builder_memory(&rows, ids.capacity());
            while let Some(next) = pages.next_if(|page| page.start != 0) {
                if next.path != path
                    || !next.start.is_multiple_of(PAGE_ROWS)
                    || rows.len() != next.start
                {
                    return None;
                }
                let PageData::NeedsJoin {
                    rows: next_rows,
                    ids: next_ids,
                } = next.data
                else {
                    return None;
                };
                if next_rows.len() == 0 {
                    return None;
                }
                let incoming = directory_key_memory(&next.path)
                    + retained_builder_memory(&next_rows, next_ids.capacity());
                match (&mut order, next.order) {
                    (Some(order), Some(RecordOrder { range: None, runs })) => {
                        append_runs(&mut order.runs, runs)?;
                    }
                    (None, None) => {}
                    _ => return None,
                }
                rows.append(*next_rows)?;
                ids.extend(next_ids);
                let joined = path_bytes + retained_builder_memory(&rows, ids.capacity());
                reconcile_page_memory(progress, charged.checked_add(incoming)?, joined)?;
                charged = joined;
            }
            let rows = (*rows).finish();
            let ids: Arc<[u64]> = ids.into();
            reconcile_page_memory(
                progress,
                charged,
                restored_listing_memory(&path, &rows, ids.len()),
            )?;
            FolderData::Listed { rows, ids }
        }
    };
    Some(RestoredFolder { path, data, order })
}

fn reconcile_page_memory(progress: &ScanProgress<'_>, before: usize, after: usize) -> Option<()> {
    if before > after {
        progress.memory.fetch_sub(before - after, Ordering::Relaxed);
    }
    progress.record(after.saturating_sub(before), 0).ok()
}

fn append_runs(base: &mut Runs, next: Runs) -> Option<()> {
    for run in next {
        if let Some(last) = base.last_mut() {
            let end = last.first.checked_add(u32::from(last.len))?;
            if end > run.first {
                return None;
            }
            if end == run.first
                && let Some(len) = last.len.checked_add(run.len)
            {
                last.len = len;
                continue;
            }
        }
        base.push(run);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::Entry;

    #[test]
    fn parallel_checkpoint_maps_preserve_rows_and_reject_duplicate_directories() {
        let root = Path::new("root");
        let root_key = DirectoryKey::from(root);
        let count = crate::search::PARALLEL_THRESHOLD;
        let mut directories = HashMap::new();
        let mut files = HashMap::new();
        let mut ranges = HashMap::new();
        let mut entries = Vec::with_capacity(count);
        for row in 0..count {
            let name = format!("child-{row:04}");
            let path = root.join(&name);
            let key = DirectoryKey::from(path.as_path());
            entries.push(Entry::new(path, name.into(), EntryKind::Directory));
            directories.insert(key.clone(), DirectoryListing::dense(Arc::from([])));
            files.insert(key.clone(), Arc::from([]));
            ranges.insert(key, row + 1..row + 1);
        }
        let entries: Arc<[Entry]> = entries.into();
        directories.insert(root_key.clone(), DirectoryListing::dense(entries.clone()));
        files.insert(
            root_key.clone(),
            (1..=count as u64).collect::<Vec<_>>().into(),
        );
        ranges.insert(root_key, 0..count);
        let ids = FileIdentities {
            files,
            denied: HashMap::new(),
        };
        let stamp = Stamp {
            watch: serde_json::from_value(serde_json::json!({"watch": vec![0; 16], "sequence": 0}))
                .unwrap(),
            journal: None,
            version: VERSION,
            directories: count + 1,
            rows: count,
            memory: usize::MAX,
        };

        let restore = |duplicate| {
            let processed = AtomicUsize::new(0);
            let progress = ScanProgress {
                memory: AtomicUsize::new(0),
                processed: &processed,
                should_stop: &|| false,
                limit: &|| usize::MAX,
            };
            let mut decoded = pages(root, &directories, &ids, &ranges)
                .map(|bytes| parse_bundle::<true, true>(root, &bytes, count, &progress).unwrap())
                .collect::<Vec<_>>();
            if duplicate {
                let mut records = decoded.iter_mut().flatten().rev();
                let last = records.next().unwrap();
                last.path = DirectoryKey::from(records.next().unwrap().path.as_ref());
            }
            assemble(root, &stamp, decoded, progress)
        };

        let snapshot = restore(false).unwrap();
        assert_eq!(snapshot.directories.len(), directories.len());
        assert_eq!(snapshot.ranges.as_ref(), &ranges);
        let directory_key = snapshot.directories.get_key_value(root).unwrap().0;
        let range_key = snapshot.ranges.get_key_value(root).unwrap().0;
        let identities = snapshot.file_identities.unwrap();
        let id_key = identities.files.get_key_value(root).unwrap().0;
        assert!(Arc::ptr_eq(directory_key, range_key));
        assert!(Arc::ptr_eq(directory_key, id_key));
        assert_eq!(identities.files, ids.files);
        assert!(snapshot.rows.iter().eq(entries.iter()));
        assert!(restore(true).is_none());
    }

    #[test]
    fn checkpoint_keeps_same_file_id_under_distinct_names_in_native_order() {
        let root = Path::new("root");
        let root_key = DirectoryKey::from(root);
        let names = ["日本語.txt", "File.txt"];
        let rows: Arc<[Entry]> = names
            .into_iter()
            .map(|name| Entry {
                path: root.join(name),
                name: name.into(),
                kind: EntryKind::File,
                metadata: EntryMetadata {
                    attributes: 0,
                    size: Some(0),
                    created: UNIX_EPOCH.checked_sub(Duration::new(1, 2)),
                    modified: Some(UNIX_EPOCH),
                },
            })
            .collect();
        let listing = HashMap::from([(root_key.clone(), DirectoryListing::dense(rows.clone()))]);
        let file_identities = FileIdentities {
            files: HashMap::from([(root_key.clone(), Arc::from([42, 42]))]),
            denied: HashMap::new(),
        };
        let ranges = HashMap::from([(root_key, 0..2)]);
        let bytes = records(root, &listing, &file_identities, &ranges)
            .next()
            .unwrap();
        let processed = AtomicUsize::new(0);
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &processed,
            should_stop: &|| false,
            limit: &|| usize::MAX,
        };
        let restored = parse_page::<true, true>(root, &bytes, 2, &progress).unwrap();
        let PageData::Complete { rows: packed, ids } = restored.data else {
            panic!("short page must contain a complete packed listing");
        };
        assert!(packed.iter().eq(rows.iter()));
        assert!(packed.get(0).unwrap().as_entry().is_none());
        assert_eq!(&*ids, &[42, 42]);
        let order = restored.order.unwrap();
        assert_eq!(order.range, Some(0..2));
        assert_eq!(order.runs.len(), 1);
        assert_eq!((order.runs[0].first, order.runs[0].len), (0, 2));
        assert!(parse_page::<true, true>(root, &bytes[..bytes.len() - 1], 2, &progress).is_none());
        assert!(parse_page::<true, true>(root, &bytes, 1, &progress).is_none());

        // The v3 record is exactly the compact row payload without its DFS suffix.
        let layout_bytes =
            2 * size_of::<u32>() + size_of::<u16>() + size_of::<u32>() + size_of::<u16>();
        let v3 = &bytes[..bytes.len() - layout_bytes];
        let legacy = parse_page::<true, false>(root, v3, 2, &progress).unwrap();
        let PageData::Complete { rows: packed, ids } = legacy.data else {
            panic!("short legacy page must contain a complete packed listing");
        };
        assert!(packed.iter().eq(rows.iter()));
        assert_eq!(&*ids, &[42, 42]);
        assert!(legacy.order.is_none());
        let mut unexpected = bytes;
        unexpected.push(0);
        assert!(parse_page::<true, true>(root, &unexpected, 2, &progress).is_none());
    }

    #[test]
    fn legacy_checkpoint_keeps_rows_readable_after_the_format_change() {
        let root = Path::new("root");
        let name = "旧版.bin";
        let mut bytes = vec![0; 10]; // Empty path, no error and first row.
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&42_u64.to_le_bytes());
        bytes.extend_from_slice(&32_u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 1]); // File with a size.
        bytes.extend_from_slice(&123_u64.to_le_bytes());
        bytes.extend_from_slice(&[0, 2]); // No creation time, modified before epoch.
        bytes.extend_from_slice(&1_u64.to_le_bytes());
        bytes.extend_from_slice(&100_u32.to_le_bytes());
        bytes.extend_from_slice(&(name.encode_utf16().count() as u16).to_le_bytes());
        bytes.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        let processed = AtomicUsize::new(0);
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &processed,
            should_stop: &|| false,
            limit: &|| usize::MAX,
        };
        let restored = parse_page::<false, false>(root, &bytes, 1, &progress).unwrap();
        let PageData::Complete { rows, ids } = restored.data else {
            panic!("short legacy page must contain a complete packed listing");
        };
        assert_eq!(&*ids, &[42]);
        let row = rows.get(0).unwrap();
        assert_eq!(row.path(), root.join(name));
        assert_eq!(row.metadata().size, Some(123));
        assert_eq!(row.metadata().created, None);
        assert_eq!(
            row.metadata().modified,
            UNIX_EPOCH.checked_sub(Duration::new(1, 100))
        );
    }

    #[test]
    fn compact_fields_preserve_unicode_and_wide_timestamps() {
        use std::ffi::OsStr;

        for name in ["", "Report.json", "資料-📁"] {
            let mut bytes = Vec::new();
            string(&mut bytes, OsStr::new(name));
            assert_eq!(bytes.len(), 4 + name.len());
            assert_eq!(
                Reader(&bytes).string::<true>().as_deref(),
                Some(OsStr::new(name))
            );
        }
        assert!(Reader(&[1, 0, 0, 0, 0xff]).string::<true>().is_none());
        assert!(Reader(&[1, 0, 0, 0, 0]).string::<true>().is_none());

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let name = OsString::from_wide(&[0xd800, b'.' as u16]);
            let mut bytes = Vec::new();
            string(&mut bytes, &name);
            assert_eq!(bytes.len(), 8);
            assert_eq!(Reader(&bytes).string::<true>(), Some(name));
        }

        let near = Duration::new(1, 100);
        let far = Duration::new(10_000_000_000, 100);
        for (value, expected, byte_count) in [
            (None, 0, 0),
            (Some(UNIX_EPOCH), 1, 8),
            (Some(UNIX_EPOCH.checked_sub(near).unwrap()), 1, 8),
            (Some(UNIX_EPOCH.checked_add(far).unwrap()), 2, 12),
            (Some(UNIX_EPOCH.checked_sub(far).unwrap()), 3, 12),
        ] {
            let mut bytes = Vec::new();
            assert_eq!(time(&mut bytes, value), expected);
            assert_eq!(bytes.len(), byte_count);
            assert_eq!(Reader(&bytes).time(expected), Some(value));
        }
        assert!(Reader(&[0; 7]).time(1).is_none());
    }

    #[test]
    fn checkpoint_assembles_directory_continuation_across_bundles() {
        let root = Path::new("root");
        let root_key = DirectoryKey::from(root);
        let total = PAGE_ROWS + 1;
        let first_dir = root.join("first");
        let last_dir = root.join("最後");
        let first_key = DirectoryKey::from(first_dir.as_path());
        let last_key = DirectoryKey::from(last_dir.as_path());
        let listing: Arc<[Entry]> = (0..total)
            .map(|number| {
                if number == 0 {
                    return Entry::new(first_dir.clone(), "first".into(), EntryKind::Directory);
                }
                if number == PAGE_ROWS {
                    return Entry::new(last_dir.clone(), "最後".into(), EntryKind::Directory);
                }
                let name = format!("{number}.txt");
                Entry::new(root.join(&name), name.into(), EntryKind::File)
            })
            .collect();
        let directories = HashMap::from([
            (root_key.clone(), DirectoryListing::dense(listing.clone())),
            (first_key.clone(), DirectoryListing::dense(Arc::from([]))),
            (last_key.clone(), DirectoryListing::dense(Arc::from([]))),
        ]);
        let ids: Arc<[u64]> = (1..=total as u64).collect();
        let file_identities = FileIdentities {
            files: HashMap::from([
                (root_key.clone(), ids.clone()),
                (first_key.clone(), Arc::from([])),
                (last_key.clone(), Arc::from([])),
            ]),
            denied: HashMap::new(),
        };
        let ranges = HashMap::from([
            (root_key, 0..total),
            (first_key, 1..1),
            (last_key, total..total),
        ]);
        let stamp = Stamp {
            watch: serde_json::from_value(serde_json::json!({"watch": vec![0; 16], "sequence": 0}))
                .unwrap(),
            journal: None,
            version: VERSION,
            directories: directories.len(),
            rows: total,
            memory: usize::MAX,
        };
        let processed = AtomicUsize::new(0);
        let progress = || ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &processed,
            should_stop: &|| false,
            limit: &|| usize::MAX,
        };
        let decoding = progress();
        let pages = records(root, &directories, &file_identities, &ranges)
            .map(|record| {
                let page = parse_page::<true, true>(root, &record, total, &decoding).unwrap();
                if page.path.as_ref() == root {
                    assert!(matches!(&page.data, PageData::NeedsJoin { .. }));
                }
                vec![page]
            })
            .collect();
        let restored = assemble(root, &stamp, pages, decoding).unwrap();
        assert!(!restored.can_save_listings());
        assert!(restored.directories[root].iter().eq(listing.iter()));
        assert_eq!(*restored.ranges, ranges);
        assert!(restored.rows.iter().eq(listing.iter()));
        let continued = restored.rows.get(PAGE_ROWS).unwrap();
        assert_eq!(continued.directory_path(), Some(last_dir.as_path()));
        assert!(continued.as_entry().is_none());
        let saved = restored.directories[root].get(PAGE_ROWS).unwrap();
        assert!(std::ptr::eq(continued.name(), saved.name()));
        assert_eq!(continued.metadata(), saved.metadata());
        assert_eq!(
            restored.memory,
            restored
                .directories
                .iter()
                .map(|(path, rows)| {
                    restored_listing_memory(path, rows, file_identities.files[path].len())
                })
                .sum::<usize>()
        );
        assert_eq!(restored.file_identities.unwrap().files[root], ids);
    }

    #[test]
    fn checkpoint_runs_skip_nested_rows_and_keep_denied_range_empty() {
        let root = Path::new("root");
        let root_key = DirectoryKey::from(root);
        let child = root.join("child");
        let denied = root.join("denied");
        let child_key = DirectoryKey::from(child.as_path());
        let directories = HashMap::from([
            (
                root_key.clone(),
                DirectoryListing::dense(Arc::from([
                    Entry::new(child.clone(), "child".into(), EntryKind::Directory),
                    Entry::new(denied.clone(), "denied".into(), EntryKind::Directory),
                    Entry::new(root.join("last"), "last".into(), EntryKind::File),
                ])),
            ),
            (
                child_key.clone(),
                DirectoryListing::dense(Arc::from([Entry::new(
                    child.join("nested"),
                    "nested".into(),
                    EntryKind::File,
                )])),
            ),
        ]);
        #[cfg(windows)]
        let denied_code = 5;
        #[cfg(not(windows))]
        let denied_code = 13;
        let file_identities = FileIdentities {
            files: HashMap::from([
                (root_key.clone(), Arc::<[u64]>::from([1, 2, 3])),
                (child_key.clone(), Arc::from([4])),
            ]),
            denied: HashMap::from([(denied.clone(), denied_code)]),
        };
        let ranges = HashMap::from([
            (root_key, 0..4),
            (child_key, 1..2),
            (DirectoryKey::from(denied), 3..3),
        ]);
        let stamp = Stamp {
            watch: serde_json::from_value(serde_json::json!({"watch": vec![0; 16], "sequence": 0}))
                .unwrap(),
            journal: None,
            version: VERSION,
            directories: 2,
            rows: 4,
            memory: usize::MAX,
        };
        let processed = AtomicUsize::new(0);
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &processed,
            should_stop: &|| false,
            limit: &|| usize::MAX,
        };
        let pages = records(root, &directories, &file_identities, &ranges)
            .map(|record| vec![parse_page::<true, true>(root, &record, 4, &progress).unwrap()])
            .collect();
        let restored = assemble(root, &stamp, pages, progress).unwrap();
        assert_eq!(*restored.ranges, ranges);
        assert_eq!(restored.coverage.denied, 1);
        assert!(
            restored
                .rows
                .iter()
                .map(|row| row.name().to_str().unwrap())
                .eq(["child", "nested", "denied", "last"])
        );
    }
}

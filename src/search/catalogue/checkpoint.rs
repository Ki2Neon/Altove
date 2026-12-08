use std::{
    collections::HashMap,
    ffi::OsString,
    io,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{Directories, Entry, EntryKind, EntryMetadata, ScanProgress, Snapshot, entry_memory};
use crate::search::{disk_index, journal, resident_watch};

const VERSION: u8 = 2;
const PAGE_ROWS: usize = 256;
const BUNDLE_BYTES: usize = 1024 * 1024;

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
        (stamp.version == VERSION && stamp.memory <= limit && stamp.directories > 0)
            .then_some(stamp)
    }
}

pub(super) type Identities = HashMap<PathBuf, Arc<[u64]>>;

pub(super) struct FileIdentities {
    pub(super) files: Identities,
    pub(super) denied: HashMap<PathBuf, i32>,
}

pub(super) fn pages<'a>(
    root: &'a Path,
    dirs: &'a Directories,
    ids: &'a FileIdentities,
) -> impl Iterator<Item = Vec<u8>> + 'a {
    let mut records = records(root, dirs, ids).peekable();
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
) -> impl Iterator<Item = Vec<u8>> + 'a {
    let entries = dirs.iter().flat_map(move |(path, rows)| {
        let file_ids = &ids.files[path];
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
            for (row, id) in rows[start..end].iter().zip(&file_ids[start..end]) {
                output.extend_from_slice(&id.to_le_bytes());
                output.extend_from_slice(&row.metadata.attributes.to_le_bytes());
                output.push(match row.kind {
                    EntryKind::Directory => 0,
                    EntryKind::File => 1,
                    EntryKind::Other => 2,
                });
                output.push(u8::from(row.metadata.size.is_some()));
                if let Some(size) = row.metadata.size {
                    output.extend_from_slice(&size.to_le_bytes());
                }
                time(&mut output, row.metadata.created);
                time(&mut output, row.metadata.modified);
                string(&mut output, &row.name);
            }
            output
        })
    });
    entries.chain(ids.denied.iter().map(move |(path, code)| {
        let mut output = Vec::new();
        let path = path
            .strip_prefix(root)
            .expect("checkpoint frontier in scope");
        string(&mut output, path.as_os_str());
        output.extend_from_slice(&code.to_le_bytes());
        output.extend_from_slice(&0_u32.to_le_bytes());
        output.extend_from_slice(&0_u16.to_le_bytes());
        output
    }))
}

fn string(output: &mut Vec<u8>, value: &std::ffi::OsStr) {
    #[cfg(windows)]
    let units = {
        use std::os::windows::ffi::OsStrExt;
        value.encode_wide()
    };
    #[cfg(not(windows))]
    let units = value.to_str().unwrap_or_default().encode_utf16();
    output.extend_from_slice(&(units.clone().count() as u16).to_le_bytes());
    for unit in units {
        output.extend_from_slice(&unit.to_le_bytes());
    }
}

fn time(output: &mut Vec<u8>, value: Option<SystemTime>) {
    let Some(value) = value else {
        output.push(0);
        return;
    };
    let duration = match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => {
            output.push(1);
            duration
        }
        Err(error) => {
            output.push(2);
            error.duration()
        }
    };
    output.extend_from_slice(&duration.as_secs().to_le_bytes());
    output.extend_from_slice(&duration.subsec_nanos().to_le_bytes());
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (value, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*value)
    }

    fn string(&mut self) -> Option<OsString> {
        let length = usize::from(u16::from_le_bytes(self.take()?));
        let (bytes, rest) = self.0.split_at_checked(length * 2)?;
        self.0 = rest;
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
            use std::os::windows::ffi::OsStringExt;
            Some(OsString::from_wide(units))
        }
        #[cfg(not(windows))]
        Some(String::from_utf16(units).ok()?.into())
    }

    fn time(&mut self) -> Option<Option<SystemTime>> {
        let [sign] = self.take()?;
        if sign == 0 {
            return Some(None);
        }
        let seconds = u64::from_le_bytes(self.take()?);
        let nanos = u32::from_le_bytes(self.take()?);
        if nanos >= 1_000_000_000 {
            return None;
        }
        let duration = Duration::new(seconds, nanos);
        match sign {
            1 => UNIX_EPOCH.checked_add(duration).map(Some),
            2 => UNIX_EPOCH.checked_sub(duration).map(Some),
            _ => None,
        }
    }
}

struct Page {
    path: PathBuf,
    start: usize,
    rows: Vec<Entry>,
    ids: Vec<u64>,
    denied: Option<i32>,
}

fn parse_page(root: &Path, bytes: &[u8], progress: &ScanProgress<'_>) -> Option<Page> {
    let mut reader = Reader(bytes);
    let relative = PathBuf::from(reader.string()?);
    if !relative.components().all(
        |part| matches!(part, Component::Normal(name) if !name.as_encoded_bytes().contains(&b':')),
    ) {
        return None;
    }
    let path = if relative.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(relative)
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
    let mut rows = Vec::with_capacity(count);
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        let id = u64::from_le_bytes(reader.take()?);
        if id == 0 {
            return None;
        }
        let attributes = u32::from_le_bytes(reader.take()?);
        let kind = match reader.take()? {
            [0] => EntryKind::Directory,
            [1] => EntryKind::File,
            [2] => EntryKind::Other,
            _ => return None,
        };
        let size = match reader.take()? {
            [0] => None,
            [1] => Some(u64::from_le_bytes(reader.take()?)),
            _ => return None,
        };
        let created = reader.time()?;
        let modified = reader.time()?;
        let name = reader.string()?;
        if name.as_encoded_bytes().contains(&b':') {
            return None;
        }
        let mut components = Path::new(&name).components();
        if !matches!(components.next(), Some(Component::Normal(part)) if part == name)
            || components.next().is_some()
        {
            return None;
        }
        let mut child = PathBuf::with_capacity(path.as_os_str().len() + 1 + name.len());
        child.as_mut_os_string().push(path.as_os_str());
        child.push(&name);
        rows.push(Entry {
            path: child,
            name,
            kind,
            metadata: EntryMetadata {
                attributes,
                size,
                created,
                modified,
            },
        });
        ids.push(id);
    }
    if !reader.0.is_empty() {
        return None;
    }
    let path_memory = if start == 0 {
        super::directory_range_memory(&path) + path.as_os_str().len()
    } else {
        0
    };
    let memory =
        rows.iter().map(entry_memory).sum::<usize>() + path_memory + count * size_of::<u64>();
    progress.record(memory, count).ok()?;
    Some(Page {
        path,
        start,
        rows,
        ids,
        denied: (code != 0).then_some(code),
    })
}

fn parse_bundle(root: &Path, bytes: &[u8], progress: &ScanProgress<'_>) -> Option<Vec<Page>> {
    let mut reader = Reader(bytes);
    let mut pages = Vec::new();
    while !reader.0.is_empty() {
        let size = u32::from_le_bytes(reader.take()?) as usize;
        let (record, remaining) = reader.0.split_at_checked(size)?;
        reader.0 = remaining;
        pages.push(parse_page(root, record, progress)?);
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
    let pages = pages.decode(
        |bytes| parse_bundle(root, bytes, &progress),
        super::directory_pool(),
    )?;
    Ok(pages.and_then(|pages| assemble(root, stamp, pages, progress)))
}

fn assemble(
    root: &Path,
    stamp: &Stamp,
    pages: Vec<Vec<Page>>,
    progress: ScanProgress<'_>,
) -> Option<Snapshot> {
    let count = pages.iter().map(Vec::len).sum();
    let capacity = stamp.directories.min(count);
    let mut directories = HashMap::with_capacity(capacity);
    let mut files = HashMap::with_capacity(capacity);
    let mut denied = HashMap::new();
    let mut pages = pages.into_iter().flatten().peekable();
    while let Some(Page {
        path,
        start,
        mut rows,
        mut ids,
        denied: error,
    }) = pages.next()
    {
        progress.check().ok()?;
        if start != 0 || directories.contains_key(&path) || denied.contains_key(&path) {
            return None;
        }
        if let Some(error) = error {
            denied.insert(path, error);
            continue;
        }
        // The writer emits all continuation pages of a directory consecutively.
        while let Some(page) = pages.next_if(|page| page.start != 0) {
            if page.path != path
                || page.rows.is_empty()
                || !page.start.is_multiple_of(PAGE_ROWS)
                || rows.len() != page.start
            {
                return None;
            }
            rows.extend(page.rows);
            ids.extend(page.ids);
        }
        files.insert(path.clone(), ids.into());
        directories.insert(path, rows.into());
    }
    if directories.len() != stamp.directories
        || !directories.contains_key(root)
        || progress.processed.load(Ordering::Relaxed) != stamp.rows
    {
        return None;
    }
    Some(Snapshot {
        directories: Arc::new(directories),
        ranges: Arc::default(),
        rows: Arc::default(),
        metadata: Arc::default(),
        metadata_memory: 0,
        folder_deltas: Arc::default(),
        delta: Arc::default(),
        delta_memory: 0,
        coverage: Default::default(),
        memory: progress.memory.into_inner(),
        file_identities: Some(Arc::new(FileIdentities { files, denied })),
        restored: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_keeps_same_file_id_under_distinct_names_in_native_order() {
        let root = Path::new("root");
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
        let listing = HashMap::from([(root.to_owned(), rows.clone())]);
        let file_identities = FileIdentities {
            files: HashMap::from([(root.to_owned(), Arc::from([42, 42]))]),
            denied: HashMap::new(),
        };
        let bytes = records(root, &listing, &file_identities).next().unwrap();
        let processed = AtomicUsize::new(0);
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &processed,
            should_stop: &|| false,
            limit: &|| usize::MAX,
        };
        let restored = parse_page(root, &bytes, &progress).unwrap();
        assert_eq!(restored.rows, rows.as_ref());
        assert_eq!(restored.ids, [42, 42]);
        assert!(parse_page(root, &bytes[..bytes.len() - 1], &progress).is_none());
        let mut unexpected = bytes;
        unexpected.push(0);
        assert!(parse_page(root, &unexpected, &progress).is_none());
    }

    #[test]
    fn checkpoint_assembles_directory_continuation_across_bundles() {
        let root = Path::new("root");
        let total = PAGE_ROWS + 1;
        let listing: Arc<[Entry]> = (0..total)
            .map(|number| {
                let name = format!("{number}.txt");
                Entry::new(root.join(&name), name.into(), EntryKind::File)
            })
            .collect();
        let directories = HashMap::from([(root.to_owned(), listing.clone())]);
        let ids: Arc<[u64]> = (1..=total as u64).collect();
        let file_identities = FileIdentities {
            files: HashMap::from([(root.to_owned(), ids.clone())]),
            denied: HashMap::new(),
        };
        let stamp = Stamp {
            watch: serde_json::from_value(serde_json::json!({"watch": vec![0; 16], "sequence": 0}))
                .unwrap(),
            journal: None,
            version: VERSION,
            directories: 1,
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
        let pages = records(root, &directories, &file_identities)
            .map(|record| vec![parse_page(root, &record, &decoding).unwrap()])
            .collect();
        let restored = assemble(root, &stamp, pages, decoding).unwrap();
        assert_eq!(restored.directories[root], listing);
        let layout = super::super::directory_layout(
            root,
            &restored.directories,
            &HashMap::new(),
            &progress(),
        )
        .unwrap();
        assert!(layout.rows.iter().eq(listing.iter()));
        assert!(std::ptr::eq(
            &layout.rows[PAGE_ROWS],
            &restored.directories[root][PAGE_ROWS]
        ));
        assert_eq!(restored.file_identities.unwrap().files[root], ids);
    }
}

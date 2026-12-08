use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use redb::{Database, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition};
use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, Hir, HirKind};
use roaring::RoaringBitmap;

use super::Format;

const RECORDS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("records");
const POSTINGS: TableDefinition<u32, &[u8]> = TableDefinition::new("postings");
const IDS: TableDefinition<(), u32> = TableDefinition::new("next-id");
const BUDGET: u64 = 1792 * 1024 * 1024;
const DATABASE_CACHE: usize = 16 * 1024 * 1024;
const WRITE_QUEUE: usize = 12;
const WRITE_BATCH: usize = 8;
const GRAMS_PER_FILE: u64 = 65_536;
const KEY_SIZE: usize = 26;
const STAMP_SIZE: usize = 32;
const RECORD_PREFIX: usize = 4 + STAMP_SIZE;

static DATABASE: Mutex<Option<Arc<Database>>> = Mutex::new(None);
static EPOCH: AtomicU64 = AtomicU64::new(1);
static WRITER: OnceLock<Option<flume::Sender<Update>>> = OnceLock::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct FileVersion {
    key: [u8; KEY_SIZE],
    stamp: [u8; STAMP_SIZE],
}

impl FileVersion {
    #[cfg(windows)]
    pub(super) fn from_file(file: &File, format: Format, cp932: bool) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo,
                GetFileInformationByHandleEx,
            },
        };

        let handle = HANDLE(file.as_raw_handle());
        let mut id = FILE_ID_INFO::default();
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: each output buffer matches the requested Windows information class.
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
            .ok()?;
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut basic).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
            .ok()?;
        }
        if id.FileId.Identifier == [0; 16] || basic.ChangeTime == 0 {
            return None;
        }
        let mut key = [0; KEY_SIZE];
        key[..8].copy_from_slice(&id.VolumeSerialNumber.to_le_bytes());
        key[8..24].copy_from_slice(&id.FileId.Identifier);
        key[24] = format as u8;
        key[25] = u8::from(cp932 && format == Format::Text);
        let mut stamp = [0; STAMP_SIZE];
        stamp[..8].copy_from_slice(&basic.CreationTime.to_le_bytes());
        stamp[8..16].copy_from_slice(&basic.LastWriteTime.to_le_bytes());
        stamp[16..24].copy_from_slice(&basic.ChangeTime.to_le_bytes());
        stamp[24..].copy_from_slice(&file.metadata().ok()?.len().to_le_bytes());
        Some(Self { key, stamp })
    }

    #[cfg(not(windows))]
    pub(super) fn from_file(_: &File, _: Format, _: bool) -> Option<Self> {
        None
    }
}

#[cfg(windows)]
pub(super) fn matches_open_path(file: &File, path: &Path) -> bool {
    use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_NAME_NORMALIZED, GETFINALPATHNAMEBYHANDLE_FLAGS, GetFinalPathNameByHandleW,
            VOLUME_NAME_DOS,
        },
    };

    let is_unc =
        |units: &[u16]| units.starts_with(&[92, 92]) && !units.starts_with(&[92, 92, 63, 92]);
    let expected: Vec<u16> = path.as_os_str().encode_wide().collect();
    let mut path_buffer = vec![0; expected.len().max(256) + 8];
    let get = |buffer: &mut [u16]| {
        // SAFETY: the Rust file owns the handle and buffer is writable during the call.
        unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(file.as_raw_handle()),
                buffer,
                GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0),
            ) as usize
        }
    };
    let mut len = get(&mut path_buffer);
    if len >= path_buffer.len() && len < 32_768 {
        path_buffer.resize(len + 1, 0);
        len = get(&mut path_buffer);
    }
    if len == 0 || len >= path_buffer.len() {
        return false;
    }
    let normalize = |units: &mut Vec<u16>| {
        if units.starts_with(&[92, 92, 63, 92, 85, 78, 67, 92]) {
            units.drain(2..8);
        } else if units.starts_with(&[92, 92, 63, 92]) {
            units.drain(..4);
        }
        for unit in units {
            if *unit == b'/' as u16 {
                *unit = b'\\' as u16;
            }
        }
    };
    path_buffer.truncate(len);
    let mut expected = expected;
    normalize(&mut path_buffer);
    normalize(&mut expected);
    if is_unc(&expected) != is_unc(&path_buffer) {
        return false;
    }
    let lower_ascii =
        |unit: u16| u8::try_from(unit).map_or(unit, |byte| u16::from(byte.to_ascii_lowercase()));
    expected.len() == path_buffer.len()
        && expected
            .iter()
            .zip(path_buffer)
            .all(|(&left, right)| lower_ascii(left) == lower_ascii(right))
}

pub(super) struct Query {
    database: Arc<Database>,
    reader: Option<ReadTransaction>,
    candidates: Option<RoaringBitmap>,
    epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Coverage {
    Unconfirmed,
    Candidate,
    Excluded,
}

impl Query {
    pub(super) fn new(pattern: &str, insensitive: bool) -> Option<Self> {
        let (database, epoch) = open()?;
        let reader = database.begin_read().ok();
        let candidates = reader
            .as_ref()
            .and_then(|reader| candidates(reader, pattern, insensitive));
        Some(Self {
            database,
            reader,
            candidates,
            epoch,
        })
    }

    pub(super) fn classify(&self, version: &FileVersion) -> Coverage {
        let Some(reader) = &self.reader else {
            return Coverage::Unconfirmed;
        };
        if self.epoch != EPOCH.load(Ordering::Acquire) {
            return Coverage::Unconfirmed;
        }
        let Some(record) = reader.open_table(RECORDS).ok().and_then(|table| {
            table
                .get(version.key.as_slice())
                .ok()
                .flatten()
                .and_then(|value| {
                    let (id, stamp, _) = unpack(value.value())?;
                    Some((id, stamp))
                })
        }) else {
            return Coverage::Unconfirmed;
        };
        if record.1 != version.stamp {
            Coverage::Unconfirmed
        } else if self
            .candidates
            .as_ref()
            .is_some_and(|ids| !ids.contains(record.0))
        {
            Coverage::Excluded
        } else {
            Coverage::Candidate
        }
    }

    pub(super) fn record(&self, version: FileVersion, grams: Grams) {
        if !grams.complete || self.epoch != EPOCH.load(Ordering::Acquire) {
            return;
        }
        let Some(sender) = WRITER.get_or_init(start_writer) else {
            return;
        };
        // Posting writes are best effort and must not stall a foreground query.
        let _ = sender.try_send(Update {
            database: Arc::clone(&self.database),
            epoch: self.epoch,
            version,
            grams: grams.bitmap,
        });
    }
}

fn candidates(reader: &ReadTransaction, pattern: &str, insensitive: bool) -> Option<RoaringBitmap> {
    let guards = required_grams(pattern, insensitive);
    if guards.is_empty() {
        return None;
    }
    let table = reader.open_table(POSTINGS).ok()?;
    let mut candidates: Option<RoaringBitmap> = None;
    let mut guards: Vec<_> = guards.into_iter().collect();
    guards.sort_unstable();
    for gram in guards.into_iter().take(64) {
        let Some(value) = table.get(gram).ok()? else {
            return Some(RoaringBitmap::new());
        };
        let ids = RoaringBitmap::deserialize_from(value.value()).ok()?;
        if let Some(candidates) = &mut candidates {
            *candidates &= ids;
            if candidates.is_empty() {
                break;
            }
        } else {
            candidates = Some(ids);
        }
    }
    candidates
}

fn database_path() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("Altove")
            .join("search-cache")
            .join("content-v1.redb"),
    )
}

fn open() -> Option<(Arc<Database>, u64)> {
    let mut current = DATABASE.lock().ok()?;
    if let Some(database) = &*current {
        return Some((Arc::clone(database), EPOCH.load(Ordering::Acquire)));
    }
    let path = database_path()?;
    fs::create_dir_all(path.parent()?).ok()?;
    let database = Arc::new(
        Database::builder()
            .set_cache_size(DATABASE_CACHE)
            .create(path)
            .ok()?,
    );
    *current = Some(Arc::clone(&database));
    Some((database, EPOCH.load(Ordering::Acquire)))
}

pub(super) fn clear() -> Result<(), String> {
    let Some(path) = database_path() else {
        return Ok(());
    };
    let mut current = DATABASE.lock().map_err(|error| error.to_string())?;
    EPOCH.fetch_add(1, Ordering::AcqRel);
    if let Some(database) = current.take() {
        // Active readers retain only their old transaction lease. The epoch
        // invalidates every queued or in-flight write from it.
        let writer = database.begin_write().map_err(|error| error.to_string())?;
        writer
            .delete_table(RECORDS)
            .map_err(|error| error.to_string())?;
        writer
            .delete_table(POSTINGS)
            .map_err(|error| error.to_string())?;
        writer
            .delete_table(IDS)
            .map_err(|error| error.to_string())?;
        writer.commit().map_err(|error| error.to_string())?;
        drop(database);
    }
    fs::remove_file(path)
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(error)
            }
        })
        .map_err(|error| error.to_string())
}

struct Update {
    database: Arc<Database>,
    epoch: u64,
    version: FileVersion,
    grams: RoaringBitmap,
}

fn start_writer() -> Option<flume::Sender<Update>> {
    let (sender, receiver) = flume::bounded::<Update>(WRITE_QUEUE);
    std::thread::Builder::new()
        .name("altove-content-index".into())
        .spawn(move || {
            while let Ok(update) = receiver.recv() {
                let mut batch = vec![update];
                batch.extend(receiver.try_iter().take(WRITE_BATCH - 1));
                let epoch = EPOCH.load(Ordering::Acquire);
                batch.retain(|update| update.epoch == epoch);
                if !batch.is_empty() {
                    let _ = write_batch(&batch);
                }
            }
        })
        .ok()?;
    Some(sender)
}

fn write_batch(batch: &[Update]) -> Result<(), ContentIndexError> {
    if database_path()
        .and_then(|path| fs::metadata(path).ok())
        .is_none_or(|metadata| metadata.len() >= BUDGET.saturating_sub(32 * 1024 * 1024))
    {
        return Ok(());
    }
    commit_batch(batch)
}

fn commit_batch(batch: &[Update]) -> Result<(), ContentIndexError> {
    let first = &batch[0];
    if EPOCH.load(Ordering::Acquire) != first.epoch {
        return Ok(());
    }
    let tx = first
        .database
        .begin_write()
        .map_err(|_| ContentIndexError)?;
    if EPOCH.load(Ordering::Acquire) != first.epoch {
        return Ok(());
    }
    {
        let mut ids = tx.open_table(IDS).map_err(|_| ContentIndexError)?;
        let mut records = tx.open_table(RECORDS).map_err(|_| ContentIndexError)?;
        let mut postings = tx.open_table(POSTINGS).map_err(|_| ContentIndexError)?;
        let mut next = ids
            .get(())
            .map_err(|_| ContentIndexError)?
            .map_or(0, |value| value.value());
        let mut changes: HashMap<u32, (Vec<u32>, Vec<u32>)> = HashMap::new();
        for update in batch {
            let previous = records
                .get(update.version.key.as_slice())
                .map_err(|_| ContentIndexError)?
                .map(|value| {
                    let (id, stamp, data) = unpack(value.value()).ok_or(ContentIndexError)?;
                    let grams =
                        RoaringBitmap::deserialize_from(data).map_err(|_| ContentIndexError)?;
                    Ok((id, stamp, grams))
                })
                .transpose()?;
            if previous
                .as_ref()
                .is_some_and(|(_, stamp, _)| stamp == &update.version.stamp)
            {
                continue;
            }
            let id = if let Some((id, _, old)) = previous {
                for gram in old.iter().filter(|&gram| !update.grams.contains(gram)) {
                    changes.entry(gram).or_default().1.push(id);
                }
                for gram in update.grams.iter().filter(|&gram| !old.contains(gram)) {
                    changes.entry(gram).or_default().0.push(id);
                }
                id
            } else {
                let id = next;
                next = next.checked_add(1).ok_or(ContentIndexError)?;
                for gram in update.grams.iter() {
                    changes.entry(gram).or_default().0.push(id);
                }
                id
            };
            let mut data = Vec::with_capacity(RECORD_PREFIX + update.grams.serialized_size());
            data.extend_from_slice(&id.to_le_bytes());
            data.extend_from_slice(&update.version.stamp);
            update
                .grams
                .serialize_into(&mut data)
                .map_err(|_| ContentIndexError)?;
            records
                .insert(update.version.key.as_slice(), data.as_slice())
                .map_err(|_| ContentIndexError)?;
        }
        for (gram, (add, remove)) in changes {
            let mut value = postings
                .get(gram)
                .map_err(|_| ContentIndexError)?
                .map(|bitmap| {
                    RoaringBitmap::deserialize_from(bitmap.value()).map_err(|_| ContentIndexError)
                })
                .transpose()?
                .unwrap_or_default();
            for id in remove {
                value.remove(id);
            }
            value.extend(add);
            if value.is_empty() {
                postings.remove(gram).map_err(|_| ContentIndexError)?;
            } else {
                let mut data = Vec::with_capacity(value.serialized_size());
                value
                    .serialize_into(&mut data)
                    .map_err(|_| ContentIndexError)?;
                postings
                    .insert(gram, data.as_slice())
                    .map_err(|_| ContentIndexError)?;
            }
        }
        ids.insert((), next).map_err(|_| ContentIndexError)?;
    }
    if EPOCH.load(Ordering::Acquire) == first.epoch {
        tx.commit().map_err(|_| ContentIndexError)?;
    }
    Ok(())
}

#[derive(Debug)]
struct ContentIndexError;

fn unpack(data: &[u8]) -> Option<(u32, [u8; STAMP_SIZE], &[u8])> {
    let (header, grams) = data.split_at_checked(RECORD_PREFIX)?;
    let id = u32::from_le_bytes(header[..4].try_into().ok()?);
    let stamp = header[4..].try_into().ok()?;
    Some((id, stamp, grams))
}

pub(super) struct Grams {
    bitmap: RoaringBitmap,
    complete: bool,
}

impl Grams {
    pub(super) fn new() -> Self {
        Self {
            bitmap: RoaringBitmap::new(),
            complete: true,
        }
    }

    pub(super) fn add(&mut self, value: &str, cancelled: &AtomicBool) {
        if !self.complete {
            return;
        }
        let mut code = 0;
        let mut bytes_seen = 0;
        for (index, ch) in value.chars().enumerate() {
            if index % 1024 == 0 && cancelled.load(Ordering::Relaxed) {
                self.complete = false;
                break;
            }
            for byte in fold(ch).encode_utf8(&mut [0; 4]).bytes() {
                code = ((code << 8) | u32::from(byte)) & 0xff_ffff;
                if bytes_seen >= 2 && self.bitmap.insert(code) && self.bitmap.len() > GRAMS_PER_FILE
                {
                    self.complete = false;
                    return;
                }
                bytes_seen += 1;
            }
        }
    }
}

fn fold(ch: char) -> char {
    if ch.is_ascii() {
        return ch.to_ascii_lowercase();
    }
    thread_local! {
        static CASE: RefCell<HashMap<char, char>> = RefCell::new(HashMap::new());
    }
    CASE.with_borrow_mut(|cache| {
        if let Some(&value) = cache.get(&ch) {
            return value;
        }
        let mut class = ClassUnicode::new([ClassUnicodeRange::new(ch, ch)]);
        class.case_fold_simple();
        let value = class
            .iter()
            .next()
            .map_or(ch, |range| range.start())
            .to_ascii_lowercase();
        if cache.len() < 4096 {
            cache.insert(ch, value);
        }
        value
    })
}

fn required_grams(pattern: &str, insensitive: bool) -> HashSet<u32> {
    let Ok(hir) = regex_syntax::ParserBuilder::new()
        .case_insensitive(insensitive)
        .build()
        .parse(pattern)
    else {
        return HashSet::new();
    };
    obligatory(&hir)
}

fn obligatory(hir: &Hir) -> HashSet<u32> {
    let collect = |text: &str| pack(text.as_bytes().windows(3));
    if let Some(literal) = folded_literal(hir) {
        return collect(&literal);
    }
    match hir.kind() {
        HirKind::Concat(children) => {
            let mut grams = HashSet::new();
            let mut current = String::new();
            for child in children {
                if let Some(literal) = folded_literal(child) {
                    current.push_str(&literal);
                } else {
                    grams.extend(collect(&current));
                    current.clear();
                    grams.extend(obligatory(child));
                }
            }
            grams.extend(collect(&current));
            grams
        }
        HirKind::Alternation(children) => {
            let mut children = children.iter();
            let mut common = children.next().map(obligatory).unwrap_or_default();
            for child in children {
                let grams = obligatory(child);
                common.retain(|gram| grams.contains(gram));
            }
            common
        }
        HirKind::Repetition(repetition) if repetition.min > 0 => obligatory(&repetition.sub),
        HirKind::Capture(capture) => obligatory(&capture.sub),
        _ => HashSet::new(),
    }
}

fn folded_literal(hir: &Hir) -> Option<String> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Some(String::new()),
        HirKind::Literal(literal) => Some(
            std::str::from_utf8(&literal.0)
                .ok()?
                .chars()
                .map(fold)
                .collect(),
        ),
        HirKind::Class(Class::Unicode(class)) => {
            let ranges = class.ranges();
            if ranges.len() > 8 || ranges.iter().any(|range| range.start() != range.end()) {
                return None;
            }
            let value = fold(ranges.first()?.start());
            ranges
                .iter()
                .all(|range| fold(range.start()) == value)
                .then(|| value.to_string())
        }
        HirKind::Class(Class::Bytes(class)) => {
            let ranges = class.ranges();
            if ranges.len() > 8
                || ranges
                    .iter()
                    .any(|range| range.start() != range.end() || !range.start().is_ascii())
            {
                return None;
            }
            let value = fold(char::from(ranges.first()?.start()));
            ranges
                .iter()
                .all(|range| fold(char::from(range.start())) == value)
                .then(|| value.to_string())
        }
        HirKind::Capture(capture) => folded_literal(&capture.sub),
        HirKind::Concat(children) => {
            let mut result = String::new();
            for child in children {
                result.push_str(&folded_literal(child)?);
            }
            Some(result)
        }
        _ => None,
    }
}

fn pack<'a>(triples: impl IntoIterator<Item = &'a [u8]>) -> HashSet<u32> {
    triples
        .into_iter()
        .map(|bytes| u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_trigrams_never_exclude_folded_matches_or_optional_branches() {
        for (expression, text) in [
            ("kilo", "abc Kilo xyz"),
            ("straße", "STRAẞE"),
            ("(?i:src/)(?:read|write)", "SrC/WRITE"),
            ("foo|foobarbaz", "foo"),
            ("foo(bar)?", "foo"),
            ("日本", "日本語"),
        ] {
            let required = required_grams(expression, true);
            assert!(!required.is_empty(), "{expression}");
            let mut grams = Grams::new();
            grams.add(text, &AtomicBool::new(false));
            assert!(
                required.iter().all(|&code| grams.bitmap.contains(code)),
                "{expression}"
            );
        }
        assert!(required_grams("ab", false).is_empty());
        assert!(required_grams("foo|bar", false).is_empty());
        assert!(required_grams("[a-z]*", false).is_empty());
    }

    #[test]
    fn content_postings_and_file_versions_publish_together() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "altove-content-{stamp}-{}.redb",
            std::process::id()
        ));
        let database = Arc::new(Database::create(&path).unwrap());
        let epoch = EPOCH.load(Ordering::Acquire);
        let initial = FileVersion {
            key: [1; KEY_SIZE],
            stamp: [2; STAMP_SIZE],
        };
        let changed = FileVersion {
            key: initial.key,
            stamp: [3; STAMP_SIZE],
        };
        let append = |version: &FileVersion, text: &str| {
            let mut grams = Grams::new();
            grams.add(text, &AtomicBool::new(false));
            commit_batch(&[Update {
                database: Arc::clone(&database),
                epoch,
                version: version.clone(),
                grams: grams.bitmap,
            }])
            .unwrap();
        };
        let snapshot = |needle| {
            let read = database.begin_read().unwrap();
            let matches = candidates(&read, needle, true);
            Query {
                database: Arc::clone(&database),
                reader: Some(read),
                candidates: matches,
                epoch,
            }
        };
        append(&initial, "Only the original notice.");
        let older = snapshot("newest");
        assert_eq!(older.classify(&initial), Coverage::Excluded);
        assert_eq!(older.classify(&changed), Coverage::Unconfirmed);

        append(&changed, "The newest notice.");
        assert_eq!(older.classify(&changed), Coverage::Unconfirmed);
        assert_eq!(snapshot("newest").classify(&changed), Coverage::Candidate);
        assert_eq!(snapshot("original").classify(&changed), Coverage::Excluded);
        assert_eq!(
            snapshot("original").classify(&initial),
            Coverage::Unconfirmed
        );
        drop(older);
        drop(database);
        fs::remove_file(path).unwrap();
    }
}

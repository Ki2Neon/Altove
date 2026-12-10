//! Persistent, untrusted name and relative path candidates.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    io::Cursor,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rayon::prelude::*;
use redb::{
    CompactionMode, Database, DatabaseError, ReadOnlyTable, ReadableDatabase, ReadableTable,
    StorageError, TableDefinition, TableError, WriteTransaction,
};
use roaring::RoaringBitmap;

use super::{Target, catalogue, name_index, rows::RowRef};
#[cfg(test)]
use crate::browser::Entry;
use crate::browser::ListingOptions;

const DEFAULT_MIB: u32 = 4_096;
const CACHE_MIB: usize = 32;
const MAX_SCOPES: usize = 8;
const BLOCK_ROWS: usize = 128;
const BLOCK_BYTES: usize = 256 * 1024;
const MAX_PATH_UNITS: usize = 32_767;
const FILTER_BYTES: usize = 1_024;
const FILTER_LANES: usize = 2 * FILTER_BYTES * 8;
const VECTOR_BLOCKS: usize = 4_096;
const VECTOR_WORDS: usize = VECTOR_BLOCKS / u64::BITS as usize;
const MIN_VECTOR_BLOCKS: u64 = 256;
const VECTOR_PREFETCH_BLOCKS: usize = 8;
const VECTOR_PREFETCH_TASKS: usize = 4;
const CHECKPOINT_LIMIT: usize = 256 * 1_024;
const CATALOGUE_PAGE_LIMIT: usize = 4 * 1_024 * 1_024;
const MFT_HINT_BYTES: usize = 128 * 1_024;
const MIB: u64 = 1_024 * 1_024;
const REFRESH_SECONDS: u64 = 12 * 60 * 60;

// Last use, logical bytes, rows, blocks, flags, written at. Old writers only
// emit 0 or 1, so their replacement manifests invalidate both auxiliary tables.
type Manifest = (u64, u64, u64, u64, u8, u64);
const FILTER_VECTORS_VALID: u8 = 1 << 1;
const CATALOGUE_VALID: u8 = 1 << 2;
const UPDATED_FORMAT: u8 = 1 << 3;
const SCOPES: TableDefinition<&[u8], Manifest> = TableDefinition::new("scopes_v2");
const ROWS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("rows_v2");
const FILTERS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("filters_v2");
const FILTER_VECTORS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("filter_vectors_v1");
const CATALOGUE_PAGES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("catalogue_pages_v2");
const AUXILIARY_SCOPES: TableDefinition<&[u8], u8> = TableDefinition::new("auxiliary_scopes_v1");
const MFT_HINTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("mft_hints_v1");

static DATABASE: Mutex<Option<Arc<Database>>> = Mutex::new(None);
static POLICY: Mutex<()> = Mutex::new(());
static BUDGET_MIB: AtomicU32 = AtomicU32::new(DEFAULT_MIB);
static EPOCH: AtomicU64 = AtomicU64::new(1);
static CLEARING: AtomicBool = AtomicBool::new(false);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static RECENT: LazyLock<Mutex<HashMap<Vec<u8>, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

type Result<T> = std::result::Result<T, String>;

pub(super) fn enabled() -> bool {
    BUDGET_MIB.load(Ordering::Acquire) != 0 && !CLEARING.load(Ordering::Acquire)
}

pub(super) fn revision() -> u64 {
    EPOCH.load(Ordering::Acquire)
}

pub(super) fn budget() -> u64 {
    u64::from(BUDGET_MIB.load(Ordering::Acquire)) * MIB
}

pub(super) fn set_budget_mib(mib: u32) {
    let previous = {
        let _policy = POLICY.lock().unwrap();
        let previous = BUDGET_MIB.swap(mib, Ordering::AcqRel);
        if previous != mib {
            EPOCH.fetch_add(1, Ordering::AcqRel);
        }
        previous
    };
    if mib > 0 && mib < previous {
        static EVICTOR: OnceLock<Option<flume::Sender<()>>> = OnceLock::new();
        let sender = EVICTOR.get_or_init(|| {
            let (sender, receiver) = flume::bounded(1);
            thread::Builder::new()
                .name("altove-disk-index-lru".into())
                .spawn(move || {
                    super::lower_index_priority();
                    while receiver.recv().is_ok() {
                        let _ = prune();
                    }
                })
                .ok()?;
            Some(sender)
        });
        if let Some(sender) = sender {
            let _ = sender.try_send(());
        }
    }
}

fn prune() -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let Some(db) = database(false).map_err(message)? else {
        return Ok(());
    };
    let transaction = db.begin_write().map_err(message)?;
    let limit = budget();
    if limit == 0 || !enabled() {
        return Ok(());
    }
    trim(&transaction, &[], limit)?;
    commit(transaction)?;
    drop(db);
    compact_if_idle();
    Ok(())
}

fn database_path() -> Option<PathBuf> {
    Some(catalogue::cache_dir()?.join("names-v2.redb"))
}

pub(super) fn close() {
    SHUTTING_DOWN.store(true, Ordering::Release);
    // Statics have no destructor. Drop the application's idle database on
    // normal exit so redb can close it without requiring recovery next time.
    let idle = DATABASE.try_lock().ok().and_then(|mut db| db.take());
    drop(idle);
}

fn database(create: bool) -> std::result::Result<Option<Arc<Database>>, DatabaseError> {
    let Some(path) = database_path() else {
        return Ok(None);
    };
    let mut stored = DATABASE.lock().unwrap();
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return Ok(None);
    }
    if let Some(db) = stored.as_ref() {
        return Ok(Some(db.clone()));
    }

    let started = Instant::now();
    let mut builder = Database::builder();
    builder.set_cache_size(CACHE_MIB * MIB as usize);
    let db = if create {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        builder.create(&path)
    } else {
        if !path.try_exists()? {
            return Ok(None);
        }
        builder.open(&path)
    }?;
    if std::env::var_os("ALTOVE_PERF").is_some() {
        eprintln!(
            "altove_perf search_disk_open {:.3}",
            started.elapsed().as_secs_f64() * 1_000.0
        );
    }
    let db = Arc::new(db);
    *stored = Some(db.clone());
    Ok(Some(db))
}

fn commit(mut transaction: WriteTransaction) -> Result<()> {
    // If an active worker outlives the UI or the process is killed, persist
    // redb's allocator with the commit to avoid a full scan to reopen it.
    transaction.set_quick_repair(true);
    transaction.commit().map_err(message)
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn invalid() -> String {
    "永続検索索引のレコードが無効です".into()
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn touch(key: &[u8]) {
    let mut recent = RECENT.lock().unwrap();
    if recent.len() >= MAX_SCOPES * 2
        && !recent.contains_key(key)
        && let Some(old) = recent
            .iter()
            .min_by_key(|(_, age)| **age)
            .map(|(key, _)| key.clone())
    {
        recent.remove(&old);
    }
    recent.insert(key.to_vec(), unix_time());
}

fn key(root: &Path, options: ListingOptions) -> Result<Vec<u8>> {
    let units = path_units(root);
    if units.is_empty() || units.len() > MAX_PATH_UNITS || units.contains(&0) {
        return Err(invalid());
    }
    let mut key = Vec::with_capacity(31 + units.len() * 2);
    key.extend([u8::from(options.show_hidden), u8::from(options.show_system)]);
    if let Some((volume, id)) = identity(root) {
        key.push(1);
        key.extend(volume.to_le_bytes());
        key.extend(id);
    } else {
        key.push(0);
    }
    key.extend((units.len() as u16).to_le_bytes());
    key.extend(units.into_iter().flat_map(u16::to_le_bytes));
    key.push(0);
    Ok(key)
}

#[cfg(windows)]
fn identity(root: &Path) -> Option<(u64, [u8; 16])> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
            GetFileInformationByHandleEx,
        },
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(root)
        .ok()?;
    let mut identity = FILE_ID_INFO::default();
    // The directory handle and output storage remain valid for the call.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileIdInfo,
            (&raw mut identity).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .ok()?;
    (identity.FileId.Identifier != [0; 16])
        .then_some((identity.VolumeSerialNumber, identity.FileId.Identifier))
}

#[cfg(not(windows))]
fn identity(_: &Path) -> Option<(u64, [u8; 16])> {
    None
}

#[cfg(windows)]
fn path_units(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().collect()
}

#[cfg(not(windows))]
fn path_units(path: &Path) -> Vec<u16> {
    path.to_string_lossy().encode_utf16().collect()
}

#[cfg(windows)]
fn from_units(units: &[u16]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    std::ffi::OsString::from_wide(units).into()
}

#[cfg(not(windows))]
fn from_units(units: &[u16]) -> PathBuf {
    String::from_utf16_lossy(units).into()
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn prefix_end(scope: &[u8]) -> Result<Vec<u8>> {
    let mut end = scope.to_vec();
    let separator = end
        .last_mut()
        .filter(|separator| **separator == 0)
        .ok_or_else(invalid)?;
    *separator = 1;
    Ok(end)
}

fn manifest(transaction: &redb::ReadTransaction, scope: &[u8]) -> Result<Option<Manifest>> {
    match transaction.open_table(SCOPES) {
        Ok(scopes) => Ok(scopes
            .get(scope)
            .map_err(message)?
            .map(|record| record.value())),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(error) => Err(message(error)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SavedPreview {
    None,
    Hints,
    Index,
}

pub(super) fn preview_available(root: &Path, options: ListingOptions) -> SavedPreview {
    if !enabled() {
        return SavedPreview::None;
    }
    let Ok(stored) = DATABASE.try_lock() else {
        return SavedPreview::Index;
    };
    let database = stored.clone();
    drop(stored);
    let Some(db) = database else {
        // Never open or repair a database on the search worker for this probe.
        return if database_path().is_some_and(|path| path.try_exists().unwrap_or(true)) {
            SavedPreview::Index
        } else {
            SavedPreview::None
        };
    };
    let present = (|| {
        let transaction = db.begin_read().map_err(message)?;
        let scope = key(root, options)?;
        if manifest(&transaction, &scope)?
            .is_some_and(|record| record.1 <= budget() && record.3 != 0)
        {
            return Ok(SavedPreview::Index);
        }
        match transaction.open_table(MFT_HINTS) {
            Ok(table) if table.get(scope.as_slice()).map_err(message)?.is_some() => {
                Ok(SavedPreview::Hints)
            }
            Ok(_) | Err(TableError::TableDoesNotExist(_)) => Ok(SavedPreview::None),
            Err(error) => Err(message(error)),
        }
    })();
    present.unwrap_or(SavedPreview::Index)
}

fn read_mft_hints(transaction: &redb::ReadTransaction, scope: &[u8]) -> Result<Vec<PathBuf>> {
    let table = match transaction.open_table(MFT_HINTS) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(error) => return Err(message(error)),
    };
    table.get(scope).map_err(message)?.map_or_else(
        || Ok(Vec::new()),
        |record| decode_mft_hints(scope, record.value()),
    )
}

pub(super) fn save_mft_hint(
    root: &Path,
    options: ListingOptions,
    epoch: u64,
    path: &Path,
) -> Result<()> {
    if !enabled() || revision() != epoch {
        return Ok(());
    }
    if !root.is_absolute() || !path.is_absolute() {
        return Err(invalid());
    }
    let Ok(path) = path.strip_prefix(root) else {
        return Err(invalid());
    };
    if !relative(path) {
        return Err(invalid());
    }
    let scope = key(root, options)?;
    if scope.get(2) != Some(&1) {
        return Ok(());
    }
    let Some(db) = database(true).map_err(message)? else {
        return Ok(());
    };
    let transaction = db.begin_write().map_err(message)?;
    if !enabled() || revision() != epoch {
        return Ok(());
    }
    if merge_mft_hint(&transaction, &scope, path)? {
        trim_mft_hints(&transaction, &scope, budget())?;
        let _policy = POLICY.lock().unwrap();
        if enabled() && revision() == epoch {
            commit(transaction)?;
        }
    }
    Ok(())
}

fn merge_mft_hint(transaction: &WriteTransaction, scope: &[u8], path: &Path) -> Result<bool> {
    let mut table = transaction.open_table(MFT_HINTS).map_err(message)?;
    let previous = table
        .get(scope)
        .map_err(message)?
        .and_then(|record| decode_mft_hints(scope, record.value()).ok())
        .unwrap_or_default();
    if previous
        .first()
        .is_some_and(|first| first.as_os_str() == path.as_os_str())
    {
        return Ok(false);
    }
    let mut record = unix_time().to_le_bytes().to_vec();
    let paths = std::iter::once(path).chain(
        previous
            .iter()
            .map(PathBuf::as_path)
            .filter(|previous| previous.as_os_str() != path.as_os_str()),
    );
    for (index, path) in paths.take(BLOCK_ROWS).enumerate() {
        let units = path_units(path);
        if units.is_empty() || units.len() > MAX_PATH_UNITS || units.contains(&0) {
            return Err(invalid());
        }
        if record.len() + 4 + units.len() * 2 + 4 > MFT_HINT_BYTES {
            if index == 0 {
                return Err(invalid());
            }
            break;
        }
        // Keep the existing path decoder format, without expanding a small
        // disk record into many copies of an unusually long shared prefix.
        record.extend_from_slice(&0_u16.to_le_bytes());
        record.extend_from_slice(&(units.len() as u16).to_le_bytes());
        record.extend(units.into_iter().flat_map(u16::to_le_bytes));
    }
    seal_record(scope, &mut record);
    table.insert(scope, record.as_slice()).map_err(message)?;
    Ok(true)
}

fn mft_hint_record<'a>(scope: &[u8], record: &'a [u8]) -> Result<(u64, &'a [u8])> {
    if record.len() > MFT_HINT_BYTES {
        return Err(invalid());
    }
    let (updated, paths) = checked_record(scope, record)?
        .split_first_chunk::<8>()
        .filter(|(_, paths)| !paths.is_empty())
        .ok_or_else(invalid)?;
    Ok((u64::from_le_bytes(*updated), paths))
}

fn decode_mft_hints(scope: &[u8], record: &[u8]) -> Result<Vec<PathBuf>> {
    let (_, paths) = mft_hint_record(scope, record)?;
    let mut decoder = Decoder::new(paths);
    let mut decoded = Vec::new();
    let mut bytes = 0;
    while let Some(path) = decoder.next()? {
        bytes += path.as_os_str().len();
        if bytes > MFT_HINT_BYTES * 2 {
            return Err(invalid());
        }
        decoded.push(path);
    }
    Ok(decoded)
}

pub(super) fn has_scope(root: &Path, options: ListingOptions) -> bool {
    if !enabled() {
        return false;
    }
    let result = (|| {
        let scope = key(root, options)?;
        let Some(db) = database(false).map_err(message)? else {
            return Ok::<_, String>(false);
        };
        let transaction = db.begin_read().map_err(message)?;
        // An older snapshot still provides candidates; direct scanning can
        // replace it once it is old enough without rewriting on every search.
        let now = unix_time();
        let found = manifest(&transaction, &scope)?.is_some_and(|record| {
            record.1 <= budget()
                && record.4 & UPDATED_FORMAT != 0
                && now
                    .checked_sub(record.5)
                    .is_some_and(|age| age < REFRESH_SECONDS)
        });
        if found {
            touch(&scope);
        }
        Ok(found)
    })();
    result.unwrap_or(false)
}

#[cfg(windows)]
pub(super) fn has_catalogue_checkpoint(root: &Path, options: ListingOptions) -> bool {
    let found = || -> Result<bool> {
        if !enabled() {
            return Ok(false);
        }
        let Some(db) = database(false).map_err(message)? else {
            return Ok(false);
        };
        let scope = key(root, options)?;
        if scope.get(2) != Some(&1) {
            return Ok(false);
        }
        let transaction = db.begin_read().map_err(message)?;
        Ok(manifest(&transaction, &scope)?
            .is_some_and(|saved| saved.4 & CATALOGUE_VALID != 0 && saved.1 <= budget()))
    };
    found().unwrap_or(false)
}

pub(super) fn load_catalogue<T>(
    root: &Path,
    options: ListingOptions,
    max_bytes: usize,
    should_stop: impl Fn() -> bool + Sync,
    decode: impl FnOnce(&[u8], CataloguePages<'_>) -> Result<Option<T>>,
) -> Result<Option<T>> {
    if !enabled() || should_stop() {
        return Ok(None);
    }
    let epoch = revision();
    let Some(db) = database(false).map_err(message)? else {
        return Ok(None);
    };
    let scope = key(root, options)?;
    if scope.get(2) != Some(&1) {
        return Ok(None);
    }
    let stop = || should_stop() || !enabled() || revision() != epoch;
    let saved = read_catalogue(&db, &scope, max_bytes, stop, decode)?;
    if saved.is_some() {
        touch(&scope);
    }
    Ok(saved)
}

fn read_catalogue<T>(
    db: &Database,
    scope: &[u8],
    max_bytes: usize,
    should_stop: impl Fn() -> bool + Sync,
    decode: impl FnOnce(&[u8], CataloguePages<'_>) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let transaction = db.begin_read().map_err(message)?;
    let Some(saved) = manifest(&transaction, scope)? else {
        return Ok(None);
    };
    if saved.4 & CATALOGUE_VALID == 0 || saved.1 > budget() || should_stop() {
        return Ok(None);
    }
    let table = transaction.open_table(CATALOGUE_PAGES).map_err(message)?;
    let key = block_key(scope, 0);
    let header = table
        .get(key.as_slice())
        .map_err(message)?
        .ok_or_else(invalid)?;
    let (page_count, checkpoint) = checked_record(key.as_slice(), header.value())?
        .split_first_chunk::<8>()
        .ok_or_else(invalid)?;
    let page_count = usize::try_from(u64::from_le_bytes(*page_count)).map_err(message)?;
    if page_count == 0 || checkpoint.is_empty() || checkpoint.len() > CHECKPOINT_LIMIT {
        return Err(invalid());
    }
    let Some(remaining) = max_bytes
        .checked_sub(checkpoint.len())
        .and_then(|bytes| bytes.checked_sub(page_count.checked_mul(size_of::<Vec<u8>>())?))
    else {
        return Ok(None);
    };
    if page_count as u64 > saved.1 / (key.len() + size_of::<u32>() + 1) as u64 {
        return Err(invalid());
    }
    if should_stop() {
        return Ok(None);
    }
    let pages = CataloguePages {
        table: &table,
        scope,
        count: page_count,
        remaining: AtomicUsize::new(remaining),
        should_stop: &should_stop,
    };
    let restored = decode(checkpoint, pages)?;
    Ok(restored.filter(|_| !should_stop()))
}

pub(super) struct CataloguePages<'a> {
    table: &'a ReadOnlyTable<&'static [u8], &'static [u8]>,
    scope: &'a [u8],
    count: usize,
    remaining: AtomicUsize,
    should_stop: &'a (dyn Fn() -> bool + Sync),
}

impl CataloguePages<'_> {
    /// Visits bounded batches in sealed page order. A successful return
    /// certifies EOF; a cancelled or declined visit cannot certify coverage.
    #[cfg(any(test, all(windows, feature = "search-perf")))]
    pub(super) fn visit<T: Send>(
        self,
        decode: impl Fn(&[u8]) -> Option<T> + Sync,
        mut visit: impl FnMut(T) -> bool,
        pool: Option<&rayon::ThreadPool>,
    ) -> Result<bool> {
        let workers = pool.map_or(1, rayon::ThreadPool::current_num_threads);
        let per_guard = CATALOGUE_PAGE_LIMIT + self.scope.len() + size_of::<u64>() + 128;
        let batch_size = (self.remaining.into_inner() / per_guard)
            .min(workers.saturating_mul(2))
            .min(self.count);
        if batch_size == 0 {
            return Ok(false);
        }
        let mut key = block_key(self.scope, 1);
        let end = prefix_end(self.scope)?;
        let mut records = self
            .table
            .range(key.as_slice()..end.as_slice())
            .map_err(message)?;
        let mut guards = Vec::with_capacity(batch_size);
        for base in (1..=self.count).step_by(batch_size) {
            if (self.should_stop)() {
                return Ok(false);
            }
            let count = (self.count - base + 1).min(batch_size);
            for ordinal in base..base + count {
                set_block_key(&mut key, self.scope.len(), ordinal as u64);
                let (record, page) = records.next().ok_or_else(invalid)?.map_err(message)?;
                if record.value() != key.as_slice()
                    || page.value().len() <= size_of::<u32>()
                    || page.value().len() > CATALOGUE_PAGE_LIMIT + size_of::<u32>()
                {
                    return Err(invalid());
                }
                guards.push((record, page));
            }
            let pages: Vec<_> = guards
                .iter()
                .map(|(key, page)| (key.value(), page.value()))
                .collect();
            let parse = |&(key, page): &(&[u8], &[u8])| -> Result<Option<T>> {
                if (self.should_stop)() {
                    return Ok(None);
                }
                Ok(decode(checked_record(key, page)?))
            };
            let decoded: Result<Vec<_>> = match pool.filter(|_| count > 1) {
                Some(pool) => pool.install(|| pages.par_iter().map(parse).collect()),
                None => pages.iter().map(parse).collect(),
            };
            guards.clear();
            for page in decoded? {
                let Some(page) = page else { return Ok(false) };
                if (self.should_stop)() || !visit(page) {
                    return Ok(false);
                }
            }
        }
        if records.next().is_some() {
            return Err(invalid());
        }
        Ok(!(self.should_stop)())
    }

    pub(super) fn decode<T: Send>(
        self,
        decode: impl Fn(&[u8]) -> Option<T> + Sync,
        pool: Option<&rayon::ThreadPool>,
    ) -> Result<Option<Vec<T>>> {
        // Use contiguous ranges in the same read transaction. Each decoder
        // borrows the checked page directly from its database guard.
        let batch_size = pool.map_or(self.count, |pool| {
            self.count.div_ceil(pool.current_num_threads()).max(8)
        });
        let batches = self.count.div_ceil(batch_size);
        let read = |batch: usize| {
            let first = batch * batch_size + 1;
            let last = self.count.min(first + batch_size - 1);
            let start = block_key(self.scope, first as u64);
            let end = if last == self.count {
                prefix_end(self.scope)?
            } else {
                block_key(self.scope, (last + 1) as u64)
            };
            let mut records = self
                .table
                .range(start.as_slice()..end.as_slice())
                .map_err(message)?;
            let mut decoded = Vec::new();
            decoded
                .try_reserve_exact(last - first + 1)
                .map_err(message)?;
            let mut key = start.clone();
            for index in first..=last {
                if (self.should_stop)() {
                    return Ok(None);
                }
                set_block_key(&mut key, self.scope.len(), index as u64);
                let (record, page) = records.next().ok_or_else(invalid)?.map_err(message)?;
                let page = checked_record(key.as_slice(), page.value())?;
                if record.value() != key.as_slice()
                    || page.is_empty()
                    || page.len() > CATALOGUE_PAGE_LIMIT
                {
                    return Err(invalid());
                }
                if self
                    .remaining
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                        remaining.checked_sub(page.len())
                    })
                    .is_err()
                {
                    return Ok(None);
                }
                let Some(page) = decode(page) else {
                    return Ok(None);
                };
                decoded.push(page);
            }
            if records.next().is_some() {
                return Err(invalid());
            }
            Ok(Some(decoded))
        };
        let groups = if let Some(pool) = pool.filter(|_| batches > 1) {
            pool.install(|| {
                (0..batches)
                    .into_par_iter()
                    .map(read)
                    .collect::<Result<Vec<_>>>()
            })?
        } else {
            (0..batches).map(read).collect::<Result<Vec<_>>>()?
        };
        Ok(groups
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .map(|groups| groups.into_iter().flatten().collect()))
    }
}

fn block_key(scope: &[u8], block: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(scope.len() + size_of::<u64>());
    key.extend_from_slice(scope);
    key.extend_from_slice(&block.to_be_bytes());
    key
}

fn set_block_key(key: &mut [u8], scope_len: usize, block: u64) {
    key[scope_len..scope_len + size_of::<u64>()].copy_from_slice(&block.to_be_bytes());
}

fn record_checksum(key: &[u8], data: &[u8]) -> u32 {
    let mut checksum = crc32fast::Hasher::new();
    checksum.update(key);
    checksum.update(data);
    checksum.finalize()
}

fn seal_record(key: &[u8], data: &mut Vec<u8>) {
    data.extend_from_slice(&record_checksum(key, data).to_le_bytes());
}

fn checked_record<'a>(key: &[u8], record: &'a [u8]) -> Result<&'a [u8]> {
    let (data, checksum) = record.split_last_chunk::<4>().ok_or_else(invalid)?;
    (u32::from_le_bytes(*checksum) == record_checksum(key, data))
        .then_some(data)
        .ok_or_else(invalid)
}

pub(super) struct Build {
    transaction: WriteTransaction,
    root: PathBuf,
    scope: Vec<u8>,
    epoch: u64,
    block: Block,
    packed_path: PackedPathBuffers,
    bytes: u64,
    catalogue_bytes: u64,
    rows: u64,
    blocks: u64,
    had_preview: bool,
    started: Option<Instant>,
}

impl Build {
    pub(super) fn begin_at(
        root: &Path,
        options: ListingOptions,
        epoch: u64,
    ) -> Result<Option<Self>> {
        if !enabled() || revision() != epoch {
            return Ok(None);
        }
        let scope = key(root, options)?;
        let Some(db) = database(true).map_err(message)? else {
            return Ok(None);
        };
        let transaction = db.begin_write().map_err(message)?;
        if !enabled() || EPOCH.load(Ordering::Acquire) != epoch {
            return Ok(None);
        }
        let had_preview = {
            let scopes = transaction.open_table(SCOPES).map_err(message)?;
            let saved = scopes.get(scope.as_slice()).map_err(message)?;
            saved.is_some_and(|saved| saved.value().1 <= budget() && saved.value().3 != 0)
        };
        // This write transaction is a draft: active readers continue to see
        // the previous generation until its replacement commits as one unit.
        remove_scope_blocks(&transaction, &scope)?;
        Ok(Some(Self {
            transaction,
            root: root.to_owned(),
            scope,
            epoch,
            block: Block::new(),
            packed_path: PackedPathBuffers::default(),
            bytes: 0,
            catalogue_bytes: 0,
            rows: 0,
            blocks: 0,
            had_preview,
            started: std::env::var_os("ALTOVE_PERF").map(|_| Instant::now()),
        }))
    }

    #[cfg(test)]
    pub(super) fn push(&mut self, entries: &[Entry]) -> Result<()> {
        self.push_rows(entries.iter().map(RowRef::from))
    }

    pub(super) fn push_rows<'a>(
        &mut self,
        entries: impl IntoIterator<Item = RowRef<'a>>,
    ) -> Result<()> {
        self.check()?;
        let mut packed_path = std::mem::take(&mut self.packed_path);
        let result = self.push_buffered(entries, &mut packed_path);
        self.packed_path = packed_path;
        result
    }

    fn push_buffered<'a>(
        &mut self,
        entries: impl IntoIterator<Item = RowRef<'a>>,
        packed_path: &mut PackedPathBuffers,
    ) -> Result<()> {
        let mut current_parent: Option<&Path> = None;
        let mut prefix = None;
        for entry in entries {
            if let Some(parent) = entry.compact_parent() {
                if current_parent.is_none_or(|current| !std::ptr::eq(current, parent)) {
                    current_parent = Some(parent);
                    prefix = packed_path.prepare_parent(&self.root, parent);
                }
                if let Some(prefix) = prefix
                    && packed_path.append_name(prefix, entry.name())
                {
                    self.flush_before(packed_path.units.len())?;
                    self.block.push_folded(
                        &packed_path.units,
                        &packed_path.folded_name,
                        &packed_path.folded_path,
                    );
                    continue;
                }
            }
            let full_path = entry.path();
            let Ok(path) = full_path.strip_prefix(&self.root) else {
                continue;
            };
            if !relative(path) {
                continue;
            }
            let units = path_units(path);
            if units.len() > MAX_PATH_UNITS || units.contains(&0) {
                continue;
            }
            self.flush_before(units.len())?;
            self.block.push(path, &units);
        }
        Ok(())
    }

    fn flush_before(&mut self, units: usize) -> Result<()> {
        if self.block.rows == BLOCK_ROWS || self.block.data.len() + units * 2 + 4 > BLOCK_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        if !enabled() || EPOCH.load(Ordering::Acquire) != self.epoch {
            return Err("永続検索索引の保存が取り消されました".into());
        }
        Ok(())
    }

    pub(super) fn ensure_preview(self, partial: bool) -> Result<Option<Self>> {
        if self.had_preview {
            return Ok(Some(self));
        }
        let Some(db) = database(false).map_err(message)? else {
            return Ok(None);
        };
        self.publish_preview(&db, partial)
    }

    fn publish_preview(mut self, db: &Database, partial: bool) -> Result<Option<Self>> {
        self.flush()?;
        if self.blocks == 0 || self.catalogue_bytes != 0 {
            return Ok(Some(self));
        }
        // Seed an empty cache before writing the larger optional checkpoint.
        // This generation can only supply hints, even if the app exits now.
        let preview = self.write_manifest(u8::from(partial))?;
        trim(&self.transaction, &self.scope, budget())?;
        self.check()?;
        commit(self.transaction)?;
        if let Some(started) = self.started {
            eprintln!(
                "altove_perf search_disk_preview_commit {:.3} {}",
                started.elapsed().as_secs_f64() * 1_000.0,
                self.bytes,
            );
        }
        self.transaction = db.begin_write().map_err(message)?;
        self.check()?;
        let same_preview = {
            let scopes = self.transaction.open_table(SCOPES).map_err(message)?;
            let saved = scopes.get(self.scope.as_slice()).map_err(message)?;
            saved.is_some_and(|saved| {
                let current = saved.value();
                // The eviction worker can touch only the last-use timestamp.
                (current.1, current.2, current.3, current.4, current.5)
                    == (preview.1, preview.2, preview.3, preview.4, preview.5)
            })
        };
        self.had_preview = same_preview;
        Ok(same_preview.then_some(self))
    }

    fn write_manifest(&self, flags: u8) -> Result<Manifest> {
        let mut scopes = self.transaction.open_table(SCOPES).map_err(message)?;
        let now = unix_time();
        let saved = (now, self.bytes, self.rows, self.blocks, flags, now);
        scopes
            .insert(self.scope.as_slice(), saved)
            .map_err(message)?;
        Ok(saved)
    }

    pub(super) fn save_catalogue(
        &mut self,
        checkpoint: &[u8],
        pages: impl IntoIterator<Item = Vec<u8>>,
    ) -> Result<bool> {
        self.flush()?;
        self.discard_catalogue()?;
        let started = self.started.map(|_| Instant::now());
        if self.scope.get(2) != Some(&1)
            || checkpoint.is_empty()
            || checkpoint.len() > CHECKPOINT_LIMIT
        {
            return Ok(false);
        }
        let mut key = block_key(&self.scope, 0);
        let mut bytes = (key.len() + size_of::<u64>() + checkpoint.len() + size_of::<u32>()) as u64;
        let mut pages_written = 0_u64;
        let mut table = self
            .transaction
            .open_table(CATALOGUE_PAGES)
            .map_err(message)?;
        for mut page in pages {
            self.check()?;
            bytes = bytes.saturating_add((key.len() + page.len() + size_of::<u32>()) as u64);
            if page.is_empty()
                || page.len() > CATALOGUE_PAGE_LIMIT
                || self.bytes.saturating_add(bytes) > budget()
            {
                drop(table);
                self.discard_catalogue()?;
                return Ok(false);
            }
            pages_written += 1;
            set_block_key(&mut key, self.scope.len(), pages_written);
            seal_record(key.as_slice(), &mut page);
            table
                .insert(key.as_slice(), page.as_slice())
                .map_err(message)?;
        }
        if pages_written == 0 {
            return Ok(false);
        }
        let mut header = Vec::with_capacity(size_of::<u64>() + checkpoint.len() + size_of::<u32>());
        header.extend_from_slice(&pages_written.to_le_bytes());
        header.extend_from_slice(checkpoint);
        set_block_key(&mut key, self.scope.len(), 0);
        seal_record(key.as_slice(), &mut header);
        table
            .insert(key.as_slice(), header.as_slice())
            .map_err(message)?;
        self.catalogue_bytes = bytes;
        if let Some(started) = started {
            eprintln!(
                "altove_perf search_checkpoint_write {:.3} {bytes}",
                started.elapsed().as_secs_f64() * 1_000.0
            );
        }
        Ok(true)
    }

    fn discard_catalogue(&mut self) -> Result<()> {
        self.catalogue_bytes = 0;
        remove_auxiliary_scope(&self.transaction, &self.scope, CATALOGUE_PAGES)
    }

    fn flush(&mut self) -> Result<()> {
        self.check()?;
        if self.block.rows == 0 {
            return Ok(());
        }
        let key = block_key(&self.scope, self.blocks);
        let bytes = self.bytes + (2 * key.len() + self.block.data.len() + FILTER_BYTES * 2) as u64;
        if bytes > budget() {
            return Err("永続検索索引の容量上限に達しました".into());
        }
        if bytes.saturating_add(self.catalogue_bytes) > budget() {
            self.discard_catalogue()?;
        }
        self.transaction
            .open_table(ROWS)
            .map_err(message)?
            .insert(key.as_slice(), self.block.data.as_slice())
            .map_err(message)?;
        self.transaction
            .open_table(FILTERS)
            .map_err(message)?
            .insert(key.as_slice(), self.block.filters.as_slice())
            .map_err(message)?;
        self.bytes = bytes;
        self.rows += self.block.rows as u64;
        self.blocks += 1;
        self.block.reset();
        Ok(())
    }

    fn build_vectors(&self) -> Result<u64> {
        if self.blocks == 0 {
            return Ok(0);
        }
        let limit = budget().saturating_sub(self.bytes + self.catalogue_bytes);
        let minimum = self
            .blocks
            .div_ceil(VECTOR_BLOCKS as u64)
            .saturating_mul(FILTER_LANES as u64)
            .saturating_mul((self.scope.len() + size_of::<u64>() + size_of::<u16>() + 5) as u64);
        if minimum > limit {
            return Ok(0);
        }
        let filters = self.transaction.open_table(FILTERS).map_err(message)?;
        let end = prefix_end(&self.scope)?;
        let mut records = filters
            .range(self.scope.as_slice()..end.as_slice())
            .map_err(message)?;
        let mut vectors = self
            .transaction
            .open_table(FILTER_VECTORS)
            .map_err(message)?;
        let mut filter_key = block_key(&self.scope, 0);
        let mut lane_key = filter_key.clone();
        lane_key.extend_from_slice(&[0, 0]);
        let lane_offset = self.scope.len() + size_of::<u64>();
        let mut lanes = vec![[0; VECTOR_WORDS]; FILTER_LANES];
        let mut data = Vec::new();
        let mut bytes = 0_u64;
        for start in (0..self.blocks).step_by(VECTOR_BLOCKS) {
            self.check()?;
            let count = (self.blocks - start).min(VECTOR_BLOCKS as u64) as usize;
            for offset in 0..count {
                set_block_key(&mut filter_key, self.scope.len(), start + offset as u64);
                let (key, value) = records.next().ok_or_else(invalid)?.map_err(message)?;
                if key.value() != filter_key.as_slice() {
                    return Err(invalid());
                }
                transpose_filter(&mut lanes, offset, value.value())?;
            }
            set_block_key(&mut lane_key, self.scope.len(), start);
            for (lane, words) in lanes.iter_mut().enumerate() {
                if lane.is_multiple_of(512) {
                    self.check()?;
                }
                encode_vector(words, count, &mut data)?;
                bytes = bytes.saturating_add((lane_key.len() + data.len()) as u64);
                if bytes > limit {
                    drop(vectors);
                    remove_auxiliary_scope(&self.transaction, &self.scope, FILTER_VECTORS)?;
                    return Ok(0);
                }
                lane_key[lane_offset..].copy_from_slice(&(lane as u16).to_be_bytes());
                vectors
                    .insert(lane_key.as_slice(), data.as_slice())
                    .map_err(message)?;
                words.fill(0);
            }
        }
        Ok(bytes)
    }

    pub(super) fn finish(mut self, partial: bool) -> Result<()> {
        self.flush()?;
        if self.protect_preview_before_vectors() {
            let Some(preview) = self.ensure_preview(partial)? else {
                return Ok(());
            };
            self = preview;
        }
        self.check()?;
        let vector_started = self.started.map(|_| Instant::now());
        let vector_bytes = if self.blocks >= MIN_VECTOR_BLOCKS {
            self.build_vectors()?
        } else {
            0
        };
        if let Some(vector_started) = vector_started {
            eprintln!(
                "altove_perf search_filter_vectors_write {:.3} {vector_bytes}",
                vector_started.elapsed().as_secs_f64() * 1_000.0
            );
        }
        let flags = u8::from(partial)
            | (u8::from(vector_bytes != 0) * FILTER_VECTORS_VALID)
            | (u8::from(self.catalogue_bytes != 0) * CATALOGUE_VALID)
            | UPDATED_FORMAT;
        self.bytes += self.catalogue_bytes + vector_bytes;
        self.write_manifest(flags)?;
        if vector_bytes != 0 || self.catalogue_bytes != 0 {
            self.transaction
                .open_table(AUXILIARY_SCOPES)
                .map_err(message)?
                .insert(self.scope.as_slice(), flags)
                .map_err(message)?;
        }
        trim(&self.transaction, &self.scope, budget())?;
        self.check()?;
        commit(self.transaction)?;
        if let Some(started) = self.started {
            eprintln!(
                "altove_perf search_disk_index_commit {:.3} {}",
                started.elapsed().as_secs_f64() * 1_000.0,
                self.bytes
            );
        }
        touch(&self.scope);
        if database_path()
            .and_then(|path| fs::metadata(path).ok())
            .is_some_and(|file| file.len() > budget())
        {
            compact_if_idle();
        }
        #[cfg(test)]
        if std::env::var_os("ALTOVE_TEST_TRACE_NAME_INDEX").is_some() {
            eprintln!(
                "disk name index committed {} rows, {} blocks, {} bytes, partial {}, vector bytes {}, checkpoint bytes {}",
                self.rows, self.blocks, self.bytes, partial, vector_bytes, self.catalogue_bytes,
            );
        }
        Ok(())
    }

    fn protect_preview_before_vectors(&self) -> bool {
        self.blocks >= MIN_VECTOR_BLOCKS && !self.had_preview && self.catalogue_bytes == 0
    }
}

fn transpose_filter(lanes: &mut [[u64; VECTOR_WORDS]], block: usize, filter: &[u8]) -> Result<()> {
    if filter.len() != FILTER_BYTES * 2 {
        return Err(invalid());
    }
    let word = block / u64::BITS as usize;
    let mask = 1_u64 << (block % u64::BITS as usize);
    for (index, &byte) in filter.iter().enumerate() {
        let mut bits = byte;
        while bits != 0 {
            let lane = index * 8 + bits.trailing_zeros() as usize;
            lanes[lane][word] |= mask;
            bits &= bits - 1;
        }
    }
    Ok(())
}

fn vector_checksum(data: &[u8]) -> u32 {
    data.iter().fold(0x811c_9dc5, |hash, &byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

fn vector_word_count(blocks: usize) -> usize {
    blocks.div_ceil(u64::BITS as usize)
}

fn vector_tail_mask(blocks: usize) -> u64 {
    u64::MAX >> ((u64::BITS as usize - blocks % u64::BITS as usize) % u64::BITS as usize)
}

fn vector_members(words: &[u64]) -> impl Iterator<Item = u32> + '_ {
    words.iter().enumerate().flat_map(|(index, &word)| {
        let mut remaining = word;
        std::iter::from_fn(move || {
            if remaining == 0 {
                return None;
            }
            let block = index as u32 * u64::BITS + remaining.trailing_zeros();
            remaining &= remaining - 1;
            Some(block)
        })
    })
}

fn encode_vector(words: &[u64; VECTOR_WORDS], blocks: usize, output: &mut Vec<u8>) -> Result<()> {
    let words = &words[..vector_word_count(blocks)];
    let count = words
        .iter()
        .map(|word| word.count_ones() as usize)
        .sum::<usize>();
    let dense_bytes = size_of_val(words);
    output.clear();
    if count == 0 {
        output.push(0);
    } else if count == blocks {
        output.push(1);
    } else if count * size_of::<u16>() + 16 < dense_bytes {
        let bitmap = RoaringBitmap::from_sorted_iter(vector_members(words)).map_err(message)?;
        output.push(2);
        bitmap.serialize_into(&mut *output).map_err(message)?;
    } else {
        // Dense roaring arrays can be several times larger than this bitmap.
        output.push(3);
        output.extend(words.iter().flat_map(|word| word.to_le_bytes()));
    }
    output.extend_from_slice(&vector_checksum(output).to_le_bytes());
    Ok(())
}

fn decode_vector(data: &[u8], blocks: usize) -> Result<[u64; VECTOR_WORDS]> {
    let (data, checksum) = data.split_last_chunk::<4>().ok_or_else(invalid)?;
    if vector_checksum(data) != u32::from_le_bytes(*checksum) {
        return Err(invalid());
    }
    let (&kind, payload) = data.split_first().ok_or_else(invalid)?;
    let mut vector = [0; VECTOR_WORDS];
    let used = &mut vector[..vector_word_count(blocks)];
    let tail = vector_tail_mask(blocks);
    match kind {
        0 if payload.is_empty() => {}
        1 if payload.is_empty() => {
            used.fill(u64::MAX);
            *used.last_mut().ok_or_else(invalid)? = tail;
        }
        2 if payload.len() < size_of_val(used) => {
            let mut reader = Cursor::new(payload);
            let bitmap = RoaringBitmap::deserialize_from(&mut reader).map_err(message)?;
            if bitmap.max().is_some_and(|block| block as usize >= blocks)
                || reader.position() as usize != payload.len()
            {
                return Err(invalid());
            }
            for block in bitmap {
                used[block as usize / u64::BITS as usize] |= 1 << (block % u64::BITS);
            }
        }
        3 if payload.len() == size_of_val(used) => {
            for (word, bytes) in used.iter_mut().zip(payload.chunks_exact(size_of::<u64>())) {
                *word = u64::from_le_bytes(bytes.try_into().map_err(message)?);
            }
            if *used.last().ok_or_else(invalid)? & !tail != 0 {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }
    Ok(vector)
}

fn remove_scope_blocks(transaction: &WriteTransaction, scope: &[u8]) -> Result<()> {
    let end = prefix_end(scope)?;
    transaction
        .open_table(ROWS)
        .map_err(message)?
        .retain_in(scope..end.as_slice(), |_, _| false)
        .map_err(message)?;
    transaction
        .open_table(FILTERS)
        .map_err(message)?
        .retain_in(scope..end.as_slice(), |_, _| false)
        .map_err(message)?;
    for table in [FILTER_VECTORS, CATALOGUE_PAGES] {
        remove_auxiliary_scope(transaction, scope, table)?;
    }
    transaction
        .open_table(AUXILIARY_SCOPES)
        .map_err(message)?
        .remove(scope)
        .map_err(message)?;
    Ok(())
}

fn remove_auxiliary_scope(
    transaction: &WriteTransaction,
    scope: &[u8],
    table: TableDefinition<'_, &'static [u8], &'static [u8]>,
) -> Result<()> {
    let end = prefix_end(scope)?;
    transaction
        .open_table(table)
        .map_err(message)?
        .retain_in(scope..end.as_slice(), |_, _| false)
        .map_err(message)?;
    Ok(())
}

fn trim(transaction: &WriteTransaction, preserve: &[u8], limit: u64) -> Result<()> {
    let mut scopes = transaction.open_table(SCOPES).map_err(message)?;
    // Downgraded writers can replace or remove a v2 manifest without knowing
    // about its auxiliary records. Reclaim those records on the next write.
    let orphaned = {
        let auxiliary = transaction.open_table(AUXILIARY_SCOPES).map_err(message)?;
        let mut orphaned = Vec::new();
        for row in auxiliary.iter().map_err(message)? {
            let (key, flags) = row.map_err(message)?;
            if scopes
                .get(key.value())
                .map_err(message)?
                .is_none_or(|saved| saved.value().4 != flags.value())
            {
                orphaned.push(key.value().to_vec());
            }
        }
        orphaned
    };
    for scope in orphaned {
        for table in [FILTER_VECTORS, CATALOGUE_PAGES] {
            remove_auxiliary_scope(transaction, &scope, table)?;
        }
        transaction
            .open_table(AUXILIARY_SCOPES)
            .map_err(message)?
            .remove(scope.as_slice())
            .map_err(message)?;
    }
    let mut age_order = Vec::new();
    let mut bytes = 0u64;
    for row in scopes.iter().map_err(message)? {
        let (key, record) = row.map_err(message)?;
        let record = record.value();
        bytes = bytes.saturating_add(record.1);
        age_order.push((key.value().to_vec(), record));
    }
    {
        let recent = RECENT.lock().unwrap();
        for (key, record) in &mut age_order {
            if let Some(&age) = recent.get(key)
                && age > record.0
            {
                record.0 = age;
                scopes.insert(key.as_slice(), *record).map_err(message)?;
            }
        }
    }
    age_order.sort_unstable_by_key(|(_, record)| record.0);
    let mut count = age_order.len();
    for (key, record) in age_order {
        if count <= MAX_SCOPES && bytes <= limit {
            break;
        }
        if key != preserve {
            remove_scope_blocks(transaction, &key)?;
            scopes.remove(key.as_slice()).map_err(message)?;
            count -= 1;
            bytes = bytes.saturating_sub(record.1);
        }
    }
    drop(scopes);
    trim_mft_hints(transaction, preserve, limit)
}

fn trim_mft_hints(transaction: &WriteTransaction, preserve: &[u8], limit: u64) -> Result<()> {
    let scopes = transaction.open_table(SCOPES).map_err(message)?;
    let mut count = 0;
    let mut bytes = 0_u64;
    for scope in scopes.iter().map_err(message)? {
        let (_, manifest) = scope.map_err(message)?;
        count += 1;
        bytes = bytes.saturating_add(manifest.value().1);
    }
    let mut hints = transaction.open_table(MFT_HINTS).map_err(message)?;
    let mut age_order = Vec::new();
    for entry in hints.iter().map_err(message)? {
        let (key, record) = entry.map_err(message)?;
        let key = key.value();
        let record = record.value();
        let hint_only = scopes.get(key).map_err(message)?.is_none();
        count += usize::from(hint_only);
        let size = (key.len() + record.len()) as u64;
        bytes = bytes.saturating_add(size);
        let updated = mft_hint_record(key, record).map_or(0, |(updated, _)| updated);
        age_order.push((key.to_vec(), updated, size, hint_only));
    }
    age_order.sort_unstable_by_key(|(key, updated, ..)| (key.as_slice() == preserve, *updated));
    for (key, _, size, hint_only) in age_order {
        if count <= MAX_SCOPES && bytes <= limit {
            break;
        }
        hints.remove(key.as_slice()).map_err(message)?;
        count -= usize::from(hint_only);
        bytes = bytes.saturating_sub(size);
    }
    Ok(())
}

pub(super) fn clear() -> Result<()> {
    struct Clearing;
    impl Drop for Clearing {
        fn drop(&mut self) {
            CLEARING.store(false, Ordering::Release);
        }
    }
    let clearing = {
        let _policy = POLICY.lock().unwrap();
        if CLEARING.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        EPOCH.fetch_add(1, Ordering::AcqRel);
        Clearing
    };
    let current = clear_current();
    let legacy =
        catalogue::cache_dir().map_or(Ok(()), |base| remove_file(&base.join("names-v1.redb")));
    RECENT.lock().unwrap().clear();
    drop(clearing);
    current.and(legacy)
}

fn clear_current() -> Result<()> {
    let db = match database(false) {
        Ok(db) => db,
        Err(
            DatabaseError::Storage(StorageError::Corrupted(_)) | DatabaseError::UpgradeRequired(_),
        ) => {
            return database_path().map_or(Ok(()), |path| remove_file(&path));
        }
        Err(DatabaseError::Storage(StorageError::Io(error)))
            if error.kind() == std::io::ErrorKind::InvalidData =>
        {
            return database_path().map_or(Ok(()), |path| remove_file(&path));
        }
        Err(error) => return Err(message(error)),
    };
    if let Some(db) = db {
        let transaction = db.begin_write().map_err(message)?;
        clear_tables(&transaction)?;
        commit(transaction)?;
        drop(db);
        compact_if_idle();
    }
    Ok(())
}

fn clear_tables(transaction: &WriteTransaction) -> Result<()> {
    transaction.delete_table(SCOPES).map_err(message)?;
    transaction.delete_table(ROWS).map_err(message)?;
    transaction.delete_table(FILTERS).map_err(message)?;
    transaction.delete_table(FILTER_VECTORS).map_err(message)?;
    transaction.delete_table(CATALOGUE_PAGES).map_err(message)?;
    transaction
        .delete_table(AUXILIARY_SCOPES)
        .map_err(message)?;
    transaction.delete_table(MFT_HINTS).map_err(message)?;
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(message(error)),
    }
}

fn compact_if_idle() {
    if let Some(db) = DATABASE.lock().unwrap().as_mut().and_then(Arc::get_mut) {
        let _ = db.compact(CompactionMode::Balanced);
    }
}

pub(super) fn candidates(
    root: &Path,
    options: ListingOptions,
    target: Target,
    literal: &str,
    stop: impl Fn() -> bool + Sync,
    visit: impl FnMut(PathBuf) -> bool,
) -> Result<bool> {
    if target == Target::Content || !enabled() || stop() {
        return Ok(false);
    }
    let epoch = EPOCH.load(Ordering::Acquire);
    let Some(db) = database(false).map_err(message)? else {
        return Ok(false);
    };
    let scope = key(root, options)?;
    let stop = || stop() || !enabled() || EPOCH.load(Ordering::Acquire) != epoch;
    let pool = super::parallel_vectors_enabled()
        .then(|| super::search_pool(super::PARALLEL_THRESHOLD))
        .flatten();
    let found = query(&db, &scope, target, literal, stop, visit, pool)?;
    if found {
        touch(&scope);
    }
    Ok(found)
}

fn query(
    db: &Database,
    scope: &[u8],
    target: Target,
    literal: &str,
    stop: impl Fn() -> bool + Sync,
    mut visit: impl FnMut(PathBuf) -> bool,
    pool: Option<&rayon::ThreadPool>,
) -> Result<bool> {
    let transaction = db.begin_read().map_err(message)?;
    let literal = if cfg!(windows) && target == Target::Path {
        name_index::folded(&literal.replace('/', "\\"))
    } else {
        name_index::folded(literal)
    };
    if scope.get(2) == Some(&1)
        && let Ok(hints) = read_mft_hints(&transaction, scope)
    {
        for relative in hints {
            if stop()
                || ((literal.is_empty() || folded_path_text(&relative, target).contains(&literal))
                    && !visit(relative))
            {
                return Ok(false);
            }
        }
    }
    let Some(saved) = manifest(&transaction, scope)?.filter(|record| record.1 <= budget()) else {
        return Ok(false);
    };
    if saved.3 == 0 {
        return Ok(true);
    }
    let rows = transaction.open_table(ROWS).map_err(message)?;
    let width = literal.len().clamp(1, 3);
    let filter_start = if target == Target::Path {
        FILTER_BYTES * 8
    } else {
        0
    };
    let mut filter_bits: Vec<_> = literal
        .as_bytes()
        .windows(width)
        .flat_map(|window| bit_positions(gram(window)))
        .map(|bit| filter_start + bit)
        .collect();
    filter_bits.sort_unstable();
    filter_bits.dedup();
    let mut visited_blocks = 0_u64;
    if saved.4 & FILTER_VECTORS_VALID != 0
        && !filter_bits.is_empty()
        && let Ok(vectors) = transaction.open_table(FILTER_VECTORS)
    {
        let reader = VectorReader {
            rows: &rows,
            scope,
            target,
            literal: &literal,
            stop: &stop,
        };
        let Some(resume) = reader.query(&vectors, saved.3, &filter_bits, pool, &mut visit)? else {
            return Ok(true);
        };
        visited_blocks = resume;
    }

    let filters = transaction.open_table(FILTERS).map_err(message)?;
    let end = prefix_end(scope)?;
    let resume = block_key(scope, visited_blocks);
    let start = if visited_blocks == 0 {
        scope
    } else {
        resume.as_slice()
    };
    for record in filters.range(start..end.as_slice()).map_err(message)? {
        if stop() {
            return Ok(true);
        }
        let (key, filter) = record.map_err(message)?;
        visited_blocks += 1;
        let bits = filter.value();
        if bits.len() != 2 * FILTER_BYTES {
            return Err(invalid());
        }
        if !filter_bits
            .iter()
            .all(|&bit| bits[bit / 8] & (1 << (bit % 8)) != 0)
        {
            continue;
        }
        let value = rows
            .get(key.value())
            .map_err(message)?
            .ok_or_else(invalid)?;
        if !scan_block(value.value(), target, &literal, &stop, &mut visit)? {
            return Ok(true);
        }
    }
    if visited_blocks != saved.3 {
        return Err(invalid());
    }
    Ok(true)
}

fn scan_block(
    data: &[u8],
    target: Target,
    literal: &str,
    stop: &impl Fn() -> bool,
    visit: &mut impl FnMut(PathBuf) -> bool,
) -> Result<bool> {
    let mut decoder = Decoder::new(data);
    while let Some(path) = decoder.next()? {
        if stop() {
            return Ok(false);
        }
        if (literal.is_empty() || folded_path_text(&path, target).contains(literal)) && !visit(path)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

type ReadTable = ReadOnlyTable<&'static [u8], &'static [u8]>;

struct VectorReader<'a, Stop> {
    rows: &'a ReadTable,
    scope: &'a [u8],
    target: Target,
    literal: &'a str,
    stop: &'a Stop,
}

impl<Stop: Fn() -> bool + Sync> VectorReader<'_, Stop> {
    // None means the vector scan is complete or stopped. Some resumes through
    // the ordinary block filters, starting at the first unprocessed chunk.
    fn query(
        &self,
        vectors: &ReadTable,
        blocks: u64,
        filter_bits: &[usize],
        pool: Option<&rayon::ThreadPool>,
        visit: &mut impl FnMut(PathBuf) -> bool,
    ) -> Result<Option<u64>> {
        let mut metrics = std::env::var_os("ALTOVE_PERF").map(|_| VectorMetrics::new());
        let mut row_key = block_key(self.scope, 0);
        let mut lane_key = row_key.clone();
        lane_key.extend_from_slice(&[0, 0]);
        let mut prefetched = Vec::new().into_iter();
        let mut start = 0;
        let mut dense_previous_chunk = false;
        while start < blocks && !(self.stop)() {
            let count = (blocks - start).min(VECTOR_BLOCKS as u64) as usize;
            let matching = if let Some(vector) = prefetched.next() {
                vector
            } else {
                let lane_start = metrics.as_ref().map(|_| Instant::now());
                let pool =
                    pool.filter(|_| dense_previous_chunk && blocks - start > VECTOR_BLOCKS as u64);
                let matching = if let Some(pool) = pool {
                    let remaining = (blocks - start).div_ceil(VECTOR_BLOCKS as u64);
                    let window = remaining.min(VECTOR_PREFETCH_TASKS as u64) as usize;
                    let vectors: Vec<_> = pool.install(|| {
                        (0..window)
                            .into_par_iter()
                            .map(|offset| {
                                let start = start + (offset * VECTOR_BLOCKS) as u64;
                                let count = (blocks - start).min(VECTOR_BLOCKS as u64) as usize;
                                let mut key = lane_key.clone();
                                set_block_key(&mut key, self.scope.len(), start);
                                matching_blocks(vectors, &mut key, count, filter_bits, self.stop)
                            })
                            .collect()
                    });
                    if let Some(metrics) = &mut metrics {
                        metrics.lane_windows += 1;
                    }
                    prefetched = vectors.into_iter();
                    prefetched.next().expect("non-empty vector window")
                } else {
                    set_block_key(&mut lane_key, self.scope.len(), start);
                    matching_blocks(vectors, &mut lane_key, count, filter_bits, self.stop)
                };
                if let Some((metrics, started)) = metrics.as_mut().zip(lane_start) {
                    metrics.lanes += started.elapsed();
                }
                matching
            };
            if let Some(metrics) = &mut metrics {
                metrics.chunks += 1;
                metrics.fallback = matching.is_err();
            }
            let Ok(matching) = matching else {
                // No rows from this chunk have reached the visitor.
                return Ok(Some(start));
            };
            let candidates = if pool.is_some() || metrics.is_some() {
                matching.iter().map(|word| word.count_ones()).sum::<u32>() as usize
            } else {
                0
            };
            dense_previous_chunk = candidates >= VECTOR_PREFETCH_BLOCKS;
            let pool = pool.filter(|_| dense_previous_chunk);
            let row_start = metrics.as_ref().map(|_| Instant::now());
            let scanned = self.chunk(start, &matching, &mut row_key, pool, &mut |path| {
                if let Some(metrics) = &mut metrics {
                    let now = Instant::now();
                    metrics.first_candidate.get_or_insert(now - metrics.started);
                    let keep_going = visit(path);
                    metrics.visitor += now.elapsed();
                    keep_going
                } else {
                    visit(path)
                }
            });
            if let Some((metrics, started)) = metrics.as_mut().zip(row_start) {
                metrics.rows += started.elapsed();
                metrics.candidates += candidates;
                metrics.parallel_chunks += usize::from(pool.is_some());
            }
            if !scanned? {
                break;
            }
            start += count as u64;
        }
        Ok(None)
    }

    fn chunk(
        &self,
        start: u64,
        matching: &[u64],
        row_key: &mut [u8],
        pool: Option<&rayon::ThreadPool>,
        visit: &mut impl FnMut(PathBuf) -> bool,
    ) -> Result<bool> {
        let mut offsets = vector_members(matching);
        // Deliver the first candidate block directly, before scheduling more
        // reads. This also lets an early stop avoid launching any workers.
        for offset in offsets.by_ref() {
            if (self.stop)() {
                return Ok(false);
            }
            set_block_key(row_key, self.scope.len(), start + u64::from(offset));
            if !self.scan(row_key, self.stop, visit)? {
                return Ok(false);
            }
            if pool.is_some() {
                break;
            }
        }
        let Some(pool) = pool else {
            return Ok(true);
        };
        let mut batch = [0; VECTOR_PREFETCH_BLOCKS];
        while !(self.stop)() {
            let count = batch
                .iter_mut()
                .zip(offsets.by_ref())
                .fold(0, |n, (slot, offset)| {
                    *slot = offset;
                    n + 1
                });
            if count == 0 {
                return Ok(true);
            }
            if !self.prefetch(pool, start, &batch[..count], visit)? {
                return Ok(false);
            }
        }
        Ok(false)
    }

    fn scan(
        &self,
        key: &[u8],
        stop: &impl Fn() -> bool,
        visit: &mut impl FnMut(PathBuf) -> bool,
    ) -> Result<bool> {
        let value = self.rows.get(key).map_err(message)?.ok_or_else(invalid)?;
        scan_block(value.value(), self.target, self.literal, stop, visit)
    }

    fn prefetch(
        &self,
        pool: &rayon::ThreadPool,
        start: u64,
        offsets: &[u32],
        visit: &mut impl FnMut(PathBuf) -> bool,
    ) -> Result<bool> {
        let tasks = pool.current_num_threads().min(VECTOR_PREFETCH_TASKS);
        let abandoned = AtomicBool::new(false);
        pool.in_place_scope(|scope| {
            let mut pending = Vec::with_capacity(tasks);
            for offsets in offsets.chunks(offsets.len().div_ceil(tasks)) {
                let (send, receive) = flume::bounded(offsets.len());
                let abandoned = &abandoned;
                scope.spawn(move |_| {
                    // The consumer checks the request before each delivery.
                    // Workers poll it per block and use a local stop flag
                    // inside the decoder to avoid locking the live job per row.
                    let stop = || abandoned.load(Ordering::Relaxed);
                    let mut key = block_key(self.scope, start);
                    for &offset in offsets {
                        if stop() || (self.stop)() {
                            break;
                        }
                        set_block_key(&mut key, self.scope.len(), start + u64::from(offset));
                        let mut paths = Vec::new();
                        let result = self.scan(&key, &stop, &mut |path| {
                            paths.push(path);
                            true
                        });
                        let complete = matches!(result, Ok(true));
                        if send.send((paths, result)).is_err() || !complete {
                            break;
                        }
                    }
                });
                pending.push(receive);
            }
            let result = (|| {
                for receive in pending {
                    for (paths, result) in receive {
                        for path in paths {
                            if (self.stop)() || !visit(path) {
                                return Ok(false);
                            }
                        }
                        if !result? {
                            return Ok(false);
                        }
                    }
                }
                Ok(!(self.stop)())
            })();
            abandoned.store(true, Ordering::Relaxed);
            result
        })
    }
}

struct VectorMetrics {
    started: Instant,
    lanes: Duration,
    rows: Duration,
    visitor: Duration,
    first_candidate: Option<Duration>,
    chunks: usize,
    candidates: usize,
    lane_windows: usize,
    parallel_chunks: usize,
    fallback: bool,
}

impl VectorMetrics {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            lanes: Duration::ZERO,
            rows: Duration::ZERO,
            visitor: Duration::ZERO,
            first_candidate: None,
            chunks: 0,
            candidates: 0,
            lane_windows: 0,
            parallel_chunks: 0,
            fallback: false,
        }
    }
}

impl Drop for VectorMetrics {
    fn drop(&mut self) {
        let ms = |duration: Duration| duration.as_secs_f64() * 1_000.0;
        eprintln!(
            "altove_perf search_filter_vectors_query {:.3} {:.3} {:.3} {:.3} {:.3} {} {} {} {} {}",
            ms(self.started.elapsed()),
            ms(self.lanes),
            ms(self.rows),
            ms(self.visitor),
            self.first_candidate.map_or(-1.0, ms),
            self.chunks,
            self.candidates,
            self.lane_windows,
            self.parallel_chunks,
            u8::from(self.fallback),
        );
    }
}

fn matching_blocks(
    vectors: &ReadOnlyTable<&'static [u8], &'static [u8]>,
    key: &mut [u8],
    blocks: usize,
    bits: &[usize],
    stop: &impl Fn() -> bool,
) -> Result<[u64; VECTOR_WORDS]> {
    let mut matching = [u64::MAX; VECTOR_WORDS];
    let lane_offset = key.len() - size_of::<u16>();
    for &lane in bits {
        if stop() {
            return Ok([0; VECTOR_WORDS]);
        }
        key[lane_offset..].copy_from_slice(&(lane as u16).to_be_bytes());
        let value = vectors.get(&*key).map_err(message)?.ok_or_else(invalid)?;
        let posting = decode_vector(value.value(), blocks)?;
        for (intersection, rows) in matching.iter_mut().zip(posting) {
            *intersection &= rows;
        }
        if matching.iter().all(|&word| word == 0) {
            break;
        }
    }
    Ok(matching)
}

fn folded_path_text(path: &Path, target: Target) -> String {
    if target == Target::Path {
        let text = path.to_string_lossy();
        if cfg!(windows) && text.contains('/') {
            return name_index::folded(&text.replace('/', "\\"));
        }
        name_index::folded(&text)
    } else {
        name_index::folded(&path.file_name().unwrap_or_default().to_string_lossy())
    }
}

#[derive(Clone, Copy)]
struct PackedPathPrefix {
    units: usize,
    folded: usize,
}

#[derive(Default)]
struct PackedPathBuffers {
    units: Vec<u16>,
    folded_name: String,
    folded_path: String,
}

impl PackedPathBuffers {
    fn prepare_parent(&mut self, root: &Path, parent: &Path) -> Option<PackedPathPrefix> {
        // Packed ordinary names are appended directly to this prepared parent.
        // Strip the scope from a real lexical path to retain exact separators.
        let mut probe = parent.as_os_str().to_owned();
        probe.push("x");
        let probe = Path::new(&probe).strip_prefix(root).ok()?;
        if !relative(probe) || probe.file_name()? != OsStr::new("x") {
            return None;
        }
        self.units.clear();
        append_units(&mut self.units, probe.as_os_str());
        if self.units.pop() != Some(u16::from(b'x'))
            || self.units.len() >= MAX_PATH_UNITS
            || self.units.contains(&0)
        {
            return None;
        }

        self.folded_path.clear();
        let text = probe.to_string_lossy();
        let prefix = text.strip_suffix('x')?;
        if cfg!(windows) && prefix.contains('/') {
            for (index, part) in prefix.split('/').enumerate() {
                if index != 0 {
                    self.folded_path.push('\\');
                }
                append_folded(&mut self.folded_path, part);
            }
        } else {
            append_folded(&mut self.folded_path, prefix);
        }
        Some(PackedPathPrefix {
            units: self.units.len(),
            folded: self.folded_path.len(),
        })
    }

    fn append_name(&mut self, prefix: PackedPathPrefix, name: &OsStr) -> bool {
        let mut parts = Path::new(name).components();
        if !matches!(parts.next(), Some(Component::Normal(part)) if part == name)
            || parts.next().is_some()
        {
            return false;
        }
        self.units.truncate(prefix.units);
        append_units(&mut self.units, name);
        if self.units.len() > MAX_PATH_UNITS || self.units[prefix.units..].contains(&0) {
            return false;
        }

        self.folded_name.clear();
        append_folded(&mut self.folded_name, &name.to_string_lossy());
        self.folded_path.truncate(prefix.folded);
        self.folded_path.push_str(&self.folded_name);
        true
    }
}

fn append_units(units: &mut Vec<u16>, text: &OsStr) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        units.extend(text.encode_wide());
    }
    #[cfg(not(windows))]
    units.extend(text.to_string_lossy().encode_utf16());
}

fn append_folded(folded: &mut String, text: &str) {
    if text.is_ascii() {
        let start = folded.len();
        folded.push_str(text);
        folded[start..].make_ascii_lowercase();
    } else {
        folded.extend(text.chars().flat_map(char::to_lowercase));
    }
}

fn gram(bytes: &[u8]) -> u32 {
    let mut value = 0u32;
    for &byte in bytes {
        value = (value << 8) | u32::from(byte);
    }
    value | ((bytes.len() as u32) << 24)
}

fn bit_positions(gram: u32) -> [usize; 2] {
    let hash = (gram ^ (gram >> 15)).wrapping_mul(0x85eb_ca6b);
    let hash = (hash ^ (hash >> 13)).wrapping_mul(0xc2b2_ae35);
    let mask = FILTER_BYTES * 8 - 1;
    [hash as usize & mask, (hash >> 13) as usize & mask]
}

#[cfg(test)]
fn has_gram(bits: &[u8], gram: u32) -> bool {
    bit_positions(gram)
        .into_iter()
        .all(|bit| bits[bit / 8] & (1 << (bit % 8)) != 0)
}

fn insert_grams(bits: &mut [u8], previous: &mut String, text: &str) {
    // Neighboring paths usually share the whole parent name, and its grams
    // are already set. Start just before the shared prefix for boundary grams.
    let prefix = previous
        .as_bytes()
        .iter()
        .zip(text.as_bytes())
        .take_while(|(left, right)| left == right)
        .count();
    for width in 1..=3 {
        for window in text.as_bytes()[prefix.saturating_sub(width - 1)..].windows(width) {
            for bit in bit_positions(gram(window)) {
                bits[bit / 8] |= 1 << (bit % 8);
            }
        }
    }
    let mut shared = prefix;
    while !text.is_char_boundary(shared) || !previous.is_char_boundary(shared) {
        shared -= 1;
    }
    previous.truncate(shared);
    previous.push_str(&text[shared..]);
}

struct Block {
    data: Vec<u8>,
    filters: [u8; FILTER_BYTES * 2],
    previous: Vec<u16>,
    folded_name: String,
    folded_path: String,
    rows: usize,
}

impl Block {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            filters: [0; FILTER_BYTES * 2],
            previous: Vec::new(),
            folded_name: String::new(),
            folded_path: String::new(),
            rows: 0,
        }
    }

    fn reset(&mut self) {
        self.data.clear();
        self.filters.fill(0);
        self.previous.clear();
        self.folded_name.clear();
        self.folded_path.clear();
        self.rows = 0;
    }

    fn push(&mut self, path: &Path, units: &[u16]) {
        self.push_folded(
            units,
            &folded_path_text(path, Target::Name),
            &folded_path_text(path, Target::Path),
        );
    }

    fn push_folded(&mut self, units: &[u16], name: &str, path: &str) {
        let prefix = self
            .previous
            .iter()
            .zip(units)
            .take_while(|(left, right)| left == right)
            .count();
        let suffix = &units[prefix..];
        self.data.extend((prefix as u16).to_le_bytes());
        self.data.extend((suffix.len() as u16).to_le_bytes());
        self.data
            .extend(suffix.iter().copied().flat_map(u16::to_le_bytes));
        self.previous.truncate(prefix);
        self.previous.extend_from_slice(suffix);
        self.rows += 1;
        insert_grams(
            &mut self.filters[..FILTER_BYTES],
            &mut self.folded_name,
            name,
        );
        insert_grams(
            &mut self.filters[FILTER_BYTES..],
            &mut self.folded_path,
            path,
        );
    }
}

struct Decoder<'a> {
    input: &'a [u8],
    previous: Vec<u16>,
    rows: usize,
}

impl<'a> Decoder<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            previous: Vec::new(),
            rows: 0,
        }
    }

    fn next(&mut self) -> Result<Option<PathBuf>> {
        if self.input.is_empty() {
            return Ok(None);
        }
        let (&[prefix_lo, prefix_hi, suffix_lo, suffix_hi], rest) =
            self.input.split_first_chunk::<4>().ok_or_else(invalid)?;
        let prefix = usize::from(u16::from_le_bytes([prefix_lo, prefix_hi]));
        let suffix = usize::from(u16::from_le_bytes([suffix_lo, suffix_hi]));
        if self.rows >= BLOCK_ROWS
            || prefix > self.previous.len()
            || prefix + suffix > MAX_PATH_UNITS
        {
            return Err(invalid());
        }
        let (units, remaining) = rest.split_at_checked(suffix * 2).ok_or_else(invalid)?;
        self.previous.truncate(prefix);
        self.previous.extend(
            units
                .chunks_exact(2)
                .map(|unit| u16::from_le_bytes([unit[0], unit[1]])),
        );
        if self.previous.contains(&0) {
            return Err(invalid());
        }
        let path = from_units(&self.previous);
        if !relative(&path) {
            return Err(invalid());
        }
        self.input = remaining;
        self.rows += 1;
        Ok(Some(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        browser::EntryKind,
        search::{
            local_directory::{DirectoryName, DirectoryRow},
            rows::ListingBuilder,
        },
    };

    #[test]
    fn mft_hints_merge_both_directions_without_replacing_the_catalogue() {
        let db = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .unwrap();
        let scope = b"\0\0\x01scope\0".as_slice();
        let first = Path::new("folder").join("日本語.txt");
        let second = Path::new("folder").join("other.txt");
        let root = Path::new("root");
        let write = db.begin_write().unwrap();
        assert!(merge_mft_hint(&write, scope, &first).unwrap());
        commit(write).unwrap();
        let mut candidates = Vec::new();
        assert!(
            !query(
                &db,
                scope,
                Target::Name,
                "日本語",
                || false,
                |path| {
                    candidates.push(path);
                    true
                },
                None,
            )
            .unwrap()
        );
        assert_eq!(candidates, [first.clone()]);
        assert!(
            manifest(&db.begin_read().unwrap(), scope)
                .unwrap()
                .is_none()
        );

        let write = db.begin_write().unwrap();
        remove_scope_blocks(&write, scope).unwrap();
        let mut build = Build {
            transaction: write,
            root: root.to_owned(),
            scope: scope.to_vec(),
            epoch: revision(),
            block: Block::new(),
            packed_path: PackedPathBuffers::default(),
            bytes: 0,
            catalogue_bytes: 0,
            rows: 0,
            blocks: 0,
            had_preview: false,
            started: None,
        };
        build
            .push(&[Entry::new(
                root.join("normal.txt"),
                "normal.txt".into(),
                EntryKind::File,
            )])
            .unwrap();
        assert!(
            build
                .save_catalogue(b"checkpoint", [b"page".to_vec()])
                .unwrap()
        );
        build.bytes += build.catalogue_bytes;
        let complete = build
            .write_manifest(CATALOGUE_VALID | UPDATED_FORMAT)
            .unwrap();
        commit(build.transaction).unwrap();
        assert_eq!(
            read_mft_hints(&db.begin_read().unwrap(), scope).unwrap(),
            [first.clone()]
        );

        let write = db.begin_write().unwrap();
        assert!(merge_mft_hint(&write, scope, &second).unwrap());
        assert!(merge_mft_hint(&write, scope, &first).unwrap());
        assert!(!merge_mft_hint(&write, scope, &first).unwrap());
        commit(write).unwrap();
        assert_eq!(
            read_mft_hints(&db.begin_read().unwrap(), scope).unwrap(),
            [first, second]
        );
        assert_eq!(
            manifest(&db.begin_read().unwrap(), scope).unwrap(),
            Some(complete)
        );
        assert_eq!(
            read_catalogue(
                &db,
                scope,
                usize::MAX,
                || false,
                |header, pages| {
                    assert_eq!(header, b"checkpoint");
                    pages.decode(|page| Some(page.to_vec()), None)
                }
            )
            .unwrap()
            .unwrap(),
            [b"page".to_vec()]
        );
        let mut ordinary = Vec::new();
        assert!(
            query(
                &db,
                scope,
                Target::Name,
                "normal",
                || false,
                |path| {
                    ordinary.push(path);
                    true
                },
                None
            )
            .unwrap()
        );
        assert_eq!(ordinary, [PathBuf::from("normal.txt")]);

        let write = db.begin_write().unwrap();
        let overlay_bytes = {
            let hints = write.open_table(MFT_HINTS).unwrap();
            (scope.len() + hints.get(scope).unwrap().unwrap().value().len()) as u64
        };
        trim_mft_hints(&write, scope, complete.1 + overlay_bytes).unwrap();
        assert!(
            write
                .open_table(MFT_HINTS)
                .unwrap()
                .get(scope)
                .unwrap()
                .is_some()
        );
        trim_mft_hints(&write, scope, complete.1 + overlay_bytes - 1).unwrap();
        commit(write).unwrap();
        assert!(
            read_mft_hints(&db.begin_read().unwrap(), scope)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            manifest(&db.begin_read().unwrap(), scope).unwrap(),
            Some(complete)
        );

        let write = db.begin_write().unwrap();
        assert!(merge_mft_hint(&write, scope, Path::new("before-clear")).unwrap());
        clear_tables(&write).unwrap();
        commit(write).unwrap();
        assert!(
            read_mft_hints(&db.begin_read().unwrap(), scope)
                .unwrap()
                .is_empty()
        );
        assert!(
            manifest(&db.begin_read().unwrap(), scope)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn mft_hints_keep_only_the_most_recent_bounded_rows() {
        let db = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .unwrap();
        let scope = b"bounded\0".as_slice();
        let write = db.begin_write().unwrap();
        let paths: Vec<_> = (0..=BLOCK_ROWS)
            .map(|row| Path::new("folder").join(format!("{row}.txt")))
            .collect();
        for path in &paths {
            assert!(merge_mft_hint(&write, scope, path).unwrap());
        }
        commit(write).unwrap();
        assert!(
            read_mft_hints(&db.begin_read().unwrap(), scope)
                .unwrap()
                .iter()
                .eq(paths[1..].iter().rev())
        );
    }

    #[test]
    fn packed_disk_rows_match_eager_wire_and_bloom_across_blocks() {
        #[cfg(windows)]
        let root = Path::new(r"C:\encode-root");
        #[cfg(not(windows))]
        let root = Path::new("/encode-root");
        let nested = root.join("MiXeD//資料");
        let mut children = (0..=BLOCK_ROWS)
            .map(|number| format!("File-{number:03}.txt").into())
            .collect::<Vec<std::ffi::OsString>>();
        children.extend(["Å.txt".into(), "Ä.txt".into(), "İ.txt".into()]);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;

            children.push(std::ffi::OsString::from_wide(&[0xd800, 0x41, 0x2e, 0x78]));
        }
        let make_listing = |parent: &Path, names: &[std::ffi::OsString]| {
            let mut listing = ListingBuilder::new(parent);
            for name in names {
                listing
                    .push(DirectoryRow {
                        name: DirectoryName::Os(name),
                        kind: EntryKind::File,
                        metadata: Default::default(),
                        file_id: None,
                    })
                    .unwrap();
            }
            listing.finish()
        };
        let listings = [
            make_listing(root, &["Root.TXT".into()]),
            make_listing(&nested, &children),
        ];
        let db = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .unwrap();
        for (compact, scope) in [
            (false, b"eager\0".as_slice()),
            (true, b"packed\0".as_slice()),
        ] {
            let mut build = Build {
                transaction: db.begin_write().unwrap(),
                root: root.to_owned(),
                scope: scope.to_vec(),
                epoch: revision(),
                block: Block::new(),
                packed_path: PackedPathBuffers::default(),
                bytes: 0,
                catalogue_bytes: 0,
                rows: 0,
                blocks: 0,
                had_preview: false,
                started: None,
            };
            for listing in &listings {
                if compact {
                    let first = listing.get(0).unwrap();
                    let mut scratch = PackedPathBuffers::default();
                    let prefix = scratch
                        .prepare_parent(root, first.compact_parent().unwrap())
                        .unwrap();
                    assert!(scratch.append_name(prefix, first.name()));
                    assert!(scratch.units == path_units(first.path().strip_prefix(root).unwrap()));
                    build.push_rows(listing.iter()).unwrap();
                } else {
                    let entries: Vec<_> = listing.iter().map(RowRef::to_entry).collect();
                    build.push(&entries).unwrap();
                }
            }
            build.flush().unwrap();
            assert_eq!(build.blocks, 2);
            assert_eq!(build.rows, (children.len() + 1) as u64);
            build.transaction.commit().unwrap();
        }
        let transaction = db.begin_read().unwrap();
        for definition in [ROWS, FILTERS] {
            let table = transaction.open_table(definition).unwrap();
            for index in 0..2 {
                let dense = block_key(b"eager\0", index);
                let packed = block_key(b"packed\0", index);
                assert_eq!(
                    table.get(dense.as_slice()).unwrap().unwrap().value(),
                    table.get(packed.as_slice()).unwrap().unwrap().value(),
                );
            }
        }
    }

    #[test]
    fn compressed_blocks_round_trip_and_retain_name_and_path_grams() {
        let paths = [
            Path::new("Folder").join("chapter 東京.txt"),
            Path::new("Folder").join("chapter 東雲.txt"),
            Path::new("Folder2").join("Report.txt"),
        ];
        let mut block = Block::new();
        for path in &paths {
            block.push(path, &path_units(path));
        }
        let mut records = Decoder::new(&block.data);
        for path in paths {
            assert_eq!(records.next().unwrap(), Some(path.clone()));
            for (filter, target) in [(0, Target::Name), (FILTER_BYTES, Target::Path)] {
                let text = folded_path_text(&path, target);
                for width in 1..=3 {
                    assert!(text.as_bytes().windows(width).map(gram).all(|gram| {
                        has_gram(&block.filters[filter..filter + FILTER_BYTES], gram)
                    }));
                }
            }
        }
        assert!(records.next().unwrap().is_none());
        assert!(Decoder::new(&[1, 0, 0, 0]).next().is_err());
        assert!(Decoder::new(&[0, 0, 1, 0, 0]).next().is_err());

        let invalid_parent = Path::new("..").join("out.txt");
        block.reset();
        block.push(&invalid_parent, &path_units(&invalid_parent));
        assert!(Decoder::new(&block.data).next().is_err());
    }

    #[test]
    fn transposed_vectors_preserve_empty_sparse_dense_and_full_lanes() {
        let blocks = 1_025_usize;
        let mut lanes = vec![[0; VECTOR_WORDS]; FILTER_LANES];
        let mut filter = [0; FILTER_BYTES * 2];
        for block in 0..blocks {
            filter[0] = 1 | (u8::from(block.is_multiple_of(2)) * 2);
            filter[2 * FILTER_BYTES - 1] = u8::from(matches!(block, 0 | 64 | 1_024)) * 128;
            transpose_filter(&mut lanes, block, &filter).unwrap();
        }
        let mut encoded = Vec::new();
        for (lane, kind) in [(0, 1), (1, 3), (2, 0), (FILTER_LANES - 1, 2)] {
            encode_vector(&lanes[lane], blocks, &mut encoded).unwrap();
            assert_eq!(encoded[0], kind);
            assert_eq!(decode_vector(&encoded, blocks).unwrap(), lanes[lane]);
            encoded[0] ^= 1;
            assert!(decode_vector(&encoded, blocks).is_err());
        }
        assert_eq!(
            vector_members(&lanes[FILTER_LANES - 1]).collect::<Vec<_>>(),
            [0, 64, 1_024]
        );
    }

    #[test]
    fn disk_budget_keeps_an_exact_fit_and_evicts_the_oldest_scope_on_overflow() {
        let file =
            std::env::temp_dir().join(format!("altove-disk-budget-{}.redb", std::process::id()));
        let db = Database::create(&file).unwrap();
        let recent = b"recent\0";
        let old = b"old\0";
        let write = db.begin_write().unwrap();
        {
            let mut scopes = write.open_table(SCOPES).unwrap();
            scopes.insert(old.as_slice(), (1, 500, 1, 1, 0, 1)).unwrap();
            scopes
                .insert(recent.as_slice(), (2, 1_000, 1, 1, 0, 2))
                .unwrap();
        }
        trim(&write, recent, 1_500).unwrap();
        assert!(
            write
                .open_table(SCOPES)
                .unwrap()
                .get(old.as_slice())
                .unwrap()
                .is_some()
        );
        trim(&write, recent, 1_499).unwrap();
        assert!(
            write
                .open_table(SCOPES)
                .unwrap()
                .get(old.as_slice())
                .unwrap()
                .is_none()
        );
        assert!(
            write
                .open_table(SCOPES)
                .unwrap()
                .get(recent.as_slice())
                .unwrap()
                .is_some()
        );
        write.commit().unwrap();
        drop(db);
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn query_uses_committed_scope_and_checks_the_literal_before_callback() {
        let folder = std::env::temp_dir().join(format!("altove-disk-index-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("names-v2.redb");
        let db = Database::create(&file).unwrap();
        let scope = key(&folder, ListingOptions::default()).unwrap();
        let new_build = || {
            let transaction = db.begin_write().unwrap();
            remove_scope_blocks(&transaction, &scope).unwrap();
            Build {
                transaction,
                root: folder.clone(),
                scope: scope.clone(),
                epoch: EPOCH.load(Ordering::Acquire),
                block: Block::new(),
                packed_path: PackedPathBuffers::default(),
                bytes: 0,
                catalogue_bytes: 0,
                rows: 0,
                blocks: 0,
                had_preview: false,
                started: None,
            }
        };
        let entry = |parent: &str, name: &str| {
            Entry::new(folder.join(parent).join(name), name.into(), EntryKind::File)
        };
        let report = entry("Folder", "REPORT.txt");
        let mut initial = new_build();
        initial
            .push(&[
                report.clone(),
                entry("Other", "archive.txt"),
                entry("Folder", "port.rs"),
            ])
            .unwrap();
        initial.finish(true).unwrap();

        let mut pending = new_build();
        pending.push(&[entry("New", "summaries.txt")]).unwrap();
        pending.flush().unwrap();
        let mut hits = Vec::new();
        let found = query(
            &db,
            &scope,
            Target::Name,
            "RePoRt",
            || false,
            |path| {
                hits.push(path);
                true
            },
            None,
        )
        .unwrap();
        assert!(found);
        assert_eq!(hits, [Path::new("Folder").join("REPORT.txt")]);
        drop(pending);

        let mut count = 0;
        query(
            &db,
            &scope,
            Target::Path,
            &format!("Folder{}", std::path::MAIN_SEPARATOR),
            || false,
            |_| {
                count += 1;
                false
            },
            None,
        )
        .unwrap();
        assert_eq!(count, 1);
        assert!(
            query(
                &db,
                &scope,
                Target::Name,
                "",
                || true,
                |_| panic!("stopped query delivered rows"),
                None,
            )
            .unwrap()
        );
        assert!(
            !query(
                &db,
                &[0],
                Target::Name,
                "",
                || false,
                |_| panic!("unknown scope delivered rows"),
                None,
            )
            .unwrap()
        );
        drop(db);
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&folder).unwrap();
    }

    #[test]
    fn indexed_vectors_and_corrupt_vector_fallback_keep_block_order() {
        let folder =
            std::env::temp_dir().join(format!("altove-vector-query-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("names-v2.redb");
        let db = Database::create(&file).unwrap();
        let scope = key(&folder, ListingOptions::default()).unwrap();
        let transaction = db.begin_write().unwrap();
        let mut build = Build {
            transaction,
            root: folder.clone(),
            scope: scope.clone(),
            epoch: revision(),
            block: Block::new(),
            packed_path: PackedPathBuffers::default(),
            bytes: 0,
            catalogue_bytes: 0,
            rows: 0,
            blocks: 0,
            had_preview: false,
            started: None,
        };
        let mut paths = vec![
            "東京-a.txt".to_owned(),
            "unrelated".into(),
            "東京-b.txt".into(),
        ];
        paths.extend((3..VECTOR_PREFETCH_BLOCKS + 4).map(|index| format!("東京-{index}.txt")));
        for name in &paths {
            build
                .push(&[Entry::new(folder.join(name), name.into(), EntryKind::File)])
                .unwrap();
            build.flush().unwrap();
        }
        assert!(build.build_vectors().unwrap() > 0);
        build.finish(false).unwrap();
        let transaction = db.begin_write().unwrap();
        {
            let mut scopes = transaction.open_table(SCOPES).unwrap();
            let mut snapshot = scopes.get(scope.as_slice()).unwrap().unwrap().value();
            snapshot.4 |= FILTER_VECTORS_VALID;
            scopes.insert(scope.as_slice(), snapshot).unwrap();
        }
        transaction.commit().unwrap();

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let read = |target: Target, literal: &str, pool: Option<&rayon::ThreadPool>| {
            let mut found = Vec::new();
            assert!(
                query(
                    &db,
                    &scope,
                    target,
                    literal,
                    || false,
                    |path| {
                        found.push(path);
                        true
                    },
                    pool,
                )
                .unwrap()
            );
            found
        };
        let expected: Vec<_> = paths
            .iter()
            .filter(|name| name.contains("東京"))
            .map(PathBuf::from)
            .collect();
        for pool in [None, Some(&pool)] {
            assert_eq!(read(Target::Name, "東京", pool), expected);
            assert_eq!(read(Target::Path, "東京", pool), expected);
        }
        assert_eq!(
            read(Target::Name, "a", Some(&pool)),
            [PathBuf::from(&paths[0]), PathBuf::from(&paths[1])]
        );
        assert_eq!(
            read(Target::Name, "", Some(&pool)),
            paths.iter().map(PathBuf::from).collect::<Vec<_>>()
        );

        for limit in [1, VECTOR_PREFETCH_BLOCKS + 1] {
            let cancelled = AtomicBool::new(false);
            let mut found = Vec::new();
            assert!(
                query(
                    &db,
                    &scope,
                    Target::Name,
                    "東京",
                    || cancelled.load(Ordering::Relaxed),
                    |path| {
                        found.push(path);
                        if found.len() == limit {
                            cancelled.store(true, Ordering::Relaxed);
                        }
                        true
                    },
                    Some(&pool),
                )
                .unwrap()
            );
            assert_eq!(found, expected[..limit]);
        }

        let first = "東京"
            .as_bytes()
            .windows(3)
            .flat_map(|window| bit_positions(gram(window)))
            .min()
            .unwrap();
        let mut key = block_key(&scope, 0);
        key.extend_from_slice(&(first as u16).to_be_bytes());
        let transaction = db.begin_write().unwrap();
        {
            transaction
                .open_table(FILTER_VECTORS)
                .unwrap()
                .insert(key.as_slice(), [0_u8].as_slice())
                .unwrap();
        }
        transaction.commit().unwrap();
        assert_eq!(read(Target::Name, "東京", Some(&pool)), expected);
        drop(db);
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&folder).unwrap();
    }

    #[test]
    fn parallel_vector_chunk_lookahead_resumes_fallback_at_invalid_chunk() {
        let folder = std::env::temp_dir().join(format!(
            "altove-vector-chunk-lookahead-{}",
            std::process::id()
        ));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("names-v2.redb");
        let db = Database::create(&file).unwrap();
        let scope = key(&folder, ListingOptions::default()).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let transaction = db.begin_write().unwrap();
        let mut paths: Vec<_> = (0..VECTOR_PREFETCH_BLOCKS - 1)
            .map(|index| PathBuf::from(format!("qz-first-{index}")))
            .collect();
        paths.extend(["q-first-extra", "qz-second", "qz-last"].map(PathBuf::from));
        {
            let mut rows = transaction.open_table(ROWS).unwrap();
            let mut vectors = transaction.open_table(FILTER_VECTORS).unwrap();
            let mut filters = transaction.open_table(FILTERS).unwrap();
            let last = (2 * VECTOR_BLOCKS) as u64;
            transaction
                .open_table(SCOPES)
                .unwrap()
                .insert(
                    scope.as_slice(),
                    (0, 0, paths.len() as u64, last + 1, FILTER_VECTORS_VALID, 0),
                )
                .unwrap();
            let mut posting = [0; VECTOR_WORDS];
            let mut encoded = Vec::new();
            for (index, path) in paths.iter().enumerate() {
                let mut block = Block::new();
                block.push(path, &path_units(path));
                let block_id = match index {
                    VECTOR_PREFETCH_BLOCKS => VECTOR_BLOCKS as u64,
                    index if index < VECTOR_PREFETCH_BLOCKS => index as u64,
                    _ => last,
                };
                let key = block_key(&scope, block_id);
                rows.insert(key.as_slice(), block.data.as_slice()).unwrap();
                if block_id == last {
                    // Simulate a missing or corrupt final vector chunk. Only
                    // the final block is present in the legacy filter table.
                    filters
                        .insert(key.as_slice(), block.filters.as_slice())
                        .unwrap();
                }
            }
            for (literal, first_count) in [
                (b"q", VECTOR_PREFETCH_BLOCKS),
                (b"z", VECTOR_PREFETCH_BLOCKS - 1),
            ] {
                for (start, count) in [(0, first_count), (VECTOR_BLOCKS as u64, 1)] {
                    posting[0] = (1 << count) - 1;
                    encode_vector(&posting, VECTOR_BLOCKS, &mut encoded).unwrap();
                    for lane in bit_positions(gram(literal)) {
                        let mut key = block_key(&scope, start);
                        key.extend_from_slice(&(lane as u16).to_be_bytes());
                        vectors.insert(key.as_slice(), encoded.as_slice()).unwrap();
                    }
                }
            }
        }
        transaction.commit().unwrap();
        for (literal, first_count, expect_lookahead) in [
            ("q", VECTOR_PREFETCH_BLOCKS, true),
            ("z", VECTOR_PREFETCH_BLOCKS - 1, false),
        ] {
            let delivered = AtomicU32::new(0);
            let lookahead = AtomicBool::new(false);
            let mut hits = Vec::new();
            assert!(
                query(
                    &db,
                    &scope,
                    Target::Name,
                    literal,
                    || {
                        if delivered.load(Ordering::Relaxed) == first_count as u32
                            && pool.current_thread_index().is_some()
                        {
                            lookahead.store(true, Ordering::Relaxed);
                        }
                        false
                    },
                    |path| {
                        hits.push(path);
                        delivered.fetch_add(1, Ordering::Relaxed);
                        true
                    },
                    Some(&pool),
                )
                .unwrap()
            );
            let expected: Vec<_> = paths
                .iter()
                .filter(|path| path.to_string_lossy().contains(literal))
                .cloned()
                .collect();
            assert_eq!(hits, expected);
            assert_eq!(lookahead.load(Ordering::Relaxed), expect_lookahead);
        }
        drop(db);
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&folder).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn checkpoint_pages_are_atomic_and_bounded_and_old_manifest_disables_them() {
        let folder =
            std::env::temp_dir().join(format!("altove-catalogue-pages-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("names-v2.redb");
        let db = Database::create(&file).unwrap();
        let scope = key(&folder, ListingOptions::default()).unwrap();
        let new_build = || {
            let transaction = db.begin_write().unwrap();
            remove_scope_blocks(&transaction, &scope).unwrap();
            Build {
                transaction,
                root: folder.clone(),
                scope: scope.clone(),
                epoch: revision(),
                block: Block::new(),
                packed_path: PackedPathBuffers::default(),
                bytes: 0,
                catalogue_bytes: 0,
                rows: 0,
                blocks: 0,
                had_preview: false,
                started: None,
            }
        };
        let checkpoint = b"first";
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .build()
            .unwrap();
        let accept = |header: &[u8], pages: CataloguePages<'_>| {
            assert_eq!(header, checkpoint);
            pages.decode(|page| Some(page.to_vec()), Some(&pool))
        };
        let pages: Vec<_> = (0..25)
            .map(|page| vec![page; usize::from(page) + 1])
            .collect();
        let bytes = checkpoint.len()
            + pages.iter().map(Vec::len).sum::<usize>()
            + pages.len() * size_of::<Vec<u8>>();
        let mut build = new_build();
        build.blocks = MIN_VECTOR_BLOCKS - 1;
        assert!(!build.protect_preview_before_vectors());
        build.blocks = MIN_VECTOR_BLOCKS;
        assert!(build.protect_preview_before_vectors());
        build.blocks = 0;
        build
            .push(&[Entry::new(
                folder.join("earliest.txt"),
                "earliest.txt".into(),
                EntryKind::File,
            )])
            .unwrap();
        let mut build = build.publish_preview(&db, false).unwrap().unwrap();
        assert!(build.had_preview);
        let mut hits = Vec::new();
        query(
            &db,
            &scope,
            Target::Name,
            "earliest",
            || false,
            |path| {
                hits.push(path);
                true
            },
            None,
        )
        .unwrap();
        assert_eq!(hits, [PathBuf::from("earliest.txt")]);
        assert!(build.save_catalogue(checkpoint, pages.clone()).unwrap());
        assert!(
            read_catalogue(&db, &scope, bytes, || false, accept)
                .unwrap()
                .is_none()
        );
        build.finish(false).unwrap();

        assert!(
            read_catalogue(&db, &scope, bytes - 1, || false, accept)
                .unwrap()
                .is_none()
        );
        assert!(
            read_catalogue::<()>(
                &db,
                &scope,
                bytes,
                || true,
                |_, _| panic!("cancelled checkpoint read")
            )
            .unwrap()
            .is_none()
        );
        assert!(
            read_catalogue(
                &db,
                &scope,
                bytes,
                || false,
                |_, _| Ok::<Option<()>, _>(None)
            )
            .unwrap()
            .is_none()
        );
        let saved = read_catalogue(&db, &scope, bytes, || false, accept)
            .unwrap()
            .unwrap();
        assert_eq!(saved, pages);

        let overhead = checkpoint.len() + pages.len() * size_of::<Vec<u8>>();
        let guard = CATALOGUE_PAGE_LIMIT + scope.len() + size_of::<u64>() + 128;
        let mut streamed = Vec::new();
        let stream = read_catalogue(
            &db,
            &scope,
            overhead + 2 * guard,
            || false,
            |_, pages| {
                pages
                    .visit(
                        |page| Some(page.to_vec()),
                        |page| {
                            streamed.push(page);
                            true
                        },
                        Some(&pool),
                    )
                    .map(Some)
            },
        )
        .unwrap();
        assert_eq!(stream, Some(true));
        assert_eq!(streamed, pages);
        for limit in [overhead + guard - 1, overhead + guard] {
            let stream = read_catalogue(
                &db,
                &scope,
                limit,
                || false,
                |_, pages| pages.visit(|_| Some(()), |_| false, None).map(Some),
            )
            .unwrap();
            assert_eq!(stream, Some(false));
        }

        let cancelled = AtomicBool::new(false);
        let stopped = read_catalogue(
            &db,
            &scope,
            bytes,
            || cancelled.load(Ordering::Relaxed),
            |_, pages| {
                pages.decode(
                    |_| {
                        assert!(!cancelled.swap(true, Ordering::Relaxed));
                        Some(())
                    },
                    None,
                )
            },
        )
        .unwrap();
        assert!(cancelled.load(Ordering::Relaxed));
        assert!(stopped.is_none());

        let mut replacement = new_build();
        replacement.save_catalogue(b"cancelled", [vec![8]]).unwrap();
        drop(replacement);
        assert_eq!(
            read_catalogue(&db, &scope, bytes, || false, accept)
                .unwrap()
                .unwrap(),
            pages
        );

        let transaction = db.begin_write().unwrap();
        {
            let mut table = transaction.open_table(CATALOGUE_PAGES).unwrap();
            let key = block_key(&scope, 1);
            let mut record = table.get(key.as_slice()).unwrap().unwrap().value().to_vec();
            record[0] ^= 1;
            table.insert(key.as_slice(), record.as_slice()).unwrap();
        }
        transaction.commit().unwrap();
        assert!(read_catalogue(&db, &scope, bytes, || false, accept).is_err());
        assert!(
            read_catalogue(
                &db,
                &scope,
                overhead + guard,
                || false,
                |_, pages| pages.visit(|_| Some(()), |_| true, None).map(Some),
            )
            .is_err()
        );

        let transaction = db.begin_write().unwrap();
        {
            let mut scopes = transaction.open_table(SCOPES).unwrap();
            let mut snapshot = scopes.get(scope.as_slice()).unwrap().unwrap().value();
            snapshot.4 = 0;
            scopes.insert(scope.as_slice(), snapshot).unwrap();
        }
        transaction.commit().unwrap();
        assert!(
            read_catalogue(&db, &scope, bytes, || false, accept)
                .unwrap()
                .is_none()
        );
        let transaction = db.begin_write().unwrap();
        trim(&transaction, &[], budget()).unwrap();
        assert!(
            transaction
                .open_table(CATALOGUE_PAGES)
                .unwrap()
                .get(block_key(&scope, 0).as_slice())
                .unwrap()
                .is_none()
        );
        transaction.commit().unwrap();
        drop(db);
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&folder).unwrap();
    }
}

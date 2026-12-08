//! Persistent, untrusted name and relative path candidates.

use std::{
    collections::HashMap,
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use redb::{
    CompactionMode, Database, DatabaseError, ReadableDatabase, ReadableTable, StorageError,
    TableDefinition, TableError, WriteTransaction,
};

use super::{Target, catalogue, name_index};
use crate::browser::{Entry, ListingOptions};

const DEFAULT_MIB: u32 = 4_096;
const CACHE_MIB: usize = 32;
const MAX_SCOPES: usize = 8;
const BLOCK_ROWS: usize = 128;
const BLOCK_BYTES: usize = 256 * 1024;
const MAX_PATH_UNITS: usize = 32_767;
const FILTER_BYTES: usize = 1_024;
const MIB: u64 = 1_024 * 1_024;
const REFRESH_SECONDS: u64 = 12 * 60 * 60;

// Last use, logical bytes, rows, blocks, coverage (1 = partial), written at.
type Manifest = (u64, u64, u64, u64, u8, u64);
const SCOPES: TableDefinition<&[u8], Manifest> = TableDefinition::new("scopes_v2");
const ROWS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("rows_v2");
const FILTERS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("filters_v2");

static DATABASE: Mutex<Option<Arc<Database>>> = Mutex::new(None);
static POLICY: Mutex<()> = Mutex::new(());
static BUDGET_MIB: AtomicU32 = AtomicU32::new(DEFAULT_MIB);
static EPOCH: AtomicU64 = AtomicU64::new(1);
static CLEARING: AtomicBool = AtomicBool::new(false);
static RECENT: LazyLock<Mutex<HashMap<Vec<u8>, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

type Result<T> = std::result::Result<T, String>;

pub(super) fn enabled() -> bool {
    BUDGET_MIB.load(Ordering::Acquire) != 0 && !CLEARING.load(Ordering::Acquire)
}

pub(super) fn revision() -> u64 {
    EPOCH.load(Ordering::Acquire)
}

fn budget() -> u64 {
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
    transaction.commit().map_err(message)?;
    drop(db);
    compact_if_idle();
    Ok(())
}

fn database_path() -> Option<PathBuf> {
    Some(catalogue::cache_dir()?.join("names-v2.redb"))
}

fn database(create: bool) -> std::result::Result<Option<Arc<Database>>, DatabaseError> {
    let Some(path) = database_path() else {
        return Ok(None);
    };
    let mut stored = DATABASE.lock().unwrap();
    if let Some(db) = stored.as_ref() {
        return Ok(Some(db.clone()));
    }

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
    let db = Arc::new(db);
    *stored = Some(db.clone());
    Ok(Some(db))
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

pub(super) struct Build {
    transaction: WriteTransaction,
    root: PathBuf,
    scope: Vec<u8>,
    epoch: u64,
    block: Block,
    bytes: u64,
    rows: u64,
    blocks: u64,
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
        // This write transaction is a draft: active readers continue to see
        // the previous generation until its replacement commits as one unit.
        remove_scope_blocks(&transaction, &scope)?;
        Ok(Some(Self {
            transaction,
            root: root.to_owned(),
            scope,
            epoch,
            block: Block::new(),
            bytes: 0,
            rows: 0,
            blocks: 0,
        }))
    }

    pub(super) fn push(&mut self, entries: &[Entry]) -> Result<()> {
        self.check()?;
        for entry in entries {
            let Ok(path) = entry.path.strip_prefix(&self.root) else {
                continue;
            };
            if !relative(path) {
                continue;
            }
            let units = path_units(path);
            if units.len() > MAX_PATH_UNITS || units.contains(&0) {
                continue;
            }
            if self.block.rows == BLOCK_ROWS
                || self.block.data.len() + units.len() * 2 + 4 > BLOCK_BYTES
            {
                self.flush()?;
            }
            self.block.push(path, &units);
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        if !enabled() || EPOCH.load(Ordering::Acquire) != self.epoch {
            return Err("永続検索索引の保存が取り消されました".into());
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.check()?;
        if self.block.rows == 0 {
            return Ok(());
        }
        let mut key = self.scope.clone();
        key.extend(self.blocks.to_be_bytes());
        let bytes = self.bytes + (2 * key.len() + self.block.data.len() + FILTER_BYTES * 2) as u64;
        if bytes > budget() {
            return Err("永続検索索引の容量上限に達しました".into());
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

    pub(super) fn finish(mut self, partial: bool) -> Result<()> {
        self.flush()?;
        self.check()?;
        {
            let mut scopes = self.transaction.open_table(SCOPES).map_err(message)?;
            let now = unix_time();
            scopes
                .insert(
                    self.scope.as_slice(),
                    (
                        now,
                        self.bytes,
                        self.rows,
                        self.blocks,
                        u8::from(partial),
                        now,
                    ),
                )
                .map_err(message)?;
        }
        trim(&self.transaction, &self.scope, budget())?;
        self.check()?;
        self.transaction.commit().map_err(message)?;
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
                "disk name index committed {} rows, {} blocks, {} bytes, partial {}",
                self.rows, self.blocks, self.bytes, partial
            );
        }
        Ok(())
    }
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
    Ok(())
}

fn trim(transaction: &WriteTransaction, preserve: &[u8], limit: u64) -> Result<()> {
    let mut scopes = transaction.open_table(SCOPES).map_err(message)?;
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
        transaction.delete_table(SCOPES).map_err(message)?;
        transaction.delete_table(ROWS).map_err(message)?;
        transaction.delete_table(FILTERS).map_err(message)?;
        transaction.commit().map_err(message)?;
        drop(db);
        compact_if_idle();
    }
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
    stop: impl Fn() -> bool,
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
    let found = query(&db, &scope, target, literal, stop, visit)?;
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
    stop: impl Fn() -> bool,
    mut visit: impl FnMut(PathBuf) -> bool,
) -> Result<bool> {
    let transaction = db.begin_read().map_err(message)?;
    let Some(saved) = manifest(&transaction, scope)?.filter(|record| record.1 <= budget()) else {
        return Ok(false);
    };
    if saved.3 == 0 {
        return Ok(true);
    }
    let rows = transaction.open_table(ROWS).map_err(message)?;
    let filters = transaction.open_table(FILTERS).map_err(message)?;
    let end = prefix_end(scope)?;
    let literal = if cfg!(windows) && target == Target::Path {
        name_index::folded(&literal.replace('/', "\\"))
    } else {
        name_index::folded(literal)
    };
    let width = literal.len().clamp(1, 3);
    let filter_start = if target == Target::Path {
        FILTER_BYTES
    } else {
        0
    };
    let mut filter_bits: Vec<_> = literal
        .as_bytes()
        .windows(width)
        .flat_map(|window| bit_positions(gram(window)))
        .map(|bit| (filter_start + bit / 8, 1_u8 << (bit % 8)))
        .collect();
    filter_bits.sort_unstable();
    filter_bits.dedup();
    let mut visited_blocks = 0;
    for record in filters.range(scope..end.as_slice()).map_err(message)? {
        if stop() {
            return Ok(true);
        }
        let (key, filter) = record.map_err(message)?;
        visited_blocks += 1;
        let bits = filter.value();
        if bits.len() != 2 * FILTER_BYTES {
            return Err(invalid());
        }
        if !filter_bits.iter().all(|&(byte, bit)| bits[byte] & bit != 0) {
            continue;
        }
        let value = rows
            .get(key.value())
            .map_err(message)?
            .ok_or_else(invalid)?;
        let mut decoder = Decoder::new(value.value());
        while let Some(path) = decoder.next()? {
            if stop() {
                return Ok(true);
            }
            if (literal.is_empty() || folded_path_text(&path, target).contains(&literal))
                && !visit(path)
            {
                return Ok(true);
            }
        }
    }
    if visited_blocks != saved.3 {
        return Err(invalid());
    }
    Ok(true)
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

fn insert_grams(bits: &mut [u8], previous: &mut String, text: String) {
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
    *previous = text;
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
            folded_path_text(path, Target::Name),
        );
        insert_grams(
            &mut self.filters[FILTER_BYTES..],
            &mut self.folded_path,
            folded_path_text(path, Target::Path),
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
    use crate::browser::EntryKind;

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
                bytes: 0,
                rows: 0,
                blocks: 0,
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
                |_| panic!("stopped query delivered rows")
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
                |_| panic!("unknown scope delivered rows")
            )
            .unwrap()
        );
        drop(db);
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&folder).unwrap();
    }
}

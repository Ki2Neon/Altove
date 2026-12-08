//! Shared, losslessly persisted directory snapshots for nested searches.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use redb::{CompactionMode, Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::browser::{self, Entry, EntryKind, EntryMetadata, ListingOptions};

const MAX_SCOPES: usize = 8;
const MEMORY_LIMIT: usize = 100 * 1024 * 1024;
const DISK_LIMIT: u64 = 256 * 1024 * 1024;
const DISK_CACHE: usize = 16 * 1024 * 1024;
const MAX_DIRTY_PATHS: usize = 128;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const DEBOUNCE: Duration = Duration::from_millis(75);
const DIRECTORIES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("directories_v1");
const SCOPES: TableDefinition<&[u8], (u64, u64)> = TableDefinition::new("scopes_v1");

pub(super) enum Read {
    Ready(Arc<[Entry]>, Option<String>),
    Direct,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    root: PathBuf,
    hidden: bool,
    system: bool,
}

impl Key {
    fn new(root: &Path, options: ListingOptions) -> Self {
        Self {
            root: root.to_path_buf(),
            hidden: options.show_hidden,
            system: options.show_system,
        }
    }

    fn options(&self) -> ListingOptions {
        ListingOptions {
            show_hidden: self.hidden,
            show_system: self.system,
            ..ListingOptions::default()
        }
    }

    fn disk_key(&self) -> Vec<u8> {
        let mut key = vec![u8::from(self.hidden), u8::from(self.system)];
        key.extend(
            path_units(&self.root)
                .into_iter()
                .flat_map(u16::to_le_bytes),
        );
        key.extend([0, 0]);
        key
    }
}

type Directories = HashMap<PathBuf, Arc<[Entry]>>;

#[derive(Default)]
struct Dirty {
    all: bool,
    dirs: HashSet<PathBuf>,
    subtrees: HashSet<PathBuf>,
}

impl Dirty {
    fn all() -> Self {
        Self {
            all: true,
            ..Self::default()
        }
    }

    fn merge(&mut self, next: Self) {
        self.all |= next.all;
        self.dirs.extend(next.dirs);
        self.subtrees.extend(next.subtrees);
        if self.all || self.dirs.len() + self.subtrees.len() > MAX_DIRTY_PATHS {
            *self = Self::all();
        }
    }

    fn contains(&self, path: &Path) -> bool {
        self.all
            || self.dirs.contains(path)
            || self.subtrees.iter().any(|root| path.starts_with(root))
    }
}

struct Snapshot {
    directories: Directories,
    rows: Arc<[Entry]>,
    warning: Option<String>,
    memory: usize,
}

struct Status {
    dirty: Option<Dirty>,
    snapshot: Option<Snapshot>,
    queued: bool,
    running: bool,
    direct: bool,
    last_used: Instant,
}

struct Scope {
    key: Key,
    state: Mutex<Status>,
    ready: Condvar,
    processed: AtomicUsize,
    watcher: Mutex<Option<RecommendedWatcher>>,
}

impl Scope {
    fn new(key: Key) -> Self {
        Self {
            key,
            state: Mutex::new(Status {
                dirty: Some(Dirty::all()),
                snapshot: None,
                queued: false,
                running: false,
                direct: false,
                last_used: Instant::now(),
            }),
            ready: Condvar::new(),
            processed: AtomicUsize::new(0),
            watcher: Mutex::new(None),
        }
    }
}

struct Catalogue {
    scopes: Mutex<HashMap<Key, Arc<Scope>>>,
    jobs: flume::Sender<Arc<Scope>>,
    listeners: Mutex<Vec<Listener>>,
    wake_listeners: flume::Sender<()>,
}

struct Listener {
    sender: flume::Sender<super::Event>,
    pending: HashSet<PathBuf>,
}

impl Listener {
    fn deliver(&mut self) -> bool {
        self.pending.retain(|root| {
            matches!(
                self.sender
                    .try_send(super::Event::ScopeChanged(root.clone())),
                Err(flume::TrySendError::Full(_))
            )
        });
        !self.sender.is_disconnected()
    }
}

fn catalogue() -> &'static Catalogue {
    static CATALOGUE: OnceLock<Catalogue> = OnceLock::new();
    CATALOGUE.get_or_init(|| {
        let (jobs, receiver) = flume::bounded(MAX_SCOPES);
        let _ = thread::Builder::new()
            .name("altove-name-index".into())
            .spawn(move || {
                super::lower_index_priority();
                build_scopes(receiver);
            });
        let (wake_listeners, updates) = flume::bounded(1);
        let _ = thread::Builder::new()
            .name("altove-index-notify".into())
            .spawn(move || deliver_changes(updates));
        Catalogue {
            scopes: Mutex::new(HashMap::new()),
            jobs,
            listeners: Mutex::new(Vec::new()),
            wake_listeners,
        }
    })
}

pub(super) fn subscribe(sender: flume::Sender<super::Event>) {
    let mut listeners = catalogue().listeners.lock().unwrap();
    listeners.retain(|listener| !listener.sender.is_disconnected());
    listeners.push(Listener {
        sender,
        pending: HashSet::new(),
    });
}

pub(super) fn invalidate(path: &Path) {
    let candidates: Vec<_> = catalogue()
        .scopes
        .lock()
        .unwrap()
        .values()
        .filter(|scope| paths_overlap(path, &scope.key.root))
        .cloned()
        .collect();
    for scope in candidates {
        scope.state.lock().unwrap().direct = false;
        mark_dirty(&scope, Dirty::all());
    }
}

pub(super) fn read(
    root: &Path,
    options: ListingOptions,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(usize),
) -> Option<Read> {
    if !fixed_drive(root) || is_cache_path(root) {
        return Some(Read::Direct);
    }
    let key = Key::new(root, options);
    let scope = {
        let mut scopes = catalogue().scopes.lock().unwrap();
        if !scopes.contains_key(&key) && scopes.len() >= MAX_SCOPES {
            trim(&mut scopes, None, MAX_SCOPES - 1, MEMORY_LIMIT);
        }
        scopes
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Scope::new(key)))
            .clone()
    };
    let mut state = scope.state.lock().unwrap();
    state.last_used = Instant::now();
    while !cancelled.load(Ordering::Relaxed) {
        if state.direct || catalogue().jobs.is_disconnected() {
            return Some(Read::Direct);
        }
        if !state.running && state.dirty.is_none() {
            if let Some(snapshot) = &state.snapshot {
                return Some(Read::Ready(snapshot.rows.clone(), snapshot.warning.clone()));
            }
            return Some(Read::Direct);
        }
        enqueue(&scope, &mut state);
        progress(scope.processed.load(Ordering::Relaxed));
        state = scope.ready.wait_timeout(state, POLL_INTERVAL).unwrap().0;
    }
    None
}

fn enqueue(scope: &Arc<Scope>, state: &mut Status) {
    if state.dirty.is_some() && !state.running && !state.queued && !state.direct {
        state.queued = catalogue().jobs.try_send(scope.clone()).is_ok();
    }
}

fn mark_dirty(scope: &Arc<Scope>, dirty: Dirty) {
    let notify = {
        let mut state = scope.state.lock().unwrap();
        let notify = state.snapshot.is_some() && state.dirty.is_none() && !state.running;
        state.dirty.get_or_insert_with(Dirty::default).merge(dirty);
        enqueue(scope, &mut state);
        notify
    };
    if notify {
        let catalogue = catalogue();
        let mut listeners = catalogue.listeners.lock().unwrap();
        for listener in listeners.iter_mut() {
            if listener.pending.contains(Path::new("")) {
                continue;
            }
            listener.pending.insert(scope.key.root.clone());
            if listener.pending.len() > MAX_SCOPES {
                listener.pending.clear();
                listener.pending.insert(PathBuf::new());
            }
        }
        let _ = catalogue.wake_listeners.try_send(());
    }
}

fn deliver_changes(updates: flume::Receiver<()>) {
    while updates.recv().is_ok() {
        loop {
            let retry = {
                let mut listeners = catalogue().listeners.lock().unwrap();
                listeners.retain_mut(Listener::deliver);
                listeners
                    .iter()
                    .any(|listener| !listener.pending.is_empty())
            };
            if !retry {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn watch(scope: &Arc<Scope>) -> notify::Result<RecommendedWatcher> {
    let weak = Arc::downgrade(scope);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Some(scope) = weak.upgrade()
            && let Some(dirty) = classify_change(&scope.key.root, event)
        {
            mark_dirty(&scope, dirty);
        }
    })?;
    watcher.watch(&scope.key.root, RecursiveMode::Recursive)?;
    if let Some(parent) = scope.key.root.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = watcher.watch(parent, RecursiveMode::NonRecursive);
    }
    Ok(watcher)
}

fn classify_change(root: &Path, event: notify::Result<notify::Event>) -> Option<Dirty> {
    let Ok(event) = event else {
        return Some(Dirty::all());
    };
    if matches!(event.kind, EventKind::Access(_)) {
        return None;
    }
    if event.need_rescan() || event.paths.is_empty() {
        return Some(Dirty::all());
    }
    let mut dirty = Dirty::default();
    for path in event.paths {
        if is_cache_path(&path) {
            continue;
        }
        if root.starts_with(&path) {
            return Some(Dirty::all());
        }
        if path.starts_with(root) {
            if let Some(parent) = path.parent() {
                dirty.dirs.insert(parent.to_owned());
            }
            // A directory's attributes and ACL can change what is visible below it.
            dirty.subtrees.insert(path);
        }
    }
    (!dirty.dirs.is_empty()).then_some(dirty)
}

fn build_scopes(receiver: flume::Receiver<Arc<Scope>>) {
    let mut disk = None;
    while let Ok(scope) = receiver.recv() {
        let has_snapshot = scope.state.lock().unwrap().snapshot.is_some();
        if has_snapshot {
            thread::sleep(DEBOUNCE);
        }
        if !rebuild_scope(&scope, &mut disk) {
            continue;
        }
        let mut scopes = catalogue().scopes.lock().unwrap();
        trim(&mut scopes, Some(&scope.key), MAX_SCOPES, MEMORY_LIMIT);
    }
}

fn trim(
    scopes: &mut HashMap<Key, Arc<Scope>>,
    preserve: Option<&Key>,
    max_scopes: usize,
    max_memory: usize,
) {
    let mut candidates = Vec::with_capacity(scopes.len());
    let mut used = 0;
    for (key, scope) in scopes.iter() {
        let state = scope.state.lock().unwrap();
        let memory = state
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.memory);
        used += memory;
        if Some(key) != preserve {
            candidates.push((key.clone(), state.last_used, memory));
        }
    }
    candidates.sort_unstable_by_key(|(_, last_used, _)| *last_used);
    for (key, _, bytes) in candidates {
        if scopes.len() <= max_scopes && used <= max_memory {
            break;
        }
        scopes.remove(&key);
        used -= bytes;
    }
}

fn rebuild_scope(scope: &Arc<Scope>, disk: &mut Option<Disk>) -> bool {
    let (dirty, previous) = {
        let mut state = scope.state.lock().unwrap();
        state.queued = false;
        let Some(dirty) = state.dirty.take() else {
            return false;
        };
        state.running = true;
        (dirty, state.snapshot.take())
    };
    scope.processed.store(0, Ordering::Relaxed);
    let watch_ready = {
        let mut watcher = scope.watcher.lock().unwrap();
        if watcher.is_none() || dirty.all {
            *watcher = watch(scope).ok();
        }
        watcher.is_some()
    };
    if watch_ready && disk.is_none() {
        *disk = Disk::open();
    }
    let stored = if watch_ready && previous.is_none() {
        disk.as_ref()
            .and_then(|db| db.load(&scope.key).ok())
            .unwrap_or_default()
    } else {
        Directories::new()
    };
    let snapshot = watch_ready
        .then(|| {
            scan(
                &scope.key,
                previous.as_ref(),
                &stored,
                &dirty,
                &scope.processed,
            )
        })
        .flatten();
    let available = snapshot.is_some();
    let mut state = scope.state.lock().unwrap();
    state.running = false;
    state.direct = !available;
    state.snapshot = snapshot;
    if !available {
        // An unwatchable or over-budget snapshot is served by the existing streaming walker.
        state.dirty = None;
        drop(state);
        *scope.watcher.lock().unwrap() = None;
        scope.ready.notify_all();
        return false;
    }
    let persist = state
        .snapshot
        .as_ref()
        .filter(|snapshot| snapshot.warning.is_none() && state.dirty.is_none())
        .map(|snapshot| snapshot.directories.clone());
    enqueue(scope, &mut state);
    drop(state);
    scope.ready.notify_all();
    if let Some(directories) = persist {
        // Readers have validated against the current filesystem and need not wait for disk I/O.
        if let Some(disk) = disk.as_mut()
            && let Err(error) = disk.save(&scope.key, &directories)
        {
            eprintln!("Altove name index: {error}");
        }
    }
    true
}

fn scan(
    key: &Key,
    previous: Option<&Snapshot>,
    stored: &Directories,
    dirty: &Dirty,
    processed: &AtomicUsize,
) -> Option<Snapshot> {
    let mut directories = Directories::new();
    let mut rows = Vec::new();
    let mut memory = 0usize;
    let mut failures = 0;
    let mut first_error = None;
    let mut open_dir = |path: &Path| -> Option<(Arc<[Entry]>, bool)> {
        if let Some(entries) = previous
            .filter(|_| !dirty.contains(path))
            .and_then(|snapshot| snapshot.directories.get(path))
        {
            return Some((entries.clone(), true));
        }
        let (entries, error) = read_dir(path, key.options())?;
        let complete = error.is_none();
        if let Some(error) = error {
            failures += 1;
            first_error.get_or_insert(error);
        }
        // Disk entries are usable only after comparing every row with a current listing.
        let entries = stored
            .get(path)
            .filter(|cached| cached.as_ref() == entries)
            .cloned()
            .unwrap_or_else(|| entries.into());
        Some((entries, complete))
    };
    let mut stack = Vec::new();
    let (entries, complete) = open_dir(&key.root)?;
    if complete {
        directories.insert(key.root.clone(), entries.clone());
    }
    stack.push((entries, 0));
    while let Some((entries, position)) = stack.last_mut() {
        let Some(entry) = entries.get(*position) else {
            stack.pop();
            continue;
        };
        *position += 1;
        memory = memory.saturating_add(entry_memory(entry));
        if memory > MEMORY_LIMIT {
            return None;
        }
        let directory = entry.kind == EntryKind::Directory && !entry.metadata.is_reparse_point();
        let child = if directory {
            let (entries, complete) = open_dir(&entry.path)?;
            Some((entry.path.clone(), entries, complete))
        } else {
            None
        };
        rows.push(entry.clone());
        if rows.len().is_multiple_of(128) {
            processed.store(rows.len(), Ordering::Relaxed);
        }
        if let Some((path, entries, complete)) = child {
            if complete {
                directories.insert(path, entries.clone());
            }
            stack.push((entries, 0));
        }
    }
    processed.store(rows.len(), Ordering::Relaxed);
    Some(Snapshot {
        directories,
        rows: rows.into(),
        warning: first_error
            .map(|error| format!("{failures} 件の範囲を検索できませんでした: {error}")),
        memory,
    })
}

fn read_dir(path: &Path, options: ListingOptions) -> Option<(Vec<Entry>, Option<io::Error>)> {
    let directory = fs::symlink_metadata(path).and_then(|metadata| {
        if metadata.is_dir() && !is_reparse(&metadata) {
            fs::read_dir(path)
        } else {
            Err(io::Error::other("再解析ポイントは再帰検索の対象外です"))
        }
    });
    let directory = match directory {
        Ok(directory) => directory,
        Err(error) => return Some((Vec::new(), Some(error))),
    };
    let mut entries = Vec::new();
    let mut first_error = None;
    let mut memory = 0usize;
    for item in directory {
        match item.and_then(|item| Entry::from_dir_entry(&item)) {
            Ok(entry) if options.is_visible(&entry) && !is_cache_path(&entry.path) => {
                memory = memory.saturating_add(entry_memory(&entry));
                if memory > MEMORY_LIMIT {
                    return None;
                }
                entries.push(entry);
            }
            Ok(_) => {}
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Some((entries, first_error))
}

fn entry_memory(entry: &Entry) -> usize {
    2 * (size_of::<Entry>() + entry.path.as_os_str().len() + entry.name.len()) + 32
}

fn cache_dir() -> Option<&'static Path> {
    static CACHE_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHE_DIR
        .get_or_init(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(|base| PathBuf::from(base).join("Altove").join("search-cache"))
        })
        .as_deref()
}

pub(super) fn is_cache_path(path: &Path) -> bool {
    cache_dir().is_some_and(|dir| path.starts_with(dir))
}

#[cfg(windows)]
fn is_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & browser::REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
fn fixed_drive(path: &Path) -> bool {
    use windows::{Win32::Storage::FileSystem::GetDriveTypeW, core::PCWSTR};
    browser::drive_letter(path).is_some_and(|letter| {
        let base = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
        // DRIVE_FIXED. Removable and remote locations use the non-persistent walker.
        unsafe { GetDriveTypeW(PCWSTR(base.as_ptr())) == 3 }
    })
}

#[cfg(not(windows))]
fn fixed_drive(_: &Path) -> bool {
    false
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

struct Disk {
    db: Database,
    path: PathBuf,
}

impl Disk {
    fn open() -> Option<Self> {
        let base = cache_dir()?;
        fs::create_dir_all(base).ok()?;
        let path = base.join("names-v1.redb");
        let db = Database::builder()
            .set_cache_size(DISK_CACHE)
            .create(&path)
            .ok()?;
        Some(Self { db, path })
    }

    fn load(&self, key: &Key) -> Result<Directories, Box<dyn std::error::Error>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(DIRECTORIES)?;
        let prefix = key.disk_key();
        let end = prefix_end(&prefix);
        let mut directories = Directories::new();
        let mut memory = 0usize;
        for row in table.range(prefix.as_slice()..end.as_slice())? {
            let (_, data) = row?;
            let data: StoredDirectory = serde_json::from_slice(data.value())?;
            let relative = path_from_units(&data.parent);
            if relative
                .components()
                .any(|p| !matches!(p, std::path::Component::Normal(_)))
            {
                continue;
            }
            let path = key.root.join(relative);
            let mut entries = Vec::with_capacity(data.rows.len());
            for row in data.rows {
                if let Some(entry) = row.into_entry(&path) {
                    memory = memory.saturating_add(entry_memory(&entry));
                    if memory > MEMORY_LIMIT {
                        return Ok(Directories::new());
                    }
                    entries.push(entry);
                }
            }
            directories.insert(path, entries.into());
        }
        Ok(directories)
    }

    fn save(
        &mut self,
        key: &Key,
        directories: &Directories,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let prefix = key.disk_key();
        let end = prefix_end(&prefix);
        let transaction = self.db.begin_write()?;
        {
            let mut table = transaction.open_table(DIRECTORIES)?;
            let mut scope_table = transaction.open_table(SCOPES)?;
            let mut old_keys: HashSet<Vec<u8>> = table
                .range(prefix.as_slice()..end.as_slice())?
                .map(|entry| entry.map(|(key, _)| key.value().to_vec()))
                .collect::<Result<_, _>>()?;
            let mut bytes = 0u64;
            for (dir, rows) in directories {
                let parent = path_units(dir.strip_prefix(&key.root).unwrap_or(dir));
                let mut dir_key = prefix.clone();
                dir_key.extend(parent.iter().copied().flat_map(u16::to_le_bytes));
                old_keys.remove(&dir_key);
                let data = serde_json::to_vec(&StoredDirectory {
                    parent,
                    rows: rows.iter().map(StoredEntry::from).collect(),
                })?;
                bytes = bytes.saturating_add((dir_key.len() + data.len()) as u64);
                if bytes > DISK_LIMIT / 2 {
                    return Ok(());
                }
                if table
                    .get(dir_key.as_slice())?
                    .is_none_or(|old| old.value() != data)
                {
                    table.insert(dir_key.as_slice(), data.as_slice())?;
                }
            }
            for key in old_keys {
                table.remove(key.as_slice())?;
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            scope_table.insert(prefix.as_slice(), (now, bytes))?;
            let mut scopes: Vec<_> = scope_table
                .iter()?
                .map(|row| row.map(|(key, value)| (key.value().to_vec(), value.value())))
                .collect::<Result<_, _>>()?;
            scopes.sort_unstable_by_key(|(_, (age, _))| *age);
            let (mut total, mut count) = (
                scopes
                    .iter()
                    .fold(0u64, |sum, (_, (_, bytes))| sum.saturating_add(*bytes)),
                scopes.len(),
            );
            for (old, (_, bytes)) in scopes {
                if total <= DISK_LIMIT / 2 && count <= MAX_SCOPES {
                    break;
                }
                if old == prefix {
                    continue;
                }
                let end = prefix_end(&old);
                table.retain_in(old.as_slice()..end.as_slice(), |_, _| false)?;
                scope_table.remove(old.as_slice())?;
                total = total.saturating_sub(bytes);
                count -= 1;
            }
        }
        transaction.commit()?;
        if fs::metadata(&self.path).is_ok_and(|file| file.len() > DISK_LIMIT) {
            self.db.compact(CompactionMode::Balanced)?;
        }
        Ok(())
    }
}

fn prefix_end(prefix: &[u8]) -> Vec<u8> {
    let mut end = prefix.to_vec();
    *end.last_mut().expect("scope keys include a separator") = 1;
    end
}

#[cfg(windows)]
fn path_from_units(units: &[u16]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_wide(units))
}

#[cfg(not(windows))]
fn path_from_units(units: &[u16]) -> PathBuf {
    PathBuf::from(String::from_utf16_lossy(units))
}

#[derive(Serialize, Deserialize)]
struct StoredDirectory {
    parent: Vec<u16>,
    rows: Vec<StoredEntry>,
}

#[derive(Serialize, Deserialize)]
struct StoredEntry {
    name: Vec<u16>,
    kind: u8,
    attributes: u32,
    size: Option<u64>,
    created: Option<i128>,
    modified: Option<i128>,
}

impl StoredEntry {
    fn into_entry(self, parent: &Path) -> Option<Entry> {
        let name = path_from_units(&self.name);
        let mut components = name.components();
        let std::path::Component::Normal(name) = components.next()? else {
            return None;
        };
        if components.next().is_some() {
            return None;
        }
        Some(Entry {
            path: parent.join(name),
            name: name.to_owned(),
            kind: match self.kind {
                0 => EntryKind::File,
                1 => EntryKind::Directory,
                2 => EntryKind::Other,
                _ => return None,
            },
            metadata: EntryMetadata {
                size: self.size,
                modified: self.modified.and_then(from_nanos),
                created: self.created.and_then(from_nanos),
                attributes: self.attributes,
            },
        })
    }
}

fn from_nanos(value: i128) -> Option<SystemTime> {
    let nanos = value.unsigned_abs();
    let duration = Duration::new(
        (nanos / 1_000_000_000).try_into().ok()?,
        (nanos % 1_000_000_000) as u32,
    );
    if value < 0 {
        UNIX_EPOCH.checked_sub(duration)
    } else {
        UNIX_EPOCH.checked_add(duration)
    }
}

impl From<&Entry> for StoredEntry {
    fn from(entry: &Entry) -> Self {
        let EntryMetadata {
            created,
            modified,
            size,
            attributes,
        } = entry.metadata;
        Self {
            name: path_units(Path::new(&entry.name)),
            kind: match entry.kind {
                EntryKind::File => 0,
                EntryKind::Directory => 1,
                EntryKind::Other => 2,
            },
            attributes,
            size,
            created: created.map(time_nanos),
            modified: modified.map(time_nanos),
        }
    }
}

fn time_nanos(value: SystemTime) -> i128 {
    match value.duration_since(UNIX_EPOCH) {
        Ok(time) => time.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let suffix = time_nanos(SystemTime::now());
            let root = std::env::temp_dir()
                .join(format!("altove-catalogue-{}-{suffix}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn catalogue_rename_rebuilds_both_parents_and_reuses_clean_siblings() {
        use notify::event::{ModifyKind, RenameMode};

        let fixture = Fixture::new();
        let root = fixture.0.join("root");
        let from = root.join("source").join("nested");
        let to = root.join("destination");
        let unchanged = root.join("unchanged");
        for directory in [&from, &to, &unchanged] {
            fs::create_dir_all(directory).unwrap();
        }
        let before = from.join("古い名前.txt");
        let after = to.join("新しい名前.txt");
        fs::write(&before, b"fixture").unwrap();
        fs::hard_link(&before, from.join("alias.txt")).unwrap();
        let key = Key::new(&root, ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let original = scan(&key, None, &Directories::new(), &Dirty::all(), &processed).unwrap();
        fs::rename(&before, &after).unwrap();
        let event = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(before.clone())
            .add_path(after.clone());
        let changed = classify_change(&root, Ok(event)).unwrap();
        let updated = scan(
            &key,
            Some(&original),
            &Directories::new(),
            &changed,
            &processed,
        )
        .unwrap();
        assert!(Arc::ptr_eq(
            &original.directories[&unchanged],
            &updated.directories[&unchanged]
        ));
        assert!(updated.rows.iter().any(|row| row.path == after));
        assert!(
            updated
                .rows
                .iter()
                .any(|row| row.path == from.join("alias.txt"))
        );
        assert!(!updated.rows.iter().any(|row| row.path == before));
    }

    #[test]
    fn catalogue_persisted_rows_are_revalidated_before_reuse() {
        let fixture = Fixture::new();
        let root = fixture.0.join("root");
        let missing = root.join("removed.txt");
        fs::create_dir(&root).unwrap();
        fs::write(&missing, b"fixture").unwrap();
        let key = Key::new(&root, ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let original = scan(&key, None, &Directories::new(), &Dirty::all(), &processed).unwrap();
        let path = fixture.0.join("test.redb");
        let mut disk = Disk {
            db: Database::create(&path).unwrap(),
            path,
        };
        disk.save(&key, &original.directories).unwrap();
        let stored = disk.load(&key).unwrap();
        assert_eq!(stored[&root].as_ref(), original.rows.as_ref());
        fs::remove_file(&missing).unwrap();
        let current = scan(&key, None, &stored, &Dirty::all(), &processed).unwrap();
        assert!(current.rows.is_empty());
        assert!(current.warning.is_none());
        assert_eq!(stored[&root][0].path, missing);
        disk.save(&key, &current.directories).unwrap();
        assert!(disk.load(&key).unwrap()[&root].is_empty());
    }

    #[test]
    fn catalogue_retries_invalidations_after_the_ui_queue_fills() {
        let fixture = Fixture::new();
        let (sender, receiver) = flume::bounded(1);
        sender
            .send(super::super::Event::ScopeChanged(PathBuf::new()))
            .unwrap();
        let mut listener = Listener {
            sender,
            pending: HashSet::from([fixture.0.clone()]),
        };
        assert!(listener.deliver());
        assert_eq!(listener.pending.len(), 1);
        assert!(receiver.try_recv().is_ok());
        assert!(listener.deliver());
        assert!(listener.pending.is_empty());
        assert!(matches!(
            receiver.try_recv(),
            Ok(super::super::Event::ScopeChanged(root)) if root == fixture.0
        ));
    }
}

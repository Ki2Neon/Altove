//! Shared, losslessly persisted directory snapshots for nested searches.

use std::{
    collections::{HashMap, HashSet, VecDeque},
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
use rayon::prelude::*;
#[cfg(test)]
use redb::ReadableDatabase;
use redb::{CompactionMode, Database, ReadableTable, TableDefinition};
use serde::Serialize;

use crate::browser::{self, Entry, EntryKind, EntryMetadata, ListingOptions};

const MAX_SCOPES: usize = 8;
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
    fn new(root: PathBuf, options: ListingOptions) -> Self {
        Self {
            root,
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
    directories: Arc<Directories>,
    rows: Arc<[Entry]>,
    warning: Option<String>,
    memory: usize,
}

struct Status {
    dirty: Option<Dirty>,
    snapshot: Option<Snapshot>,
    queued: bool,
    running: bool,
    direct: Option<DirectReason>,
    last_used: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectReason {
    WatchUnavailable,
    MemoryLimit(usize),
}

impl Status {
    fn reconcile_memory_limit(&mut self, limit: usize) -> Option<Snapshot> {
        if matches!(self.direct, Some(DirectReason::MemoryLimit(attempted)) if limit > attempted) {
            self.direct = None;
            self.dirty = Some(Dirty::all());
        }
        if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.memory > limit)
        {
            self.direct = Some(DirectReason::MemoryLimit(limit));
            self.dirty = None;
            return self.snapshot.take();
        }
        None
    }
}

struct Scope {
    key: Key,
    state: Mutex<Status>,
    ready: Condvar,
    waiters: AtomicUsize,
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
                direct: None,
                last_used: Instant::now(),
            }),
            ready: Condvar::new(),
            waiters: AtomicUsize::new(0),
            processed: AtomicUsize::new(0),
            watcher: Mutex::new(None),
        }
    }
}

struct Catalogue {
    scopes: Mutex<HashMap<Key, Arc<Scope>>>,
    jobs: flume::Sender<BuildJob>,
    pending_prewarm: Mutex<Option<Key>>,
    listeners: Mutex<Vec<Listener>>,
    wake_listeners: flume::Sender<()>,
}

enum BuildJob {
    Scope(Arc<Scope>),
    Prewarm,
}

struct Persist {
    key: Key,
    directories: Arc<Directories>,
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
        let (writes, pending_writes) = flume::bounded(1);
        let superseded = pending_writes.clone();
        let _ = thread::Builder::new()
            .name("altove-name-index-disk".into())
            .spawn(move || {
                super::lower_index_priority();
                persist_scopes(pending_writes);
            });
        let _ = thread::Builder::new()
            .name("altove-name-index".into())
            .spawn(move || {
                super::lower_index_priority();
                build_scopes(receiver, writes, superseded);
            });
        let (wake_listeners, updates) = flume::bounded(1);
        let _ = thread::Builder::new()
            .name("altove-index-notify".into())
            .spawn(move || deliver_changes(updates));
        Catalogue {
            scopes: Mutex::new(HashMap::new()),
            jobs,
            pending_prewarm: Mutex::new(None),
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
        scope.state.lock().unwrap().direct = None;
        mark_dirty(&scope, Dirty::all());
    }
}

fn memory_limit() -> usize {
    super::index_memory_limits().catalogue
}

pub(super) fn memory_limit_changed() {
    let index = catalogue();
    let mut evicted = Vec::new();
    let mut scopes = index.scopes.lock().unwrap();
    let limit = memory_limit();
    for scope in scopes.values() {
        let mut state = scope.state.lock().unwrap();
        if let Some(snapshot) = state.reconcile_memory_limit(limit) {
            evicted.push((scope.clone(), snapshot));
        }
        if scope.waiters.load(Ordering::Relaxed) > 0 {
            enqueue(scope, &mut state);
            scope.ready.notify_all();
        }
    }
    trim(&mut scopes, None, MAX_SCOPES, limit);
    drop(scopes);
    for (scope, snapshot) in evicted {
        close_limited_watcher(&scope);
        drop(snapshot);
    }
}

pub(super) fn prewarm(root: PathBuf, options: ListingOptions) {
    // Updating the latest intent must not probe a drive on the UI thread.
    let index = catalogue();
    let mut pending = index.pending_prewarm.lock().unwrap();
    let already_queued = pending.replace(Key::new(root, options)).is_some();
    if !already_queued && index.jobs.try_send(BuildJob::Prewarm).is_err() {
        *pending = None;
    }
}

fn scope_for(key: Key) -> Option<Arc<Scope>> {
    let index = catalogue();
    // Cached scopes were already classified. Avoid calling into the filesystem per query.
    if let Some(scope) = index.scopes.lock().unwrap().get(&key).cloned() {
        return Some(scope);
    }
    if !fixed_drive(&key.root) || is_cache_path(&key.root) {
        return None;
    }
    let mut scopes = index.scopes.lock().unwrap();
    if !scopes.contains_key(&key) && scopes.len() >= MAX_SCOPES {
        trim(&mut scopes, None, MAX_SCOPES - 1, memory_limit());
    }
    Some(
        scopes
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Scope::new(key)))
            .clone(),
    )
}

pub(super) fn read(
    root: &Path,
    options: ListingOptions,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(usize),
) -> Option<Read> {
    let Some(scope) = scope_for(Key::new(root.to_owned(), options)) else {
        return Some(Read::Direct);
    };
    read_scope(&scope, cancelled, progress)
}

fn read_scope(
    scope: &Arc<Scope>,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(usize),
) -> Option<Read> {
    let mut demand = None;
    let mut state = scope.state.lock().unwrap();
    state.last_used = Instant::now();
    while !cancelled.load(Ordering::Relaxed) {
        if let Some(evicted) = state.reconcile_memory_limit(memory_limit()) {
            drop(state);
            close_limited_watcher(scope);
            drop(evicted);
            state = scope.state.lock().unwrap();
            continue;
        }
        if state.direct.is_some() || catalogue().jobs.is_disconnected() {
            return Some(Read::Direct);
        }
        if !state.running && state.dirty.is_none() {
            if let Some(snapshot) = &state.snapshot {
                return Some(Read::Ready(snapshot.rows.clone(), snapshot.warning.clone()));
            }
            return Some(Read::Direct);
        }
        demand.get_or_insert_with(|| {
            scope.waiters.fetch_add(1, Ordering::Relaxed);
            scope.ready.notify_all();
            Demand(&scope.waiters)
        });
        enqueue(scope, &mut state);
        drop(state);
        progress(scope.processed.load(Ordering::Relaxed));
        state = scope.state.lock().unwrap();
        if state.direct.is_none() && (state.running || state.dirty.is_some()) {
            state = scope.ready.wait_timeout(state, POLL_INTERVAL).unwrap().0;
        }
    }
    None
}

struct Demand<'a>(&'a AtomicUsize);

impl Drop for Demand<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn enqueue(scope: &Arc<Scope>, state: &mut Status) {
    if state.dirty.is_some() && !state.running && !state.queued && state.direct.is_none() {
        state.queued = catalogue()
            .jobs
            .try_send(BuildJob::Scope(scope.clone()))
            .is_ok();
    }
}

fn mark_dirty(scope: &Arc<Scope>, dirty: Dirty) {
    let notify = {
        let mut state = scope.state.lock().unwrap();
        let notify = state.snapshot.is_some() && state.dirty.is_none() && !state.running;
        state.dirty.get_or_insert_with(Dirty::default).merge(dirty);
        if state.snapshot.is_some() || scope.waiters.load(Ordering::Relaxed) > 0 {
            enqueue(scope, &mut state);
        }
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

fn close_limited_watcher(scope: &Scope) {
    let mut watcher = scope.watcher.lock().unwrap();
    let limited = matches!(
        scope.state.lock().unwrap().direct,
        Some(DirectReason::MemoryLimit(_))
    );
    if limited {
        let retired = watcher.take();
        drop(watcher);
        drop(retired);
    }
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

fn build_scopes(
    receiver: flume::Receiver<BuildJob>,
    writes: flume::Sender<Persist>,
    superseded: flume::Receiver<Persist>,
) {
    while let Ok(job) = receiver.recv() {
        let (scope, speculative) = match job {
            BuildJob::Scope(scope) => (scope, false),
            BuildJob::Prewarm => {
                let key = catalogue().pending_prewarm.lock().unwrap().take();
                if !receiver.is_empty() {
                    continue;
                }
                let Some(scope) = key.and_then(scope_for) else {
                    continue;
                };
                let mut state = scope.state.lock().unwrap();
                let evicted = state.reconcile_memory_limit(memory_limit());
                if state.dirty.is_none() || state.direct.is_some() || state.queued {
                    drop(state);
                    if evicted.is_some() {
                        close_limited_watcher(&scope);
                    }
                    continue;
                }
                drop(state);
                (scope, true)
            }
        };
        {
            let state = scope.state.lock().unwrap();
            if state.snapshot.is_some() {
                // Coalesce background changes until an active search needs them.
                drop(
                    scope
                        .ready
                        .wait_timeout_while(state, DEBOUNCE, |_| {
                            scope.waiters.load(Ordering::Relaxed) == 0 && receiver.is_empty()
                        })
                        .unwrap(),
                );
            }
        }
        let preempt =
            || speculative && scope.waiters.load(Ordering::Relaxed) == 0 && !receiver.is_empty();
        if let Some(directories) = rebuild_scope(&scope, &preempt, &memory_limit) {
            let write = Persist {
                key: scope.key.clone(),
                directories,
            };
            // Keep persistence bounded and give the newest validated state the pending slot.
            if let Err(flume::TrySendError::Full(write)) = writes.try_send(write) {
                let _ = superseded.try_recv();
                let _ = writes.try_send(write);
            }
        }
        let mut scopes = catalogue().scopes.lock().unwrap();
        trim(&mut scopes, Some(&scope.key), MAX_SCOPES, memory_limit());
    }
}

fn persist_scopes(receiver: flume::Receiver<Persist>) {
    let mut disk = None;
    while let Ok(write) = receiver.recv() {
        if disk.is_none() {
            disk = Disk::open();
        }
        if let Some(disk) = disk.as_mut()
            && let Err(error) = disk.save(&write.key, &write.directories)
        {
            eprintln!("Altove name index: {error}");
        }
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

fn rebuild_scope(
    scope: &Arc<Scope>,
    preempt: &(dyn Fn() -> bool + Sync),
    limit: &(dyn Fn() -> usize + Sync),
) -> Option<Arc<Directories>> {
    let (dirty, previous) = {
        let mut state = scope.state.lock().unwrap();
        state.queued = false;
        if state.direct.is_some() {
            return None;
        }
        let dirty = state.dirty.take()?;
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
    // A restart requires live enumeration even with a disk snapshot. Loading an
    // old manifest before that enumeration adds work without establishing validity.
    let snapshot = watch_ready.then(|| {
        scan(
            &scope.key,
            previous.as_ref(),
            &dirty,
            &scope.processed,
            preempt,
            limit,
        )
    });
    let mut state = scope.state.lock().unwrap();
    state.running = false;
    let current_limit = limit();
    let retry = matches!(snapshot, Some(Err(ScanAbort::Preempted)))
        || matches!(snapshot, Some(Err(ScanAbort::MemoryLimit(attempted))) if attempted < current_limit);
    if retry {
        state.snapshot = previous.filter(|snapshot| snapshot.memory <= current_limit);
        state.dirty.get_or_insert_with(Dirty::default).merge(dirty);
        if scope.waiters.load(Ordering::Relaxed) > 0 {
            enqueue(scope, &mut state);
        }
        drop(state);
        scope.ready.notify_all();
        return None;
    }
    let outcome = match snapshot {
        None => Err(DirectReason::WatchUnavailable),
        Some(Ok(snapshot)) if snapshot.memory <= current_limit => Ok(snapshot),
        Some(_) => Err(DirectReason::MemoryLimit(current_limit)),
    };
    let snapshot = match outcome {
        Ok(snapshot) => snapshot,
        Err(reason) => {
            state.direct = Some(reason);
            state.dirty = None;
            drop(state);
            *scope.watcher.lock().unwrap() = None;
            scope.ready.notify_all();
            return None;
        }
    };
    state.snapshot = Some(snapshot);
    let persist = state
        .snapshot
        .as_ref()
        .filter(|snapshot| snapshot.warning.is_none() && state.dirty.is_none())
        .map(|snapshot| snapshot.directories.clone());
    enqueue(scope, &mut state);
    drop(state);
    scope.ready.notify_all();
    persist
}

#[derive(Debug, PartialEq, Eq)]
enum ScanAbort {
    Preempted,
    MemoryLimit(usize),
}

fn scan(
    key: &Key,
    previous: Option<&Snapshot>,
    dirty: &Dirty,
    processed: &AtomicUsize,
    should_stop: &(dyn Fn() -> bool + Sync),
    limit: &(dyn Fn() -> usize + Sync),
) -> Result<Snapshot, ScanAbort> {
    processed.store(0, Ordering::Relaxed);
    let progress = ScanProgress {
        memory: AtomicUsize::new(0),
        processed,
        should_stop,
        limit,
    };
    let mut opened = Directories::new();
    let mut pending = VecDeque::from([key.root.clone()]);
    let mut failures = 0;
    let mut first_error = None;
    let mut incomplete = HashSet::new();
    let open_dir = |path: PathBuf| {
        progress.check()?;
        if let Some(entries) = previous
            .filter(|_| !dirty.contains(&path))
            .and_then(|snapshot| snapshot.directories.get(&path))
        {
            progress.record(entries.iter().map(entry_memory).sum(), entries.len())?;
            return Ok((path, entries.clone(), None));
        }
        let (entries, error) = read_dir(&path, key.options(), &progress)?;
        Ok((path, entries.into(), error))
    };
    const DIRECTORY_WAVE: usize = 64;
    while !pending.is_empty() {
        let wave: Vec<_> = pending.drain(..pending.len().min(DIRECTORY_WAVE)).collect();
        let folders: Result<Vec<_>, ScanAbort> = if wave.len() >= 4
            && let Some(pool) = directory_pool()
        {
            pool.install(|| wave.into_par_iter().map(open_dir).collect())
        } else {
            wave.into_iter().map(open_dir).collect()
        };
        for (path, entries, error) in folders? {
            if let Some(error) = error {
                failures += 1;
                first_error.get_or_insert(error);
                incomplete.insert(path.clone());
            }
            pending.extend(
                entries
                    .iter()
                    .filter(|entry| can_descend(entry))
                    .map(|entry| entry.path.clone()),
            );
            opened.insert(path, entries);
        }
    }
    // Retain depth-first row order independently of directory I/O completion order.
    let mut ordered = Vec::with_capacity(processed.load(Ordering::Relaxed));
    let mut stack = vec![opened[&key.root].iter()];
    while let Some(folder) = stack.last_mut() {
        let Some(entry) = folder.next() else {
            stack.pop();
            continue;
        };
        if ordered.len().is_multiple_of(1_024) {
            progress.check()?;
        }
        ordered.push(entry);
        if can_descend(entry)
            && let Some(child) = opened.get(&entry.path)
        {
            stack.push(child.iter());
        }
    }
    let rows: Vec<_> = if ordered.len() >= super::PARALLEL_THRESHOLD
        && let Some(pool) = directory_pool()
    {
        pool.install(|| {
            ordered
                .into_par_iter()
                .with_min_len(1_024)
                .cloned()
                .collect()
        })
    } else {
        ordered.into_iter().cloned().collect()
    };
    progress.check()?;
    for path in incomplete {
        opened.remove(&path);
    }
    Ok(Snapshot {
        directories: Arc::new(opened),
        rows: rows.into(),
        warning: first_error
            .map(|error| format!("{failures} 件の範囲を検索できませんでした: {error}")),
        memory: progress.memory.into_inner(),
    })
}

fn can_descend(entry: &Entry) -> bool {
    entry.kind == EntryKind::Directory && !entry.metadata.is_reparse_point()
}

fn directory_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = thread::available_parallelism().ok()?.get();
        let workers = cores.saturating_sub(2).clamp(1, 16);
        #[cfg(test)]
        let workers = std::env::var("ALTOVE_TEST_CATALOGUE_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|&count| (1..=workers).contains(&count))
            .unwrap_or(workers);
        if workers < 2 {
            return None;
        }
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("altove-catalogue-read-{index}"))
            .start_handler(|_| super::lower_index_priority())
            .build()
            .ok()
    })
    .as_ref()
}

struct ScanProgress<'a> {
    memory: AtomicUsize,
    processed: &'a AtomicUsize,
    should_stop: &'a (dyn Fn() -> bool + Sync),
    limit: &'a (dyn Fn() -> usize + Sync),
}

impl ScanProgress<'_> {
    fn check(&self) -> Result<(), ScanAbort> {
        if (self.should_stop)() {
            return Err(ScanAbort::Preempted);
        }
        self.check_memory(self.memory.load(Ordering::Relaxed))
    }

    fn check_memory(&self, bytes: usize) -> Result<(), ScanAbort> {
        let limit = (self.limit)();
        if bytes > limit {
            return Err(ScanAbort::MemoryLimit(limit));
        }
        Ok(())
    }

    fn record(&self, bytes: usize, count: usize) -> Result<(), ScanAbort> {
        if (self.should_stop)() {
            return Err(ScanAbort::Preempted);
        }
        let previous = self.memory.fetch_add(bytes, Ordering::Relaxed);
        self.check_memory(previous.saturating_add(bytes))?;
        self.processed.fetch_add(count, Ordering::Relaxed);
        Ok(())
    }
}

fn read_dir(
    path: &Path,
    options: ListingOptions,
    progress: &ScanProgress<'_>,
) -> Result<(Vec<Entry>, Option<io::Error>), ScanAbort> {
    let directory = fs::symlink_metadata(path).and_then(|metadata| {
        if metadata.is_dir() && !is_reparse(&metadata) {
            fs::read_dir(path)
        } else {
            Err(io::Error::other("再解析ポイントは再帰検索の対象外です"))
        }
    });
    let directory = match directory {
        Ok(directory) => directory,
        Err(error) => return Ok((Vec::new(), Some(error))),
    };
    let mut entries = Vec::new();
    let mut first_error = None;
    let mut memory = 0usize;
    for item in directory {
        match item.and_then(|item| Entry::from_dir_entry(&item)) {
            Ok(entry) if options.is_visible(&entry) && !is_cache_path(&entry.path) => {
                memory += entry_memory(&entry);
                entries.push(entry);
                if entries.len().is_multiple_of(128) {
                    progress.record(memory, 128)?;
                    memory = 0;
                }
            }
            Ok(_) => {}
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    progress.record(memory, entries.len() % 128)?;
    Ok((entries, first_error))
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

    #[cfg(test)]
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
                    if memory > memory_limit() {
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

#[cfg(all(test, windows))]
fn path_from_units(units: &[u16]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_wide(units))
}

#[cfg(all(test, not(windows)))]
fn path_from_units(units: &[u16]) -> PathBuf {
    PathBuf::from(String::from_utf16_lossy(units))
}

#[derive(Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
struct StoredDirectory {
    parent: Vec<u16>,
    rows: Vec<StoredEntry>,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
struct StoredEntry {
    name: Vec<u16>,
    kind: u8,
    attributes: u32,
    size: Option<u64>,
    created: Option<i128>,
    modified: Option<i128>,
}

#[cfg(test)]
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

#[cfg(test)]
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

    fn unbounded() -> usize {
        usize::MAX
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let suffix = time_nanos(SystemTime::now());
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "altove-catalogue-{}-{suffix}-{number}",
                std::process::id()
            ));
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
    fn parallel_catalogue_preserves_depth_first_rows_and_resets_progress() {
        let fixture = Fixture::new();
        for number in 0..16 {
            let branch = fixture.0.join(format!("branch-{number}"));
            fs::create_dir_all(branch.join("empty")).unwrap();
            fs::write(branch.join("result.txt"), b"fixture").unwrap();
        }
        let key = Key::new(fixture.0.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(1_000);
        let snapshot = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let mut depth_first = Vec::new();
        let warning = super::super::scan_tree(
            &fixture.0,
            key.options(),
            &AtomicBool::new(false),
            |_, entry| depth_first.push(entry.path),
        );
        assert_eq!(warning, Some(None));
        assert!(
            snapshot
                .rows
                .iter()
                .map(|entry| &entry.path)
                .eq(&depth_first)
        );
        assert_eq!(processed.load(Ordering::Relaxed), 48);
        assert_eq!(snapshot.directories.len(), 33);
    }

    #[test]
    fn catalogue_accepts_exact_limit_and_retries_after_raising_it() {
        let fixture = Fixture::new();
        let result = fixture.0.join("result.txt");
        fs::write(&result, b"fixture").unwrap();
        let scope = Arc::new(Scope::new(Key::new(
            fixture.0.clone(),
            ListingOptions::default(),
        )));
        let directory = fs::read_dir(&fixture.0).unwrap().next().unwrap().unwrap();
        let exact = entry_memory(&Entry::from_dir_entry(&directory).unwrap());
        assert!(rebuild_scope(&scope, &|| false, &|| exact - 1).is_none());
        {
            let mut state = scope.state.lock().unwrap();
            assert_eq!(state.direct, Some(DirectReason::MemoryLimit(exact - 1)));
            assert!(state.reconcile_memory_limit(exact - 1).is_none());
            assert!(state.direct.is_some());
            assert!(state.reconcile_memory_limit(exact).is_none());
            assert!(state.direct.is_none());
        }
        assert!(rebuild_scope(&scope, &|| false, &|| exact).is_some());
        let mut state = scope.state.lock().unwrap();
        assert!(state.reconcile_memory_limit(exact).is_none());
        let evicted = state.reconcile_memory_limit(exact - 1).unwrap();
        assert_eq!(evicted.memory, exact);
        assert_eq!(evicted.rows[0].path, result);
        assert!(state.snapshot.is_none());
        assert_eq!(state.direct, Some(DirectReason::MemoryLimit(exact - 1)));
    }

    #[test]
    fn catalogue_rechecks_a_lower_limit_at_publication() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("result.txt"), b"fixture").unwrap();
        let scope = Arc::new(Scope::new(Key::new(
            fixture.0.clone(),
            ListingOptions::default(),
        )));
        // Lower the limit at publication, after every scan check has passed.
        let limit = || {
            if scope.state.try_lock().is_ok() {
                usize::MAX
            } else {
                0
            }
        };
        assert!(rebuild_scope(&scope, &|| false, &limit).is_none());
        let state = scope.state.lock().unwrap();
        assert!(state.snapshot.is_none());
        assert_eq!(state.direct, Some(DirectReason::MemoryLimit(0)));
    }

    #[test]
    fn interrupted_prewarm_can_be_rebuilt_on_demand() {
        let fixture = Fixture::new();
        let result = fixture.0.join("result.txt");
        fs::write(&result, b"fixture").unwrap();
        let scope = Arc::new(Scope::new(Key::new(
            fixture.0.clone(),
            ListingOptions::default(),
        )));
        assert!(rebuild_scope(&scope, &|| true, &unbounded).is_none());
        mark_dirty(&scope, Dirty::all());
        {
            let state = scope.state.lock().unwrap();
            assert!(state.snapshot.is_none());
            assert!(state.dirty.is_some());
            assert!(state.direct.is_none());
            assert!(!state.queued);
        }
        assert!(rebuild_scope(&scope, &|| false, &unbounded).is_some());
        let state = scope.state.lock().unwrap();
        assert_eq!(state.snapshot.as_ref().unwrap().rows[0].path, result);
    }

    #[test]
    fn catalogue_progress_runs_without_locking_out_the_index_publisher() {
        let scope = Arc::new(Scope::new(Key::new(
            PathBuf::new(),
            ListingOptions::default(),
        )));
        scope.state.lock().unwrap().running = true;
        let cancelled = AtomicBool::new(false);
        let result = read_scope(&scope, &cancelled, &mut |processed| {
            assert_eq!(processed, 0);
            let mut state = scope.state.try_lock().unwrap();
            state.running = false;
            state.dirty = None;
            state.snapshot = Some(Snapshot {
                directories: Arc::new(Directories::new()),
                rows: Arc::from([]),
                warning: None,
                memory: 0,
            });
        });
        assert!(matches!(result, Some(Read::Ready(_, None))));
        assert!(matches!(
            read_scope(&scope, &cancelled, &mut |_| panic!(
                "warm read reported progress"
            )),
            Some(Read::Ready(_, None))
        ));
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
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let original = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        fs::rename(&before, &after).unwrap();
        let event = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(before.clone())
            .add_path(after.clone());
        let changed = classify_change(&root, Ok(event)).unwrap();
        let updated = scan(
            &key,
            Some(&original),
            &changed,
            &processed,
            &|| false,
            &unbounded,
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
    fn catalogue_cold_snapshot_uses_a_live_listing_with_a_stale_disk_manifest() {
        let fixture = Fixture::new();
        let root = fixture.0.join("root");
        let missing = root.join("removed.txt");
        fs::create_dir(&root).unwrap();
        fs::write(&missing, b"fixture").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let original = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let path = fixture.0.join("test.redb");
        let mut disk = Disk {
            db: Database::create(&path).unwrap(),
            path,
        };
        disk.save(&key, &original.directories).unwrap();
        let stored = disk.load(&key).unwrap();
        assert_eq!(stored[&root].as_ref(), original.rows.as_ref());
        fs::remove_file(&missing).unwrap();
        let current = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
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

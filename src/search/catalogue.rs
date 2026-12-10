//! Shared, losslessly persisted directory snapshots for nested searches.

use std::{
    cell::LazyCell,
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rayon::prelude::*;
use roaring::RoaringBitmap;

use super::{
    Coverage, LiveSearchPreview, TreeReadIssues,
    local_directory::{ChildPaths, DirectoryName},
    rows::{
        DirectoryListing, ListingBuilder, OrderedRows, RowLocation, RowRef, directory_key_memory,
    },
};
use crate::browser::{self, Entry, EntryKind, EntryMetadata, ListingOptions};

mod checkpoint;
mod delta;

const MAX_SCOPES: usize = 8;
const MAX_DIRTY_PATHS: usize = 4_096;
const MAX_METADATA_OVERRIDES: usize = 65_536;
const MAX_DIRECTORY_EVENT_ROWS: usize = 2_048;
const MAX_DIRECTORY_EVENT_FOLDERS: usize = 64;
const MAX_DIRECTORY_EVENT_MEMORY: usize = 4 * 1024 * 1024;
const MIN_PARALLEL_DIRTY_LISTINGS: usize = 4;
const PARALLEL_DIRTY_PRIOR_ROWS: usize = 8_192;
const MAX_PARALLEL_DIRTY_MEMORY: usize = 4 * 1024 * 1024;
const MIN_DIRECTORY_RANGE_CHILDREN: usize = 64;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const DEBOUNCE: Duration = Duration::from_millis(75);

pub(super) enum Read {
    Ready(
        Arc<OrderedRows>,
        Coverage,
        Arc<MetadataOverrides>,
        Arc<RowDelta>,
        bool,
    ),
    Direct,
}

pub(super) type MetadataOverrides = HashMap<PathBuf, EntryMetadata>;

#[derive(Clone, Default, PartialEq)]
pub(super) struct RowDelta {
    pub(super) removed: RoaringBitmap,
    pub(super) added: Vec<AddedRow>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct AddedRow {
    pub(super) anchor: usize,
    pub(super) depth: usize,
    pub(super) order: usize,
    pub(super) entry: Entry,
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
}

type DirectoryKey = Arc<Path>;
type Directories = HashMap<DirectoryKey, Arc<DirectoryListing>>;
type DirectoryRanges = HashMap<DirectoryKey, Range<usize>>;

#[derive(Default)]
struct Dirty {
    all: bool,
    dirs: HashSet<PathBuf>,
    subtrees: HashSet<PathBuf>,
    notifications: HashMap<PathBuf, u64>,
}

impl Dirty {
    fn all() -> Self {
        Self {
            all: true,
            ..Self::default()
        }
    }

    fn merge(&mut self, next: Self) {
        if self.all || next.all {
            *self = Self::all();
            return;
        }
        for dir in next.dirs {
            let notification = next.notifications.get(&dir).copied();
            if self.dirs.contains(&dir) {
                match (self.notifications.get_mut(&dir), notification) {
                    (Some(current), Some(next)) => *current = (*current).max(next),
                    _ => {
                        self.notifications.remove(&dir);
                    }
                }
            } else {
                if let Some(notification) = notification {
                    self.notifications.insert(dir.clone(), notification);
                }
                self.dirs.insert(dir);
            }
        }
        self.subtrees.extend(next.subtrees);
        if self.dirs.len() + self.subtrees.len() > MAX_DIRTY_PATHS {
            *self = Self::all();
        }
    }

    fn record_notification(&mut self, sequence: u64) {
        self.notifications
            .extend(self.dirs.iter().cloned().map(|dir| (dir, sequence)));
    }

    fn discard_verified(&mut self, verified: &HashMap<PathBuf, u64>) -> usize {
        if self.all || verified.is_empty() {
            return 0;
        }
        let before = self.dirs.len();
        let notifications = &self.notifications;
        let covered = |parent: &Path| {
            notifications
                .get(parent)
                .zip(verified.get(parent))
                .is_some_and(|(notified, opened)| notified <= opened)
        };
        self.subtrees
            .retain(|path| !path.parent().is_some_and(covered));
        self.dirs.retain(|dir| !covered(dir));
        self.notifications.retain(|dir, _| self.dirs.contains(dir));
        before - self.dirs.len()
    }

    fn contains(&self, path: &Path) -> bool {
        self.dirs.contains(path) || self.covers_subtree(path)
    }

    fn covers_subtree(&self, path: &Path) -> bool {
        self.all
            || (!self.subtrees.is_empty()
                && path
                    .ancestors()
                    .any(|parent| self.subtrees.contains(parent)))
    }
}

#[derive(Clone)]
struct Snapshot {
    directories: Arc<Directories>,
    ranges: Arc<DirectoryRanges>,
    rows: Arc<OrderedRows>,
    metadata: Arc<MetadataOverrides>,
    metadata_memory: usize,
    folder_deltas: Arc<HashMap<PathBuf, RowDelta>>,
    branch_deltas: Arc<HashMap<PathBuf, RowDelta>>,
    delta: Arc<RowDelta>,
    delta_memory: usize,
    coverage: Coverage,
    memory: usize,
    file_identities: Option<Arc<checkpoint::FileIdentities>>,
    restored: bool,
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
    RowCapacity,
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
    notification_sequence: AtomicU64,
    watcher: Mutex<Option<ScopeWatch>>,
    #[cfg(all(windows, feature = "search-perf"))]
    projected_results: ProjectedResults,
    #[cfg(windows)]
    use_generic_watch: AtomicBool,
    preview_pending: AtomicBool,
    preview: Mutex<PreviewSubscription>,
}

#[cfg(all(windows, feature = "search-perf"))]
#[derive(Default)]
struct ProjectedResults(AtomicU64);

#[cfg(all(windows, feature = "search-perf"))]
impl ProjectedResults {
    // The low bit records that at least one result uses the current generation.
    const PUBLISHED: u64 = 1;

    fn generation(&self) -> u64 {
        self.0.load(Ordering::Acquire) & !Self::PUBLISHED
    }

    fn publish(&self, generation: u64) -> bool {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current & !Self::PUBLISHED == generation).then_some(current | Self::PUBLISHED)
            })
            .is_ok()
    }

    fn invalidate(&self) -> bool {
        let previous = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some(current.wrapping_add(2) & !Self::PUBLISHED)
            })
            .unwrap();
        previous & Self::PUBLISHED != 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewOwner {
    Demand,
    #[cfg(all(windows, feature = "search-perf"))]
    Prewarm,
}

#[derive(Default)]
struct PreviewSubscription {
    subscriber: Weak<LiveSearchPreview>,
    owner: Option<PreviewOwner>,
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
            notification_sequence: AtomicU64::new(0),
            watcher: Mutex::new(None),
            #[cfg(all(windows, feature = "search-perf"))]
            projected_results: ProjectedResults::default(),
            #[cfg(windows)]
            use_generic_watch: AtomicBool::new(false),
            preview_pending: AtomicBool::new(false),
            preview: Mutex::new(PreviewSubscription::default()),
        }
    }

    fn start_preview(&self, preview: &Arc<LiveSearchPreview>, owner: PreviewOwner) {
        let mut current = self.preview.lock().unwrap();
        *current = PreviewSubscription {
            subscriber: Arc::downgrade(preview),
            owner: Some(owner),
        };
        self.preview_pending.store(true, Ordering::Release);
    }

    fn stop_preview(&self, preview: &Arc<LiveSearchPreview>, owner: Option<PreviewOwner>) {
        let mut current = self.preview.lock().unwrap();
        if current.subscriber.as_ptr() == Arc::as_ptr(preview)
            && owner.is_none_or(|owner| current.owner == Some(owner))
        {
            *current = PreviewSubscription::default();
            self.preview_pending.store(false, Ordering::Release);
        }
    }

    fn preview_listing<'a>(&self, entries: impl ExactSizeIterator<Item = RowRef<'a>>) {
        if entries.len() == 0 || !self.preview_pending.load(Ordering::Acquire) {
            return;
        }
        let preview = self.preview.lock().unwrap().subscriber.upgrade();
        if let Some(preview) = preview
            && preview.observe(entries)
        {
            self.stop_preview(&preview, None);
            self.ready.notify_all();
        }
    }
}

struct Catalogue {
    scopes: Mutex<HashMap<Key, Arc<Scope>>>,
    jobs: flume::Sender<BuildJob>,
    writes: flume::Sender<Persist>,
    hints: flume::Sender<Persist>,
    prewarm: Mutex<PrewarmQueue>,
    listeners: Mutex<Vec<Listener>>,
    wake_listeners: flume::Sender<()>,
}

#[derive(Default)]
struct PrewarmQueue {
    pending: Option<(Key, PrewarmLease)>,
    #[cfg(all(windows, feature = "search-perf"))]
    active: Option<Key>,
}

impl PrewarmQueue {
    fn has_other_work(&self, key: &Key, jobs: usize) -> bool {
        jobs > 1
            || self
                .pending
                .as_ref()
                .is_none_or(|(pending, _)| pending != key)
    }
}

#[cfg(all(windows, feature = "search-perf"))]
struct ActivePrewarm;

#[cfg(all(windows, feature = "search-perf"))]
impl Drop for ActivePrewarm {
    fn drop(&mut self) {
        catalogue().prewarm.lock().unwrap().active = None;
    }
}

#[derive(Default)]
struct PrewarmLease {
    checkpoint_only: bool,
    #[cfg(all(windows, feature = "search-perf"))]
    fallback: Option<FallbackPrewarm>,
}

#[cfg(all(windows, feature = "search-perf"))]
struct FallbackPrewarm {
    cancelled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    preview: Option<Arc<LiveSearchPreview>>,
}

impl PrewarmLease {
    fn stopped(&self) -> bool {
        #[cfg(all(windows, feature = "search-perf"))]
        {
            self.fallback.as_ref().is_some_and(|fallback| {
                fallback.cancelled.load(Ordering::Relaxed) || fallback.stop.load(Ordering::Relaxed)
            })
        }
        #[cfg(not(all(windows, feature = "search-perf")))]
        false
    }
}

#[cfg(all(windows, feature = "search-perf"))]
struct PrewarmPreview<'a> {
    scope: &'a Scope,
    preview: &'a Arc<LiveSearchPreview>,
}

#[cfg(all(windows, feature = "search-perf"))]
impl<'a> PrewarmPreview<'a> {
    fn start(scope: &'a Scope, preview: &'a Arc<LiveSearchPreview>) -> Option<Self> {
        // Demand registers the foreground preview and waiter under this lock.
        let _state = scope.state.lock().unwrap();
        if scope.waiters.load(Ordering::Relaxed) != 0 {
            return None;
        }
        scope.start_preview(preview, PreviewOwner::Prewarm);
        Some(Self { scope, preview })
    }
}

#[cfg(all(windows, feature = "search-perf"))]
impl Drop for PrewarmPreview<'_> {
    fn drop(&mut self) {
        // The fallback read may now own the same preview Arc.
        self.scope
            .stop_preview(self.preview, Some(PreviewOwner::Prewarm));
    }
}

enum BuildJob {
    Scope(Arc<Scope>),
    Prewarm,
    Flush(flume::Sender<()>, Instant),
}

struct PersistCheckpoint {
    stamp: checkpoint::Stamp,
    identities: Arc<checkpoint::FileIdentities>,
    ranges: Arc<DirectoryRanges>,
}

enum Persist {
    Snapshot {
        key: Key,
        directories: Arc<Directories>,
        partial: bool,
        checkpoint: Option<PersistCheckpoint>,
        revision: u64,
        _pending: PendingSave,
    },
    Stream {
        key: Key,
        pages: flume::Receiver<PackedPages>,
        tail: PackedStreamTail,
        revision: u64,
        _pending: PendingSave,
    },
    MftHint {
        key: Key,
        path: PathBuf,
        revision: u64,
        _pending: PendingSave,
    },
    Flush(flume::Sender<()>),
}

static PENDING_SAVES: AtomicUsize = AtomicUsize::new(0);
const MAX_PENDING_MFT_HINTS: usize = 8;

struct PendingSave;

impl PendingSave {
    fn new() -> Self {
        PENDING_SAVES.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for PendingSave {
    fn drop(&mut self) {
        PENDING_SAVES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) fn saving() -> bool {
    PENDING_SAVES.load(Ordering::Relaxed) != 0
}

const DISK_BATCH_ROWS: usize = 1_024;
const DISK_BATCH_BYTES: usize = 2 * 1024 * 1024;
type PackedPages = Vec<Arc<DirectoryListing>>;
type PackedStreamTail = Arc<Mutex<Option<(PackedPages, bool)>>>;

#[derive(Default)]
struct PackedBatch {
    pages: PackedPages,
    rows: usize,
    bytes: usize,
}

pub(super) struct PackedDiskStream {
    tail: PackedStreamTail,
    pending: Mutex<Option<(flume::Sender<PackedPages>, PackedBatch)>>,
    stopped: AtomicBool,
}

impl PackedDiskStream {
    pub(super) fn start(root: &Path, options: ListingOptions) -> Option<Self> {
        if is_cache_path(root) || !super::disk_index::enabled() {
            return None;
        }
        let (send, pages) = flume::bounded(8);
        let tail = Arc::new(Mutex::new(None));
        let revision = super::disk_index::revision();
        catalogue()
            .writes
            .try_send(Persist::Stream {
                key: Key::new(root.to_path_buf(), options),
                pages,
                tail: tail.clone(),
                revision,
                _pending: PendingSave::new(),
            })
            .ok()?;
        Some(Self {
            tail,
            pending: Mutex::new(Some((send, PackedBatch::default()))),
            stopped: AtomicBool::new(false),
        })
    }

    pub(super) fn record(&self, page: &Arc<DirectoryListing>) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        let Some((send, batch)) = pending.as_mut() else {
            return;
        };
        let bytes = page.memory();
        if bytes > DISK_BATCH_BYTES {
            self.stopped.store(true, Ordering::Relaxed);
            *pending = None;
            return;
        }
        if !batch.pages.is_empty()
            && (batch.rows + page.len() > DISK_BATCH_ROWS || batch.bytes + bytes > DISK_BATCH_BYTES)
        {
            let prepared = std::mem::take(batch);
            if send.try_send(prepared.pages).is_err() {
                self.stopped.store(true, Ordering::Relaxed);
                *pending = None;
                return;
            }
        }
        batch.pages.push(page.clone());
        batch.rows += page.len();
        batch.bytes += bytes;
    }

    pub(super) fn finish(self, partial: bool) {
        if let Some((_send, batch)) = self.pending.into_inner().unwrap() {
            *self.tail.lock().unwrap() = Some((batch.pages, partial));
        }
    }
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
        let (hints, pending_hints) = flume::bounded(MAX_PENDING_MFT_HINTS);
        let writes_from_scan = writes.clone();
        let _ = thread::Builder::new()
            .name("altove-name-index-disk".into())
            .spawn(move || {
                super::lower_index_priority();
                persist_scopes(pending_writes, pending_hints);
            });
        let _ = thread::Builder::new()
            .name("altove-name-index".into())
            .spawn(move || {
                super::lower_index_priority();
                build_scopes(receiver, writes_from_scan);
            });
        let (wake_listeners, updates) = flume::bounded(1);
        let _ = thread::Builder::new()
            .name("altove-index-notify".into())
            .spawn(move || deliver_changes(updates));
        Catalogue {
            scopes: Mutex::new(HashMap::new()),
            jobs,
            writes,
            hints,
            prewarm: Mutex::new(PrewarmQueue::default()),
            listeners: Mutex::new(Vec::new()),
            wake_listeners,
        }
    })
}

pub(super) fn flush_disk(deadline: Instant) -> bool {
    let (send, receive) = flume::bounded(1);
    catalogue()
        .jobs
        .send_deadline(BuildJob::Flush(send, deadline), deadline)
        .is_ok()
        && receive.recv_deadline(deadline).is_ok()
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
    queue_prewarm(Key::new(root, options), PrewarmLease::default());
}

#[cfg(windows)]
pub(super) fn prewarm_checkpoint(root: PathBuf, options: ListingOptions) {
    queue_prewarm(
        Key::new(root, options),
        PrewarmLease {
            checkpoint_only: true,
            ..Default::default()
        },
    );
}

#[cfg(all(windows, feature = "search-perf"))]
pub(super) fn prewarm_fallback(
    root: PathBuf,
    options: ListingOptions,
    cancelled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    preview: Option<Arc<LiveSearchPreview>>,
) {
    let key = Key::new(root, options);
    let existing = catalogue().scopes.lock().unwrap().get(&key).cloned();
    if existing.is_some_and(|scope| {
        let state = scope.state.lock().unwrap();
        state.running || state.queued || state.direct.is_some() || state.dirty.is_none()
    }) {
        return;
    }
    queue_prewarm(
        key,
        PrewarmLease {
            checkpoint_only: false,
            fallback: Some(FallbackPrewarm {
                cancelled,
                stop,
                preview,
            }),
        },
    );
}

fn queue_prewarm(key: Key, lease: PrewarmLease) {
    if lease.stopped() {
        return;
    }
    // Updating the latest intent must not probe a drive on the UI thread.
    let index = catalogue();
    let mut queue = index.prewarm.lock().unwrap();
    if lease.checkpoint_only
        && queue
            .pending
            .as_ref()
            .is_some_and(|(_, pending)| !pending.checkpoint_only)
    {
        return;
    }
    #[cfg(all(windows, feature = "search-perf"))]
    if lease.fallback.is_some() && (queue.pending.is_some() || queue.active.as_ref() == Some(&key))
    {
        return;
    }
    let already_queued = queue.pending.replace((key, lease)).is_some();
    if !already_queued && index.jobs.try_send(BuildJob::Prewarm).is_err() {
        queue.pending = None;
    }
}

fn prewarm_has_other_work(
    receiver: &flume::Receiver<BuildJob>,
    key: &Key,
    checkpoint_only: bool,
) -> bool {
    if receiver.is_empty() {
        return false;
    }
    if !checkpoint_only {
        return true;
    }
    // Toggling or focusing nested search can queue a full prewarm for the
    // same scope. Keep that fallback queued without restarting the decode.
    let queue = catalogue().prewarm.lock().unwrap();
    queue.has_other_work(key, receiver.len())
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
    preview: Option<&Arc<LiveSearchPreview>>,
    progress: &mut impl FnMut(usize),
) -> Option<Read> {
    let Some(scope) = scope_for(Key::new(root.to_owned(), options)) else {
        return Some(Read::Direct);
    };
    read_scope(&scope, cancelled, preview, progress)
}

pub(super) fn ready_entries(root: &Path, options: ListingOptions) -> Option<Arc<OrderedRows>> {
    let key = Key::new(root.to_owned(), options);
    let scope = catalogue().scopes.lock().unwrap().get(&key).cloned()?;
    let state = scope.state.lock().unwrap();
    state
        .snapshot
        .as_ref()
        .filter(|_| !state.running && state.dirty.is_none() && state.direct.is_none())
        .map(|snapshot| snapshot.rows.clone())
}

fn read_scope(
    scope: &Arc<Scope>,
    cancelled: &AtomicBool,
    preview: Option<&Arc<LiveSearchPreview>>,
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
                return Some(Read::Ready(
                    snapshot.rows.clone(),
                    snapshot.coverage.clone(),
                    snapshot.metadata.clone(),
                    snapshot.delta.clone(),
                    snapshot.restored,
                ));
            }
            return Some(Read::Direct);
        }
        demand.get_or_insert_with(|| Demand::new(scope, preview));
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

struct Demand<'a> {
    scope: &'a Scope,
    preview: Option<&'a Arc<LiveSearchPreview>>,
}

impl<'a> Demand<'a> {
    fn new(scope: &'a Scope, preview: Option<&'a Arc<LiveSearchPreview>>) -> Self {
        if let Some(preview) = preview {
            scope.start_preview(preview, PreviewOwner::Demand);
        }
        scope.waiters.fetch_add(1, Ordering::Relaxed);
        scope.ready.notify_all();
        Self { scope, preview }
    }
}

impl Drop for Demand<'_> {
    fn drop(&mut self) {
        if let Some(preview) = self.preview {
            self.scope.stop_preview(preview, Some(PreviewOwner::Demand));
        }
        self.scope.waiters.fetch_sub(1, Ordering::Relaxed);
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

fn mark_dirty(scope: &Arc<Scope>, mut dirty: Dirty) {
    let notify = {
        let mut state = scope.state.lock().unwrap();
        let notify = state.snapshot.is_some() && state.dirty.is_none() && !state.running;
        #[cfg(all(windows, feature = "search-perf"))]
        let notify = scope.projected_results.invalidate() || notify;
        if !dirty.dirs.is_empty() {
            let sequence = scope.notification_sequence.fetch_add(1, Ordering::AcqRel) + 1;
            dirty.record_notification(sequence);
        }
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

enum ScopeWatch {
    Generic {
        _watch: RecommendedWatcher,
    },
    #[cfg(windows)]
    Filtered {
        watch: super::filtered_watch::Watch,
        _parent: Option<RecommendedWatcher>,
    },
}

fn watch(scope: &Arc<Scope>) -> notify::Result<ScopeWatch> {
    #[cfg(windows)]
    if !scope.use_generic_watch.load(Ordering::Relaxed) {
        #[cfg(any(test, feature = "search-perf"))]
        let override_watch = std::env::var_os("ALTOVE_TEST_GENERIC_SEARCH_WATCH").is_some();
        #[cfg(not(any(test, feature = "search-perf")))]
        let override_watch = false;
        if !override_watch {
            if let Some(watch) = filtered_watch(scope) {
                return Ok(watch);
            }
            scope.use_generic_watch.store(true, Ordering::Relaxed);
        }
    }
    notify_watch(scope, true).map(|watch| ScopeWatch::Generic { _watch: watch })
}

#[cfg(windows)]
fn filtered_watch(scope: &Arc<Scope>) -> Option<ScopeWatch> {
    let parent = if scope_parent(&scope.key.root).is_some() {
        Some(notify_watch(scope, false).ok()?)
    } else {
        None
    };
    let weak = Arc::downgrade(scope);
    let watch = super::filtered_watch::Watch::start(&scope.key.root, move |event| {
        let Some(scope) = weak.upgrade() else { return };
        let Some(event) = event else {
            scope.use_generic_watch.store(true, Ordering::Relaxed);
            mark_dirty(&scope, Dirty::all());
            return;
        };
        let root = &scope.key.root;
        if let Some(dirty) = classify_paths(
            root,
            event.paths.into_iter().map(|path| root.join(path)),
            event.subtree,
        ) {
            mark_dirty(&scope, dirty);
        }
    })?;
    if catalogue_timing().is_some() {
        eprintln!("altove_perf search_catalogue_watch filtered");
    }
    Some(ScopeWatch::Filtered {
        watch,
        _parent: parent,
    })
}

fn scope_parent(root: &Path) -> Option<&Path> {
    root.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

fn notify_watch(scope: &Arc<Scope>, recursive: bool) -> notify::Result<RecommendedWatcher> {
    let weak = Arc::downgrade(scope);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Some(scope) = weak.upgrade()
            && let Some(dirty) = classify_change(&scope.key.root, event)
        {
            mark_dirty(&scope, dirty);
        }
    })?;
    if recursive {
        watcher.watch(&scope.key.root, RecursiveMode::Recursive)?;
    }
    if let Some(parent) = scope_parent(&scope.key.root) {
        let result = watcher.watch(parent, RecursiveMode::NonRecursive);
        if !recursive {
            result?;
        }
    }
    Ok(watcher)
}

#[cfg(windows)]
fn drain_filtered_watch(scope: &Arc<Scope>) {
    let drained = match scope.watcher.lock().unwrap().as_ref() {
        Some(ScopeWatch::Filtered { watch, .. }) => watch.drain(),
        _ => true,
    };
    if !drained {
        scope.use_generic_watch.store(true, Ordering::Relaxed);
        mark_dirty(scope, Dirty::all());
    }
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
    if event.need_rescan() {
        return Some(Dirty::all());
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return None;
    }
    if event.paths.is_empty() {
        return Some(Dirty::all());
    }
    classify_paths(root, event.paths, true)
}

fn classify_paths(
    root: &Path,
    paths: impl IntoIterator<Item = PathBuf>,
    verify_subtree: bool,
) -> Option<Dirty> {
    let mut dirty = Dirty::default();
    for path in paths {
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
            if verify_subtree {
                // Attributes, ACL and topology can change what is visible below it.
                dirty.subtrees.insert(path);
            }
        }
    }
    (!dirty.dirs.is_empty()).then_some(dirty)
}

fn build_scopes(receiver: flume::Receiver<BuildJob>, writes: flume::Sender<Persist>) {
    while let Ok(job) = receiver.recv() {
        #[cfg(all(windows, feature = "search-perf"))]
        let mut _active_prewarm = None;
        let (scope, speculative) = match job {
            BuildJob::Scope(scope) => (scope, None),
            BuildJob::Flush(done, deadline) => {
                let _ = writes.send_deadline(Persist::Flush(done), deadline);
                continue;
            }
            BuildJob::Prewarm => {
                let pending = {
                    let mut queue = catalogue().prewarm.lock().unwrap();
                    let pending = queue.pending.take();
                    #[cfg(all(windows, feature = "search-perf"))]
                    if let Some((key, _)) = &pending {
                        queue.active = Some(key.clone());
                        _active_prewarm = Some(ActivePrewarm);
                    }
                    pending
                };
                let Some((key, lease)) = pending else {
                    continue;
                };
                if lease.stopped() || !receiver.is_empty() {
                    continue;
                }
                #[cfg(windows)]
                if lease.checkpoint_only
                    && (!super::resident_watch::enabled()
                        || !super::disk_index::has_catalogue_checkpoint(&key.root, key.options()))
                {
                    continue;
                }
                let Some(scope) = scope_for(key) else {
                    continue;
                };
                let mut state = scope.state.lock().unwrap();
                let evicted = state.reconcile_memory_limit(memory_limit());
                if state.dirty.is_none()
                    || state.direct.is_some()
                    || state.queued
                    || (lease.checkpoint_only && state.snapshot.is_some())
                {
                    drop(state);
                    if evicted.is_some() {
                        close_limited_watcher(&scope);
                    }
                    continue;
                }
                drop(state);
                (scope, Some(lease))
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
        if speculative.as_ref().is_some_and(|lease| lease.stopped())
            && scope.waiters.load(Ordering::Relaxed) == 0
        {
            continue;
        }
        #[cfg(all(windows, feature = "search-perf"))]
        let prewarm_preview = speculative
            .as_ref()
            .filter(|lease| !lease.stopped())
            .and_then(|lease| lease.fallback.as_ref())
            .and_then(|fallback| fallback.preview.as_ref())
            .and_then(|preview| PrewarmPreview::start(&scope, preview));
        let checkpoint_only = speculative
            .as_ref()
            .is_some_and(|lease| lease.checkpoint_only);
        let preempt = || {
            speculative.as_ref().is_some_and(|lease| {
                scope.waiters.load(Ordering::Relaxed) == 0
                    && (lease.stopped()
                        || prewarm_has_other_work(&receiver, &scope.key, checkpoint_only))
            })
        };
        #[cfg(all(windows, feature = "search-perf"))]
        if speculative
            .as_ref()
            .is_some_and(|lease| lease.fallback.is_some())
            && !preempt()
        {
            eprintln!("altove_perf search_mft_fallback_started");
        }
        let write = rebuild_scope(&scope, &preempt, &memory_limit, checkpoint_only);
        #[cfg(all(windows, feature = "search-perf"))]
        drop(prewarm_preview);
        if let Some(write) = write {
            // A pending pair of C: snapshots can retain gigabytes of rows.
            let _ = writes.try_send(write);
        }
        let mut scopes = catalogue().scopes.lock().unwrap();
        trim(&mut scopes, Some(&scope.key), MAX_SCOPES, memory_limit());
    }
}

fn persist_scopes(receiver: flume::Receiver<Persist>, hints: flume::Receiver<Persist>) {
    loop {
        let next = receiver.try_recv().ok().or_else(|| {
            flume::Selector::new()
                .recv(&receiver, Result::ok)
                .recv(&hints, Result::ok)
                .wait()
        });
        let Some(write) = next else { break };
        if let Persist::Flush(done) = write {
            for hint in hints.try_iter().take(MAX_PENDING_MFT_HINTS) {
                persist_and_report(hint);
            }
            let _ = done.try_send(());
        } else {
            persist_and_report(write);
        }
    }
}

fn persist_and_report(write: Persist) {
    if let Err(error) = persist(write) {
        eprintln!("Altove name index: {error}");
    }
}

pub(super) fn save_mft_hint(root: &Path, options: ListingOptions, path: PathBuf, revision: u64) {
    if !super::disk_index::enabled() || super::disk_index::revision() != revision {
        return;
    }
    let _ = catalogue().hints.try_send(Persist::MftHint {
        key: Key::new(root.to_owned(), options),
        path,
        revision,
        _pending: PendingSave::new(),
    });
}

fn persist(write: Persist) -> Result<(), String> {
    match write {
        Persist::Flush(done) => {
            let _ = done.try_send(());
        }
        Persist::Snapshot {
            key,
            directories,
            partial,
            checkpoint,
            revision,
            _pending,
        } => {
            if checkpoint.is_none() && super::disk_index::has_scope(&key.root, key.options()) {
                return Ok(());
            }
            if let Some(mut build) =
                super::disk_index::Build::begin_at(&key.root, key.options(), revision)?
            {
                let started = Instant::now();
                for entries in directories.values() {
                    build.push_rows(entries.iter())?;
                }
                if let Some(checkpoint) = checkpoint {
                    let Some(mut build) = build.ensure_preview(partial)? else {
                        return Ok(());
                    };
                    let header =
                        serde_json::to_vec(&checkpoint.stamp).map_err(|error| error.to_string())?;
                    let saved = build.save_catalogue(
                        &header,
                        checkpoint::pages(
                            &key.root,
                            &directories,
                            &checkpoint.identities,
                            &checkpoint.ranges,
                        ),
                    )?;
                    build.finish(partial)?;
                    if saved && std::env::var_os("ALTOVE_PERF").is_some() {
                        eprintln!(
                            "altove_perf search_checkpoint_saved {:.3} {}",
                            started.elapsed().as_secs_f64() * 1_000.0,
                            directories.len()
                        );
                    }
                } else {
                    build.finish(partial)?;
                }
            }
        }
        Persist::Stream {
            key,
            pages,
            tail,
            revision,
            _pending,
        } => {
            if super::disk_index::has_scope(&key.root, key.options()) {
                return Ok(());
            }
            if let Some(mut build) =
                super::disk_index::Build::begin_at(&key.root, key.options(), revision)?
            {
                for batch in pages {
                    for page in batch {
                        build.push_rows(page.iter())?;
                    }
                }
                if let Some((pages, partial)) = tail.lock().unwrap().take() {
                    for page in pages {
                        build.push_rows(page.iter())?;
                    }
                    build.finish(partial)?;
                }
            }
        }
        Persist::MftHint {
            key,
            path,
            revision,
            _pending,
        } => super::disk_index::save_mft_hint(&key.root, key.options(), revision, &path)?,
    }
    Ok(())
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
    checkpoint_only: bool,
) -> Option<Persist> {
    let disk_revision = super::disk_index::revision();
    let (mut dirty, previous) = {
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
    // Both watchers are armed before the first live listing. The saved worker
    // cursor predates the listings, so replay may recheck work but never skips it.
    let resident = (watch_ready
        && !checkpoint_only
        && (previous.is_none() || dirty.all)
        && super::disk_index::enabled())
    .then(|| super::resident_watch::register(&scope.key.root))
    .flatten()
    .map(|watch| (watch, super::journal::position(&scope.key.root)));
    let mut coverage = ScanCoverage {
        scope,
        verified: HashMap::new(),
        capture_ids: checkpoint_only
            || resident.is_some()
            || previous
                .as_ref()
                .is_some_and(|snapshot| snapshot.file_identities.is_some()),
        relisted: AtomicUsize::new(0),
        relist_limit: None,
    };
    let snapshot = (watch_ready || checkpoint_only).then(|| {
        if watch_ready && previous.is_none() && (resident.is_some() || checkpoint_only) {
            let elapsed = Instant::now();
            let preempted = AtomicBool::new(false);
            let stop_restore = || {
                if preempt() {
                    preempted.store(true, Ordering::Relaxed);
                }
                preempted.load(Ordering::Relaxed)
            };
            let restored = restore_catalogue(scope, &stop_restore, limit, &mut coverage);
            if preempted.load(Ordering::Relaxed) {
                // A foreground request may arrive while workers are yielding.
                // Retry the checkpoint with that demand before starting a walk.
                return Err(ScanAbort::Preempted);
            }
            if std::env::var_os("ALTOVE_PERF").is_some() {
                let event = if restored.is_some() {
                    "search_checkpoint_restored"
                } else {
                    "search_checkpoint_fallback"
                };
                eprintln!(
                    "altove_perf {event} {:.3} {}",
                    elapsed.elapsed().as_secs_f64() * 1_000.0,
                    coverage.relisted.load(Ordering::Relaxed)
                );
            }
            if let Some(restored) = restored {
                return Ok(restored);
            }
            coverage.verified.clear();
            coverage.relist_limit = None;
            coverage.relisted.store(0, Ordering::Relaxed);
        }
        if checkpoint_only {
            // Retain the dirty request so demand can perform the ordinary walk.
            return Err(ScanAbort::Preempted);
        }
        if let Some(previous) = previous.as_ref()
            && !dirty.all
            && previous.memory <= limit()
            && let Some(updated) =
                reconcile_listings(&scope.key, previous, &mut dirty, preempt, limit)?
        {
            return Ok(updated);
        }
        #[cfg(not(test))]
        let confirm_notifications = true;
        #[cfg(test)]
        let confirm_notifications =
            std::env::var_os("ALTOVE_TEST_REPLAY_VERIFIED_NOTIFICATIONS").is_none();
        scan_with_coverage(
            &scope.key,
            previous.as_ref(),
            &dirty,
            &scope.processed,
            preempt,
            limit,
            confirm_notifications.then_some(&mut coverage),
        )
    });
    // Drain both native streams before treating a shallow metadata pass as
    // complete. Their callbacks must be able to acquire scope state here.
    #[cfg(windows)]
    if snapshot.as_ref().is_some_and(Result::is_ok) {
        drain_filtered_watch(scope);
    }
    let mut state = scope.state.lock().unwrap();
    state.running = false;
    let current_limit = limit();
    let retry = matches!(snapshot, Some(Err(ScanAbort::Preempted)))
        || matches!(snapshot, Some(Err(ScanAbort::MemoryLimit(attempted))) if attempted < current_limit);
    #[cfg(feature = "search-perf")]
    if checkpoint_only && retry && super::search_performance_trace() {
        eprintln!("altove_perf search_checkpoint_prewarm unavailable");
    }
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
        Some(Err(ScanAbort::RowCapacity)) => Err(DirectReason::RowCapacity),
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
    if let Some(pending) = state.dirty.as_mut() {
        let _confirmed = pending.discard_verified(&coverage.verified);
        #[cfg(test)]
        if _confirmed > 0 && std::env::var_os("ALTOVE_TEST_TRACE_NAME_INDEX").is_some() {
            eprintln!("catalogue notifications already covered: {_confirmed} directories");
        }
        if !pending.all && pending.dirs.is_empty() && pending.subtrees.is_empty() {
            state.dirty = None;
        }
    }
    #[cfg(test)]
    if std::env::var_os("ALTOVE_TEST_TRACE_NAME_INDEX").is_some() {
        let reused_rows = previous
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(&snapshot.rows, &previous.rows));
        eprintln!(
            "catalogue rows {}, reused {}, overrides {}, delta rows {}, dirty dirs {}, dirty subtrees {}, full {}",
            snapshot.rows.len(),
            reused_rows,
            snapshot.metadata.len(),
            snapshot.delta.row_count(),
            dirty.dirs.len(),
            dirty.subtrees.len(),
            dirty.all,
        );
    }
    state.snapshot = Some(snapshot);
    #[cfg(feature = "search-perf")]
    if checkpoint_only && super::search_performance_trace() {
        let status = if state.dirty.is_none() {
            "ready"
        } else {
            "pending"
        };
        eprintln!("altove_perf search_checkpoint_prewarm {status}");
    }
    let persist = state
        .snapshot
        .as_ref()
        .filter(|snapshot| {
            previous
                .as_ref()
                .is_none_or(|previous| !Arc::ptr_eq(&snapshot.rows, &previous.rows))
        })
        .filter(|snapshot| {
            super::disk_index::enabled()
                && snapshot.directories.contains_key(scope.key.root.as_path())
                // Saved listings must include every change before the new watch cursor.
                && snapshot.can_save_listings()
                && (previous.is_none() || dirty.all)
        })
        .map(|snapshot| Persist::Snapshot {
            key: scope.key.clone(),
            directories: snapshot.directories.clone(),
            partial: snapshot.coverage.is_partial(),
            checkpoint: resident.and_then(|(watch, journal)| {
                u32::try_from(snapshot.rows.len()).ok()?;
                Some(PersistCheckpoint {
                    stamp: checkpoint::Stamp::new(snapshot, watch, journal),
                    identities: snapshot.file_identities.clone()?,
                    ranges: snapshot.ranges.clone(),
                })
            }),
            revision: disk_revision,
            _pending: PendingSave::new(),
        });
    enqueue(scope, &mut state);
    drop(state);
    scope.ready.notify_all();
    persist
}

#[cfg(all(windows, feature = "search-perf"))]
pub(super) fn project_saved_names(
    root: &Path,
    options: ListingOptions,
    plan: &super::MatchPlan,
    cancelled: &AtomicBool,
) -> Option<super::Outcome> {
    use super::{disk_index, journal, local_directory, preview_index, resident_watch};

    let stop = || cancelled.load(Ordering::Relaxed);
    if stop() || !resident_watch::enabled() || ready_entries(root, options).is_some() {
        return None;
    }

    let memory = memory_limit();
    let mut gate = "database";
    let outcome = (|| {
        let (cursor, volume_cursor, root_identity, stored) =
            disk_index::load_catalogue(root, options, memory / 2, stop, |header, pages| {
                gate = "stamp";
                // The saved resident memory estimate does not describe this reader.
                let Some(stamp) = checkpoint::Stamp::parse(header, usize::MAX) else {
                    return Ok(None);
                };
                gate = "leaf_watch";
                let Some((cursor, parents)) =
                    resident_watch::verified_leaf_changes(root, &stamp.watch)
                else {
                    return Ok(None);
                };
                let mut parents: HashSet<_> = parents.into_iter().collect();
                gate = "journal_history";
                let (Some(written), Some(volume_cursor)) = (stamp.journal, journal::position(root))
                else {
                    return Ok(None);
                };
                if !journal::history_covers(root, written, volume_cursor) {
                    return Ok(None);
                }
                gate = "leaf_parent_unavailable";
                let (root_identity, dirty_root) = if parents.is_empty() {
                    (None, false)
                } else {
                    if parents.len() > 64 {
                        return Ok(None);
                    }
                    let Some(identity) = local_directory::mft_scope_identity(root) else {
                        return Ok(None);
                    };
                    (Some(identity), parents.remove(&identity.1))
                };
                gate = "scan";
                Ok(
                    checkpoint::projection::scan(root, &stamp, pages, plan, &parents, memory / 2)?
                        .map(|mut stored| {
                            if dirty_root && let Some((_, id)) = root_identity {
                                stored.selected_parents.insert(id, PathBuf::new());
                            }
                            (cursor, volume_cursor, root_identity, stored)
                        }),
                )
            })
            .ok()??;

        let leaf_parent_count = stored.selected_parents.len();
        if let Some((volume, _)) = root_identity {
            // A file-name event may carry an 8.3 name. Check each parent's
            // current listing for possible hits without using that spelling.
            let mut remaining = 32_768;
            for (&id, relative) in &stored.selected_parents {
                gate = "leaf_parent_unavailable";
                let matched = projection_parent_has_match(
                    &root.join(relative),
                    (volume, id),
                    options,
                    plan,
                    &mut remaining,
                    &stop,
                )?;
                gate = "leaf_parent_match";
                if matched {
                    return None;
                }
            }
            // A relist may shift native entry ordinals. Distinct scores are
            // enough to retain rank without relying on those ordinals.
            gate = "leaf_order";
            if stored
                .candidates
                .windows(2)
                .any(|pair| pair[0].score == pair[1].score)
            {
                return None;
            }
        }

        gate = "denied_frontier";
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &AtomicUsize::new(0),
            should_stop: &stop,
            limit: &|| memory / 2,
        };
        let mut dirty = Dirty::default();
        probe_denied_frontiers(
            &stored.denied,
            options,
            &progress,
            &AtomicUsize::new(0),
            &mut dirty,
        )
        .ok()?;
        if !dirty.subtrees.is_empty() {
            return None;
        }

        gate = "candidate_changed";
        let mut entries = Vec::with_capacity(stored.candidates.len());
        let mut matcher = plan.matcher();
        for candidate in stored.candidates {
            let entry = preview_index::verify(root, &candidate.relative, options, &stop)?;
            if entry.kind != candidate.kind
                || entry.metadata.attributes != candidate.attributes
                || local_directory::file_id(&entry.path) != Some(candidate.id)
                || matcher.score(&entry.name.to_string_lossy()) != Some(candidate.score)
            {
                return None;
            }
            entries.push(entry);
        }

        gate = "live_watch";
        let scope = scope_for(Key::new(root.to_owned(), options))?;
        let generation = {
            let mut watcher = scope.watcher.lock().unwrap();
            if watcher.is_none() {
                *watcher = watch(&scope).ok();
            }
            watcher.as_ref()?;
            scope.projected_results.generation()
        };

        gate = "leaf_journal";
        if !journal::leaf_parent_changes(root, volume_cursor, journal::position(root)?, stop)?
            .is_empty()
        {
            return None;
        }
        gate = "leaf_changed_during_scan";
        let (_, parents) = resident_watch::verified_leaf_changes(root, &cursor)?;
        if !parents.is_empty() {
            return None;
        }
        gate = "live_watch_changed";
        if stop() || !scope.projected_results.publish(generation) {
            return None;
        }
        if super::search_performance_trace() {
            eprintln!("altove_perf search_checkpoint_projection_leaf_parents {leaf_parent_count}");
        }
        Some(super::Outcome {
            entries,
            coverage: Coverage {
                denied: stored.denied.len(),
                warning: None,
            },
            ..Default::default()
        })
    })();
    if outcome.is_none() && super::search_performance_trace() && !stop() {
        eprintln!("altove_perf search_checkpoint_projection_declined {gate}");
    }
    outcome
}

#[cfg(all(windows, feature = "search-perf"))]
fn projection_parent_has_match(
    path: &Path,
    expected: (u64, u64),
    options: ListingOptions,
    plan: &super::MatchPlan,
    remaining: &mut usize,
    stop: &impl Fn() -> bool,
) -> Option<bool> {
    if stop() {
        return None;
    }
    let mut listing = super::local_directory::read_mft_candidate_identified(path).ok()?;
    if listing.mft_candidate_directory_identity() != Some(expected) {
        return None;
    }
    let mut matcher = plan.matcher();
    while !stop() {
        let Some(row) = listing.next_identified() else {
            return Some(false);
        };
        *remaining = remaining.checked_sub(1)?;
        let (entry, _) = row.ok()?;
        if super::visible_tree_entry(&entry, options)
            && matcher.score(&entry.name.to_string_lossy()).is_some()
        {
            return Some(true);
        }
    }
    None
}

fn restore_catalogue(
    scope: &Arc<Scope>,
    preempt: &(dyn Fn() -> bool + Sync),
    limit: &(dyn Fn() -> usize + Sync),
    coverage: &mut ScanCoverage<'_>,
) -> Option<Snapshot> {
    let trace = std::env::var_os("ALTOVE_PERF").is_some();
    let started = Instant::now();
    let root = &scope.key.root;
    let mut gate = "database";
    let saved = super::disk_index::load_catalogue(
        root,
        scope.key.options(),
        limit(),
        preempt,
        |header, pages| {
            gate = "header";
            let Some(stamp) = checkpoint::Stamp::parse(header, limit()) else {
                return Ok(None);
            };
            gate = "watch";
            let Some((cursor, paths)) = super::resident_watch::changes(root, &stamp.watch) else {
                return Ok(None);
            };
            gate = "decode";
            Ok(checkpoint::restore(root, &stamp, pages, preempt, limit)?
                .map(|snapshot| (stamp, cursor, paths, snapshot)))
        },
    );
    let Some((stamp, mut cursor, mut paths, mut snapshot)) = saved.ok().flatten() else {
        if trace {
            eprintln!("altove_perf search_checkpoint_unavailable {gate}");
        }
        return None;
    };
    coverage.relist_limit = Some((snapshot.directories.len() / 8).max(MAX_DIRTY_PATHS));
    if trace {
        eprintln!(
            "altove_perf search_checkpoint_decoded {:.3} {}",
            started.elapsed().as_secs_f64() * 1_000.0,
            snapshot.directories.len()
        );
        if !snapshot.ranges.is_empty() {
            eprintln!(
                "altove_perf search_checkpoint_order_ready {} {}",
                snapshot.ranges.len(),
                snapshot.rows.len()
            );
        }
    }
    let mut journal = stamp.journal;
    for attempt in 0..2 {
        let probe_count = AtomicUsize::new(if attempt == 0 {
            stamp.rows
        } else {
            snapshot.rows.len()
        });
        let probe = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &probe_count,
            should_stop: preempt,
            limit,
        };
        let notifications = paths.len();
        let Some(mut dirty) = restored_dirty(&scope.key, &snapshot, paths, journal.take(), &probe)
        else {
            if trace {
                eprintln!(
                    "altove_perf search_checkpoint_replay_rejected {attempt} {notifications}"
                );
            }
            return None;
        };
        if attempt == 0 {
            // A formerly denied folder can become listable without a visible
            // child notification. Always attempt these frontier opens again.
            probe_denied_frontiers(
                &snapshot.file_identities.as_ref()?.denied,
                scope.key.options(),
                &probe,
                &coverage.relisted,
                &mut dirty,
            )
            .ok()?;
            if dirty.dirs.len() + dirty.subtrees.len() > MAX_DIRTY_PATHS {
                return None;
            }
        } else if dirty.dirs.is_empty() && dirty.subtrees.is_empty() {
            return Some(snapshot);
        } else if let Some(updated) =
            reconcile_listings(&scope.key, &snapshot, &mut dirty, preempt, limit).ok()?
        {
            snapshot = updated;
            let (_, remaining) = super::resident_watch::changes(root, &cursor)?;
            if !remaining.is_empty() {
                let late = restored_dirty(&scope.key, &snapshot, remaining, None, &probe)?;
                if !late.dirs.is_empty() || !late.subtrees.is_empty() {
                    mark_dirty(scope, late);
                }
            }
            return Some(snapshot);
        }
        if trace {
            eprintln!(
                "altove_perf search_checkpoint_dirty {attempt} {notifications} {} {}",
                dirty.dirs.len(),
                dirty.subtrees.len()
            );
            if attempt == 0 && std::env::var_os("ALTOVE_CHECKPOINT_PROFILE_BRANCHES").is_some() {
                for path in dirty
                    .subtrees
                    .iter()
                    .filter(|path| snapshot.directories.contains_key(path.as_path()))
                    .take(16)
                {
                    let count = snapshot
                        .directories
                        .keys()
                        .filter(|child| child.starts_with(path))
                        .count();
                    eprintln!(
                        "altove_perf search_checkpoint_branch {count} {}",
                        path.strip_prefix(root).unwrap_or(path).display()
                    );
                }
            }
        }
        let mut updated = None;
        if attempt == 0 && (!snapshot.ranges.is_empty() || dirty.subtrees.is_empty()) {
            if snapshot.ranges.is_empty() {
                let inaccessible = snapshot
                    .file_identities
                    .as_ref()?
                    .denied
                    .iter()
                    .map(|(path, &error)| (path.clone(), io::Error::from_raw_os_error(error)))
                    .collect();
                let layout =
                    directory_layout(root, &snapshot.directories, &inaccessible, &probe).ok()?;
                snapshot.ranges = layout.ranges;
                snapshot.rows = layout.rows;
                snapshot.coverage = layout.coverage;
            }
            if snapshot.rows.len() != stamp.rows {
                return None;
            }
            coverage
                .relisted
                .fetch_add(dirty.dirs.len(), Ordering::Relaxed);
            updated = reconcile_listings(&scope.key, &snapshot, &mut dirty, preempt, limit).ok()?;
            if updated.is_none() {
                snapshot.ranges = Arc::default();
                snapshot.rows = Arc::default();
            }
        }
        snapshot = if let Some(updated) = updated {
            updated
        } else {
            scan_with_coverage(
                &scope.key,
                Some(&snapshot),
                &dirty,
                &scope.processed,
                preempt,
                limit,
                Some(coverage),
            )
            .ok()?
        };
        // Keep the app's watcher active too: notifications arriving after
        // this read continue through normal scope invalidation and refresh.
        let (next, remaining) = super::resident_watch::changes(root, &cursor)?;
        if remaining.is_empty() {
            return Some(snapshot);
        }
        if attempt == 1 {
            let late = restored_dirty(&scope.key, &snapshot, remaining, None, &probe)?;
            if !late.dirs.is_empty() || !late.subtrees.is_empty() {
                mark_dirty(scope, late);
            }
            return Some(snapshot);
        }
        cursor = next;
        paths = remaining;
    }
    None
}

fn probe_denied_frontiers(
    denied: &HashMap<PathBuf, i32>,
    options: ListingOptions,
    progress: &ScanProgress<'_>,
    relisted: &AtomicUsize,
    dirty: &mut Dirty,
) -> Result<(), ScanAbort> {
    if denied.is_empty() {
        return Ok(());
    }
    let started = catalogue_timing();
    let needs_relist = |path: &Path| {
        progress.check()?;
        relisted.fetch_add(1, Ordering::Relaxed);
        let (rows, error) = read_dir(path, options, progress)?;
        Ok(!rows.is_empty()
            || error.is_none_or(|error| error.kind() != io::ErrorKind::PermissionDenied))
    };
    let mut apply = |path: &PathBuf, changed| {
        if changed {
            dirty.subtrees.insert(path.clone());
        } else {
            dirty.subtrees.remove(path);
        }
    };
    let pool = (denied.len() >= MIN_PARALLEL_DIRTY_LISTINGS)
        .then(directory_pool)
        .flatten();
    if let Some(pool) = pool {
        // A denied frontier has no indexed descendants, so no probe depends on another.
        let probes = pool.install(|| {
            denied
                .par_iter()
                .map(|(path, _)| needs_relist(path).map(|changed| (path, changed)))
                .collect::<Result<Vec<_>, ScanAbort>>()
        })?;
        for (path, changed) in probes {
            apply(path, changed);
        }
    } else {
        for path in denied.keys() {
            apply(path, needs_relist(path)?);
        }
    }
    if let Some(started) = started {
        eprintln!(
            "altove_perf search_checkpoint_denied_frontiers {:.3} {} {}",
            elapsed_ms(started),
            denied.len(),
            u8::from(pool.is_some()),
        );
    }
    Ok(())
}

fn restored_dirty(
    key: &Key,
    base: &Snapshot,
    paths: Vec<super::resident_watch::WatchChange>,
    journal: Option<super::journal::Position>,
    progress: &ScanProgress<'_>,
) -> Option<Dirty> {
    let root = &key.root;
    let identities = base.file_identities.as_ref()?;
    let mut dirty = Dirty::default();
    let mut changed_ids = HashMap::<u64, IdentityChange>::new();
    let mut live_names = Vec::new();
    let mut verified_ancestors = HashMap::new();
    for change in paths {
        let path = change.path;
        if is_cache_path(&path) {
            continue;
        }
        if &path == root || !path.starts_with(root) {
            return None;
        }
        if let Some(owner) = base.branch_owner(&path) {
            dirty.dirs.insert(owner.to_owned());
            let is_saved = path
                .parent()
                .and_then(|parent| base.directories.get(parent))
                .is_some_and(|listing| find_listed_path(listing, &path).is_some());
            if !is_saved {
                // New branch rows have no saved identity. Resolve the live
                // entry before reusing possible hard-link aliases elsewhere.
                let id = super::local_directory::file_id(&path)?;
                changed_ids.entry(id).or_default().relist_parent = true;
                live_names.push((id, path.clone()));
            }
        }
        if let Some(frontier) = path
            .ancestors()
            .find(|parent| identities.denied.contains_key(*parent))
        {
            // This branch already needs a live permission check. Descendant
            // events do not require re-walking its accessible siblings.
            dirty.subtrees.insert(frontier.to_owned());
            continue;
        }
        let parent = path.parent()?;
        if let Some(entries) = base.directories.get(parent) {
            dirty.dirs.insert(parent.to_owned());
            if let Some(index) = find_listed_path(entries, &path) {
                let id = *identities.files.get(parent)?.get(index)?;
                changed_ids.entry(id).or_default().relist_parent = true;
                if change.subtree && entries.get(index).is_some_and(row_can_descend) {
                    dirty.subtrees.insert(path);
                }
                continue;
            }
            if let Ok(metadata) = fs::symlink_metadata(&path) {
                let id = super::local_directory::file_id(&path)?;
                changed_ids.entry(id).or_default().relist_parent = true;
                if !metadata.is_dir() {
                    live_names.push((id, path.clone()));
                }
                if change.subtree && metadata.is_dir() {
                    // Resolve aliases using the old directory IDs. A genuinely
                    // new path is discovered by re-opening its parent and has
                    // no saved listing that could be reused under that name.
                    for (entry, old_id) in entries.iter().zip(identities.files.get(parent)?.iter())
                    {
                        if *old_id == id
                            && let Some(path) = traversable_path(entry)
                        {
                            dirty.subtrees.insert(path.to_owned());
                        }
                    }
                }
                continue;
            }
        }
        if let Some(known) = parent
            .ancestors()
            .find(|dir| base.directories.contains_key(*dir))
            && let Ok(relative) = path.strip_prefix(known)
            && let Some(std::path::Component::Normal(name)) = relative.components().next()
        {
            let first_unknown = known.join(name);
            if let Some(id) = super::local_directory::file_id(&first_unknown) {
                let matching = base
                    .directories
                    .get(known)?
                    .iter()
                    .zip(identities.files.get(known)?.iter())
                    .find(|(entry, old_id)| **old_id == id && row_can_descend(*entry));
                if let Some((entry, _)) = matching {
                    dirty.subtrees.insert(entry.path().into_owned());
                }
                if let Some(id) = super::local_directory::file_id(&path) {
                    changed_ids.entry(id).or_default().relist_parent = true;
                    live_names.push((id, path.clone()));
                }
                dirty.dirs.insert(known.to_owned());
                continue;
            }
        }
        // Short/case aliases can leave a stale subtree, while paths below
        // an unchanged hidden or denied boundary need not expand the walk.
        if let Some(ancestor) =
            revalidate_exclusion(key, base, &path, progress, &mut verified_ancestors).ok()?
        {
            dirty.subtrees.insert(ancestor);
        }
    }
    if changed_ids.is_empty() {
        return (dirty.dirs.len() + dirty.subtrees.len() <= MAX_DIRTY_PATHS).then_some(dirty);
    }
    let journal =
        journal.and_then(|position| super::journal::read(root, position, progress.should_stop));
    for change in journal.into_iter().flatten() {
        // The volume journal includes unrelated changes during the initial
        // walk. Use it to find further parents of items the watcher marked dirty.
        let Some(file) = changed_ids
            .get_mut(&change.file)
            .filter(|file| file.relist_parent)
        else {
            continue;
        };
        file.relist_subtree |= change.subtree;
        file.hard_link_change |= change.hard_links;
        changed_ids
            .entry(change.parent)
            .or_default()
            .relist_directory = true;
    }
    let listings = identities.files.len();
    // Rayon borrows the listings into a temporary contiguous array.
    let parallel_memory = base
        .memory
        .saturating_add(listings.saturating_mul(size_of::<(&PathBuf, &Arc<[u64]>)>()));
    let pool = (listings >= super::PARALLEL_THRESHOLD
        && progress.check_memory(parallel_memory).is_ok())
    .then(directory_pool)
    .flatten();
    let replay = replay_identity_changes(
        &base.directories,
        &identities.files,
        &changed_ids,
        progress,
        pool,
    )?;
    dirty.merge(replay.dirty);
    if dirty.all {
        return None;
    }
    let mut link_names: HashMap<u64, Vec<PathBuf>> = changed_ids
        .iter()
        .filter(|(_, change)| change.hard_link_change)
        .map(|(&id, _)| (id, Vec::new()))
        .collect();
    if link_names.is_empty() {
        return Some(dirty);
    }
    for (id, name) in live_names.into_iter().chain(replay.saved_links) {
        if let Some(representatives) = link_names.get_mut(&id) {
            representatives.push(name);
        }
    }
    resolve_changed_links(
        key,
        base,
        link_names,
        &mut verified_ancestors,
        progress,
        &mut dirty,
    )?;
    Some(dirty)
}

#[derive(Default)]
struct IdentityChange {
    relist_parent: bool,
    relist_directory: bool,
    relist_subtree: bool,
    hard_link_change: bool,
}

#[derive(Default)]
struct IdentityReplay {
    dirty: Dirty,
    saved_links: Vec<(u64, PathBuf)>,
}

fn replay_identity_changes(
    directories: &Directories,
    files: &checkpoint::Identities,
    changes: &HashMap<u64, IdentityChange>,
    progress: &ScanProgress<'_>,
    pool: Option<&rayon::ThreadPool>,
) -> Option<IdentityReplay> {
    let started = catalogue_timing();
    let collect = |mut replay: IdentityReplay, (parent, ids): (&DirectoryKey, &Arc<[u64]>)| {
        progress.check().ok()?;
        let listing = LazyCell::new(|| directories.get(parent).map(Arc::as_ref));
        let mut relist_parent = false;
        for (index, id) in ids.iter().enumerate() {
            if index != 0 && index.is_multiple_of(1_024) {
                progress.check().ok()?;
            }
            let Some(change) = changes.get(id) else {
                continue;
            };
            if change.hard_link_change {
                let entry = (*listing)?.get(index)?;
                if entry.kind() == EntryKind::File {
                    replay.saved_links.push((*id, entry.path().into_owned()));
                }
            }
            relist_parent |= change.relist_parent;
            if change.relist_directory || change.relist_subtree {
                let entry = (*listing)?.get(index)?;
                if let Some(path) = traversable_path(entry) {
                    if change.relist_subtree {
                        replay.dirty.subtrees.insert(path.to_owned());
                    } else {
                        replay.dirty.dirs.insert(path.to_owned());
                    }
                    if replay.dirty.dirs.len() + replay.dirty.subtrees.len() > MAX_DIRTY_PATHS {
                        return None;
                    }
                }
            }
        }
        if relist_parent {
            replay.dirty.dirs.insert(parent.as_ref().to_owned());
        }
        (replay.dirty.dirs.len() + replay.dirty.subtrees.len() <= MAX_DIRTY_PATHS).then_some(replay)
    };
    let replay = if let Some(pool) = pool {
        pool.install(|| {
            files
                .par_iter()
                .try_fold(IdentityReplay::default, collect)
                .try_reduce(IdentityReplay::default, |mut left, right| {
                    left.dirty.merge(right.dirty);
                    left.saved_links.extend(right.saved_links);
                    (!left.dirty.all).then_some(left)
                })
        })
    } else {
        files.iter().try_fold(IdentityReplay::default(), collect)
    };
    if let Some(started) = started {
        eprintln!(
            "altove_perf search_checkpoint_identity_fanout {:.3} {} {}",
            elapsed_ms(started),
            files.len(),
            u8::from(pool.is_some()),
        );
    }
    replay
}

fn resolve_changed_links<'a>(
    key: &Key,
    base: &'a Snapshot,
    names: HashMap<u64, Vec<PathBuf>>,
    verified_ancestors: &mut HashMap<&'a Path, bool>,
    progress: &ScanProgress<'_>,
    dirty: &mut Dirty,
) -> Option<()> {
    let identities = base.file_identities.as_ref()?;
    let started = catalogue_timing();
    let count = names.len();
    for (id, mut representatives) in names {
        representatives.sort_unstable();
        representatives.dedup();
        let mut parents = None;
        for representative in representatives {
            progress.check().ok()?;
            if let Some(listing) =
                super::local_directory::link_parents(&key.root, &representative, id)
            {
                parents = Some(listing);
                break;
            }
        }
        let Some(parents) = parents else {
            if started.is_some() {
                eprintln!("altove_perf search_checkpoint_identity_rejected hard-link");
            }
            return None;
        };
        for parent in parents {
            progress.check().ok()?;
            if is_cache_path(&parent) {
                continue;
            }
            if let Some(owner) = base.branch_owner(&parent) {
                dirty.dirs.insert(owner.to_owned());
            } else if base.directories.contains_key(parent.as_path()) {
                dirty.dirs.insert(parent);
            } else if let Some(frontier) = parent
                .ancestors()
                .find(|path| identities.denied.contains_key(*path))
            {
                dirty.subtrees.insert(frontier.to_owned());
            } else if let Some(ancestor) =
                revalidate_exclusion(key, base, &parent, progress, verified_ancestors).ok()?
            {
                dirty.subtrees.insert(ancestor);
            }
            if dirty.dirs.len() + dirty.subtrees.len() > MAX_DIRTY_PATHS {
                return None;
            }
        }
    }
    if let Some(started) = started {
        eprintln!(
            "altove_perf search_checkpoint_hard_links_resolved {:.3} {count}",
            elapsed_ms(started),
        );
    }
    Some(())
}

#[derive(Debug, PartialEq, Eq)]
enum ScanAbort {
    Preempted,
    MemoryLimit(usize),
    RowCapacity,
}

fn reconcile_listings(
    key: &Key,
    previous: &Snapshot,
    dirty: &mut Dirty,
    preempt: &(dyn Fn() -> bool + Sync),
    limit: &(dyn Fn() -> usize + Sync),
) -> Result<Option<Snapshot>, ScanAbort> {
    let started = catalogue_timing();
    let pool = super::parallel_catalogue_enabled()
        .then(directory_pool)
        .flatten();
    let result = reconcile_listings_with_pool(key, previous, dirty, preempt, limit, pool);
    if let Some(started) = started {
        let outcome = match &result {
            Ok(Some(_)) => "updated",
            Ok(None) => "walk",
            Err(ScanAbort::Preempted) => "preempted",
            Err(ScanAbort::MemoryLimit(_)) => "memory",
            Err(ScanAbort::RowCapacity) => "row-capacity",
        };
        eprintln!(
            "altove_perf search_catalogue_reconcile {:.3} {} {} {outcome}",
            elapsed_ms(started),
            dirty.dirs.len(),
            dirty.subtrees.len(),
        );
    }
    result
}

fn reconcile_listings_with_pool(
    key: &Key,
    previous: &Snapshot,
    dirty: &mut Dirty,
    preempt: &(dyn Fn() -> bool + Sync),
    limit: &(dyn Fn() -> usize + Sync),
    pool: Option<&rayon::ThreadPool>,
) -> Result<Option<Snapshot>, ScanAbort> {
    let processed = AtomicUsize::new(0);
    let progress = ScanProgress {
        memory: AtomicUsize::new(0),
        processed: &processed,
        should_stop: preempt,
        limit,
    };
    let mut verified_ancestors = HashMap::new();
    let mut verified_denials = HashSet::new();
    let mut directory_events = DirectoryEvents::default();
    let mut implied_listings = HashSet::new();
    let mut verify_subtrees = HashSet::new();
    // A watched directory can have different ACLs even when its parent's
    // listing is unchanged. Verify its full known subtree before reuse.
    for subtree in &dirty.subtrees {
        progress.check()?;
        if let Some(owner) = previous.branch_owner(subtree) {
            if owner == subtree && owner != key.root {
                let Some(parent) = owner
                    .parent()
                    .filter(|path| previous.directories.contains_key(*path))
                else {
                    return reconcile_fallback("untracked-branch-parent");
                };
                implied_listings.insert(parent);
            }
            implied_listings.insert(owner);
            continue;
        }
        let Some(parent) = subtree.parent() else {
            return reconcile_fallback("untracked-subtree-parent");
        };
        if !dirty.dirs.contains(parent) {
            if !previous.ranges.contains_key(subtree.as_path())
                || !previous.directories.contains_key(parent)
            {
                return reconcile_fallback("untracked-subtree-parent");
            }
            implied_listings.insert(parent);
        }
        if let Some(entries) = previous.directories.get(parent)
            && might_list_directory(entries, subtree)
            && !previous
                .folder_deltas
                .get(parent)
                .is_some_and(|delta| delta.added.iter().any(|row| row.entry.path == *subtree))
        {
            if entries
                .iter()
                .any(|entry| traversable_path(entry) == Some(subtree.as_path()))
            {
                if !previous.directories.contains_key(subtree.as_path()) {
                    let denial = revalidate_empty_denial(
                        key,
                        previous,
                        subtree,
                        &mut verified_denials,
                        |path| read_dir(path, key.options(), &progress),
                    )?;
                    trace_denial(denial);
                    if denial == PriorDenial::StillDenied {
                        continue;
                    }
                }
                match directory_events.add(previous, subtree) {
                    Ok(()) => {}
                    Err("directory-event-capacity") => {
                        let Some((canonical, _)) =
                            previous.directories.get_key_value(subtree.as_path())
                        else {
                            return reconcile_fallback("directory-event-incomplete");
                        };
                        verify_subtrees.insert(canonical.as_ref());
                    }
                    Err(reason) => return reconcile_fallback(reason),
                }
                continue;
            }
            if matches!(directory_reachable(key, parent), Ok(true))
                && fs::symlink_metadata(subtree).is_ok_and(|metadata| !metadata.is_dir())
            {
                continue;
            }
            if let Some(ancestor) =
                revalidate_exclusion(key, previous, subtree, &progress, &mut verified_ancestors)?
            {
                dirty.subtrees.insert(ancestor);
                return reconcile_fallback("unknown-subtree-event");
            }
        }
    }
    let verify_subtrees: HashSet<_> = verify_subtrees
        .iter()
        .copied()
        .filter(|path| {
            !path
                .ancestors()
                .skip(1)
                .any(|parent| verify_subtrees.contains(parent))
        })
        .collect();
    let mut snapshot = previous.clone();
    let mut delta_rows = previous.delta.row_count();
    let unique: HashSet<_> = dirty
        .dirs
        .iter()
        .map(PathBuf::as_path)
        .chain(implied_listings)
        .chain(directory_events.paths.iter().copied())
        .map(|path| previous.branch_owner(path).unwrap_or(path))
        .filter(|path| {
            verify_subtrees.is_empty()
                || !path
                    .ancestors()
                    .any(|ancestor| verify_subtrees.contains(ancestor))
        })
        .collect();
    let mut listings: Vec<_> = unique.into_iter().collect();
    // Finish each dirty ancestor before starting its descendants. A failed
    // list permission check must stop work below that directory.
    listings.sort_unstable_by_key(|path| path.components().count());
    let eligible = pool
        .map(|_| eligible_dirty_listings(&listings, dirty, &directory_events, previous))
        .unwrap_or_default();
    let event_limit = || limit().min(MAX_DIRECTORY_EVENT_MEMORY);
    let event_progress = ScanProgress {
        memory: AtomicUsize::new(0),
        processed: &processed,
        should_stop: preempt,
        limit: &event_limit,
    };
    let mut parallel_pool = pool;
    let mut prefetched = VecDeque::new();
    let mut refreshed_branches: HashSet<&Path> = HashSet::new();
    let mut inserted_subtrees = HashSet::new();
    for (ordinal, &path) in listings.iter().enumerate() {
        progress.check()?;
        if !refreshed_branches.is_empty()
            && path
                .ancestors()
                .skip(1)
                .any(|parent| refreshed_branches.contains(parent))
        {
            continue;
        }
        if !inserted_subtrees.is_empty()
            && path
                .ancestors()
                .any(|ancestor| inserted_subtrees.contains(ancestor))
        {
            continue;
        }
        if prefetched.is_empty()
            && let Some(pool) = parallel_pool
        {
            let batch = parallel_dirty_batch(
                &listings,
                &eligible,
                ordinal,
                previous,
                pool.current_num_threads(),
            );
            if !batch.is_empty() {
                let started = catalogue_timing();
                match prefetch_dirty_listings(pool, &batch, key, &progress)? {
                    Some(reads) => prefetched = reads,
                    // A folder can be much larger now than its previous listing.
                    // From here, keep the ordinary one-listing memory behavior.
                    None => parallel_pool = None,
                }
                if let Some(started) = started {
                    eprintln!(
                        "altove_perf search_catalogue_dirty_batch {:.3} {}",
                        elapsed_ms(started),
                        batch.len(),
                    );
                }
            }
        }
        let previous_listing = previous.directories.get(path);
        let denial = if previous_listing.is_none() {
            let denial =
                revalidate_empty_denial(key, previous, path, &mut verified_denials, |path| {
                    read_dir(path, key.options(), &progress)
                })?;
            if denial == PriorDenial::StillDenied {
                trace_denial(denial);
                continue;
            }
            Some(denial)
        } else {
            None
        };
        let current = if previous_listing.is_some() {
            let read = if prefetched
                .front()
                .is_some_and(|(index, _)| *index == ordinal)
            {
                prefetched.pop_front().unwrap().1
            } else {
                let budget = if directory_events.paths.contains(path) {
                    &event_progress
                } else {
                    &progress
                };
                read_known_listing(key, path, budget)
            };
            match read {
                Err(ScanAbort::MemoryLimit(_)) if directory_events.paths.contains(path) => {
                    return reconcile_fallback("directory-event-live-capacity");
                }
                result => result?,
            }
        } else {
            None
        };
        match (previous_listing, current) {
            (Some(expected), Some((current, error))) => {
                if error.is_some() {
                    return reconcile_fallback("listing-error");
                }
                let same_order = current.len() == expected.len()
                    && current
                        .iter()
                        .zip(expected.iter())
                        .all(|(current, base)| delta::same_key(base, current));
                if previous.branch_deltas.contains_key(path)
                    || (!same_order && !same_traversable_children(expected, &current))
                {
                    let replacement = match delta::replace_subtree(
                        previous,
                        path,
                        current,
                        key,
                        &event_progress,
                    )? {
                        delta::SubtreeReplacement::Applied(replacement) => replacement,
                        delta::SubtreeReplacement::Declined => {
                            let inserted =
                                (|| {
                                    if !previous.file_identities.as_ref().is_some_and(
                                        |identities| identities.files.contains_key(path),
                                    ) || !matches!(directory_reachable(key, path), Ok(true))
                                    {
                                        return Ok(None);
                                    }
                                    let (current, error, ids) =
                                        read_listing(path, key.options(), &event_progress, true)?;
                                    let Some(ids) = ids.filter(|_| error.is_none()) else {
                                        return Ok(None);
                                    };
                                    delta::insert_subtrees(
                                        previous,
                                        path,
                                        &current,
                                        &ids,
                                        key,
                                        &event_progress,
                                    )
                                })();
                            let (patch, fixed_metadata) = match inserted {
                                Ok(Some(inserted)) => inserted,
                                Ok(None) | Err(ScanAbort::MemoryLimit(_)) => {
                                    return reconcile_fallback("folder-topology");
                                }
                                Err(error) => return Err(error),
                            };
                            if !snapshot.update_folder_delta(path, patch, &mut delta_rows) {
                                return reconcile_fallback("delta-capacity");
                            }
                            let added = &snapshot.folder_deltas[path].added;
                            for row in added {
                                if can_descend(&row.entry) && row.entry.path.parent() == Some(path)
                                {
                                    #[cfg(feature = "search-perf")]
                                    if super::search_performance_trace()
                                        && std::env::var_os("ALTOVE_CHECKPOINT_PROFILE_BRANCHES")
                                            .is_some()
                                    {
                                        eprintln!(
                                            "altove_perf search_catalogue_inserted_child {}",
                                            row.entry.path.display(),
                                        );
                                    }
                                    inserted_subtrees.insert(row.entry.path.clone());
                                }
                            }
                            #[cfg(feature = "search-perf")]
                            if super::search_performance_trace() {
                                eprintln!(
                                    "altove_perf search_catalogue_inserted_subtrees {}",
                                    added.len(),
                                );
                            }
                            for (base, metadata) in fixed_metadata {
                                snapshot.update_metadata_at(
                                    base.path().as_ref(),
                                    base.metadata(),
                                    metadata,
                                );
                            }
                            if snapshot.metadata.len() > MAX_METADATA_OVERRIDES {
                                return reconcile_fallback("metadata-capacity");
                            }
                            continue;
                        }
                        delta::SubtreeReplacement::NeedsRelist => {
                            // A live descendant check failed. Do not reuse its
                            // saved listing in the wider traversal.
                            dirty.subtrees.insert(path.to_owned());
                            return reconcile_fallback("folder-topology-relist");
                        }
                    };
                    #[cfg(feature = "search-perf")]
                    if super::search_performance_trace() {
                        eprintln!(
                            "altove_perf search_catalogue_branch_replaced {} {}",
                            replacement.removed.len(),
                            replacement.added.len()
                        );
                    }
                    snapshot.replace_branch(path, replacement);
                    delta_rows = snapshot.row_deltas().map(RowDelta::row_count).sum();
                    if delta_rows > delta::MAX_DELTA_ROWS {
                        return reconcile_fallback("delta-capacity");
                    }
                    refreshed_branches.insert(path);
                    continue;
                }
                if same_order {
                    if let Some(previous) = snapshot.folder_deltas.get(path) {
                        delta_rows -= previous.row_count();
                        Arc::make_mut(&mut snapshot.folder_deltas).remove(path);
                    }
                    for (current, base) in current.into_iter().zip(expected.iter()) {
                        snapshot.update_metadata_at(
                            &current.path,
                            base.metadata(),
                            current.metadata,
                        );
                    }
                } else {
                    let (updated, fixed_metadata) =
                        match delta::folder_delta(previous, expected, current, path, &key.root) {
                            Ok(updated) => updated,
                            Err(delta::FolderDeltaError::Capacity) => {
                                return reconcile_fallback("folder-delta-capacity");
                            }
                            Err(delta::FolderDeltaError::BaseRange) => {
                                return reconcile_fallback("folder-base-range");
                            }
                            Err(delta::FolderDeltaError::Topology) => {
                                return reconcile_fallback("folder-topology");
                            }
                        };
                    if !snapshot.update_folder_delta(path, updated, &mut delta_rows) {
                        return reconcile_fallback("delta-capacity");
                    }
                    if !snapshot.metadata.is_empty() {
                        for base in expected.iter().filter(|entry| !row_can_descend(*entry)) {
                            let path = base.path();
                            if snapshot.metadata.contains_key(path.as_ref()) {
                                Arc::make_mut(&mut snapshot.metadata).remove(path.as_ref());
                            }
                        }
                    }
                    for (base, metadata) in fixed_metadata {
                        let path = base.directory_path().expect("fixed directory row");
                        snapshot.update_metadata_at(path, base.metadata(), metadata);
                    }
                }
                if snapshot.metadata.len() > MAX_METADATA_OVERRIDES {
                    return reconcile_fallback("metadata-capacity");
                }
            }
            (None, _) if matches!(directory_reachable(key, path), Ok(false)) => {
                if let Some(ancestor) =
                    revalidate_exclusion(key, previous, path, &progress, &mut verified_ancestors)?
                {
                    if let Some(denial) = denial {
                        trace_denial(denial);
                    }
                    dirty.subtrees.insert(ancestor);
                    return reconcile_fallback("excluded-ancestor-changed");
                }
            }
            (None, _) => {
                if let Some(denial) = denial {
                    trace_denial(denial);
                }
                if !previous.ranges.contains_key(path) {
                    let ancestor = path
                        .ancestors()
                        .skip(1)
                        .find(|parent| previous.directories.contains_key(*parent))
                        .unwrap_or(&key.root);
                    let recheck = if matches!(directory_reachable(key, ancestor), Ok(true)) {
                        ancestor.to_owned()
                    } else {
                        nearest_reachable_parent(key, ancestor)
                    };
                    dirty.subtrees.insert(recheck);
                }
                return reconcile_fallback("missing-or-inaccessible-prior-listing");
            }
            (Some(_), None) => {
                dirty.subtrees.insert(nearest_reachable_parent(key, path));
                return reconcile_fallback("indexed-parent-unreachable");
            }
        }
    }

    for subtree in verify_subtrees {
        if subtree
            .ancestors()
            .any(|path| refreshed_branches.contains(path))
        {
            continue;
        }
        if let Some(ancestor) = subtree_ancestor_failure(key, subtree, &progress)? {
            // The cached parent must also be read again if the branch's
            // directory entry itself disappeared or became a reparse point.
            dirty.subtrees.insert(ancestor.to_owned());
            if let Some(parent) = ancestor.parent().filter(|path| path.starts_with(&key.root)) {
                dirty.dirs.insert(parent.to_owned());
            }
            return reconcile_fallback("directory-event-subtree-ancestor");
        }
        if !verify_unchanged_subtree(key, previous, &mut snapshot, subtree, &progress, pool)? {
            return reconcile_fallback("directory-event-subtree-changed");
        }
    }

    if !Arc::ptr_eq(&snapshot.metadata, &previous.metadata) {
        if snapshot.metadata.is_empty() {
            snapshot.metadata = Arc::default();
        }
        snapshot.metadata_memory = metadata_memory(&snapshot.metadata);
    }
    if !Arc::ptr_eq(&snapshot.folder_deltas, &previous.folder_deltas)
        || !Arc::ptr_eq(&snapshot.branch_deltas, &previous.branch_deltas)
    {
        if snapshot.folder_deltas.is_empty() {
            snapshot.folder_deltas = Arc::default();
        }
        let Some(merged) = RowDelta::merge_folders(snapshot.row_deltas()) else {
            return reconcile_fallback("merged-delta-capacity");
        };
        snapshot.delta_memory = delta_memory(&snapshot.folder_deltas)
            + delta_memory(&snapshot.branch_deltas)
            + merged.memory();
        snapshot.delta = Arc::new(merged);
    }
    snapshot.memory = previous.memory - previous.metadata_memory - previous.delta_memory
        + snapshot.metadata_memory
        + snapshot.delta_memory;
    if snapshot.memory > limit() {
        return reconcile_fallback("memory-capacity");
    }
    Ok(Some(snapshot))
}

fn eligible_dirty_listings(
    listings: &[&Path],
    dirty: &Dirty,
    events: &DirectoryEvents<'_>,
    previous: &Snapshot,
) -> Vec<bool> {
    let watched: HashSet<_> = listings
        .iter()
        .copied()
        .chain(dirty.subtrees.iter().map(PathBuf::as_path))
        .collect();
    let mut dependent = HashSet::new();
    for &path in &watched {
        for ancestor in path.ancestors().skip(1) {
            if watched.contains(ancestor) {
                dependent.insert(path);
                dependent.insert(ancestor);
            }
        }
    }
    listings
        .iter()
        .map(|path| {
            !dependent.contains(path)
                && !events.paths.contains(path)
                && !dirty.subtrees.contains(*path)
                && previous.directories.contains_key(*path)
        })
        .collect()
}

fn parallel_dirty_batch<'path>(
    listings: &[&'path Path],
    eligible: &[bool],
    start: usize,
    previous: &Snapshot,
    workers: usize,
) -> Vec<(usize, &'path Path)> {
    let Some((&first, &true)) = listings.get(start).zip(eligible.get(start)) else {
        return Vec::new();
    };
    let depth = first.components().count();
    let max_listings = workers * 2;
    let mut rows = 0;
    let mut batch = Vec::new();
    for (ordinal, (&path, &can_prefetch)) in listings
        .iter()
        .zip(eligible)
        .enumerate()
        .skip(start)
        .take(max_listings * 4)
    {
        if !can_prefetch {
            break;
        }
        if path.components().count() != depth {
            continue;
        }
        rows += previous.directories[path].len();
        if rows > PARALLEL_DIRTY_PRIOR_ROWS {
            break;
        }
        batch.push((ordinal, path));
        if batch.len() == max_listings {
            break;
        }
    }
    if batch.len() < MIN_PARALLEL_DIRTY_LISTINGS {
        batch.clear();
    }
    batch
}

type DirtyRead = Result<Option<(Vec<Entry>, Option<io::Error>)>, ScanAbort>;
type DirtyPrefetch = VecDeque<(usize, DirtyRead)>;

fn read_known_listing(key: &Key, path: &Path, progress: &ScanProgress<'_>) -> DirtyRead {
    progress.check()?;
    if !matches!(directory_reachable(key, path), Ok(true)) {
        return Ok(None);
    }
    read_dir(path, key.options(), progress).map(Some)
}

fn prefetch_dirty_listings(
    pool: &rayon::ThreadPool,
    paths: &[(usize, &Path)],
    key: &Key,
    progress: &ScanProgress<'_>,
) -> Result<Option<DirtyPrefetch>, ScanAbort> {
    let prior_memory = progress.memory.load(Ordering::Relaxed);
    let limit = || {
        (progress.limit)()
            .saturating_sub(prior_memory)
            .min(MAX_PARALLEL_DIRTY_MEMORY)
    };
    let processed = AtomicUsize::new(0);
    let batch = ScanProgress {
        memory: AtomicUsize::new(0),
        processed: &processed,
        should_stop: progress.should_stop,
        limit: &limit,
    };
    let reads = pool.install(|| {
        paths
            .par_iter()
            .map(|&(index, path)| (index, read_known_listing(key, path, &batch)))
            .collect::<Vec<_>>()
    });
    progress.check()?;
    let memory = batch.memory.into_inner();
    if memory > limit()
        || reads
            .iter()
            .any(|(_, read)| matches!(read, Err(ScanAbort::MemoryLimit(_))))
    {
        return Ok(None);
    }
    progress.record(memory, processed.into_inner())?;
    Ok(Some(reads.into()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PriorDenial {
    NoPriorRange,
    CompletePriorRange,
    NonemptyPriorRange,
    CanonicalPathUnreachable,
    AncestorNotListable,
    NowListable,
    OtherListingError,
    StillDenied,
}

fn revalidate_empty_denial<'a>(
    key: &Key,
    snapshot: &'a Snapshot,
    path: &Path,
    verified: &mut HashSet<&'a Path>,
    read: impl FnOnce(&Path) -> Result<(Vec<Entry>, Option<io::Error>), ScanAbort>,
) -> Result<PriorDenial, ScanAbort> {
    let Some((canonical, range)) = path
        .ancestors()
        .find_map(|ancestor| snapshot.ranges.get_key_value(ancestor))
    else {
        return Ok(PriorDenial::NoPriorRange);
    };
    if snapshot.directories.contains_key(canonical) {
        return Ok(PriorDenial::CompletePriorRange);
    }
    if !range.is_empty() {
        return Ok(PriorDenial::NonemptyPriorRange);
    }
    if verified.contains(canonical.as_ref()) {
        return Ok(PriorDenial::StillDenied);
    }
    if !matches!(directory_reachable(key, canonical), Ok(true)) {
        return Ok(PriorDenial::CanonicalPathUnreachable);
    }
    let ancestors: Vec<_> = canonical
        .ancestors()
        .skip(1)
        .take_while(|ancestor| ancestor.starts_with(&key.root))
        .collect();
    for ancestor in ancestors.into_iter().rev() {
        if !snapshot.directories.contains_key(ancestor) || fs::read_dir(ancestor).is_err() {
            return Ok(PriorDenial::AncestorNotListable);
        }
    }
    let (entries, error) = read(canonical)?;
    if !entries.is_empty() || error.is_none() {
        return Ok(PriorDenial::NowListable);
    }
    if error.is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied) {
        verified.insert(canonical.as_ref());
        return Ok(PriorDenial::StillDenied);
    }
    Ok(PriorDenial::OtherListingError)
}

fn trace_denial(_denial: PriorDenial) {
    #[cfg(test)]
    if std::env::var_os("ALTOVE_TEST_TRACE_NAME_INDEX").is_some() {
        eprintln!("catalogue denial proof {_denial:?}");
    }
}

#[derive(Default)]
struct DirectoryEvents<'a> {
    paths: HashSet<&'a Path>,
    prior_rows: usize,
}

impl<'a> DirectoryEvents<'a> {
    fn add(&mut self, snapshot: &'a Snapshot, directory: &Path) -> Result<(), &'static str> {
        if self.paths.contains(directory) {
            return Ok(());
        }
        let range = snapshot
            .ranges
            .get(directory)
            .ok_or("directory-event-missing-range")?;
        if range.len() > MAX_DIRECTORY_EVENT_ROWS {
            return Err("directory-event-capacity");
        }
        let rows = snapshot
            .rows
            .range(range.clone())
            .ok_or("directory-event-missing-range")?;
        let paths = std::iter::once(directory).chain(rows.filter_map(traversable_path));
        let mut added = Vec::new();
        let mut prior_rows = self.prior_rows;
        for path in paths {
            let (canonical, listing) = snapshot
                .directories
                .get_key_value(path)
                .ok_or("directory-event-incomplete")?;
            if self.paths.contains(path) {
                continue;
            }
            prior_rows += listing.len();
            if self.paths.len() + added.len() >= MAX_DIRECTORY_EVENT_FOLDERS
                || prior_rows > MAX_DIRECTORY_EVENT_ROWS
            {
                return Err("directory-event-capacity");
            }
            added.push(canonical.as_ref());
        }
        self.paths.extend(added);
        self.prior_rows = prior_rows;
        Ok(())
    }
}

fn subtree_ancestor_failure<'a>(
    key: &Key,
    root: &'a Path,
    progress: &ScanProgress<'_>,
) -> Result<Option<&'a Path>, ScanAbort> {
    let ancestors: Vec<_> = root
        .ancestors()
        .take_while(|path| path.starts_with(&key.root))
        .collect();
    // Traverse top down. The standard token may open a child without being
    // able to list its parent, so recheck both visibility and list permission.
    for path in ancestors.into_iter().rev() {
        progress.check()?;
        let visible = fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.is_dir()
                && !is_reparse(&metadata)
                && (path == key.root
                    || (!is_cache_path(path) && directory_visible(&metadata, key.options())))
        });
        if !visible || (path != root && super::local_directory::read(path).is_err()) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn verify_unchanged_subtree(
    key: &Key,
    previous: &Snapshot,
    current: &mut Snapshot,
    root: &Path,
    progress: &ScanProgress<'_>,
    pool: Option<&rayon::ThreadPool>,
) -> Result<bool, ScanAbort> {
    let started = catalogue_timing();
    if previous
        .folder_deltas
        .keys()
        .any(|path| path.starts_with(root))
        || previous
            .branch_deltas
            .keys()
            .any(|path| paths_overlap(path, root))
    {
        return Ok(false);
    }
    let proof = SubtreeProof {
        previous,
        overrides: &current.metadata,
        options: key.options(),
        progress,
        stopped: AtomicBool::new(false),
        abort: Mutex::new(None),
        changes: Mutex::default(),
        metadata_bytes: AtomicUsize::new(0),
        max_groups: pool.map_or(1, |pool| pool.current_num_threads() * 2),
        timed: started.is_some(),
        visited: AtomicUsize::new(0),
        checked_rows: AtomicUsize::new(0),
    };
    if let Some(pool) = pool {
        pool.scope(|scope| proof.visit_parallel(root, scope));
    } else {
        proof.visit_serial(root);
    }
    let SubtreeProof {
        stopped,
        abort,
        changes,
        visited,
        checked_rows,
        ..
    } = proof;
    if let Some(error) = abort.into_inner().unwrap() {
        return Err(error);
    }
    progress.check()?;
    if stopped.into_inner() {
        return Ok(false);
    }
    for (saved, metadata) in changes.into_inner().unwrap() {
        current.update_metadata_at(saved.path().as_ref(), saved.metadata(), metadata);
    }
    if current.metadata.len() > MAX_METADATA_OVERRIDES {
        return Ok(false);
    }
    if let Some(started) = started {
        eprintln!(
            "altove_perf search_catalogue_subtree_verified {:.3} {} {}",
            elapsed_ms(started),
            visited.into_inner(),
            checked_rows.into_inner(),
        );
    }
    Ok(true)
}

struct SubtreeProof<'snapshot, 'work> {
    previous: &'snapshot Snapshot,
    overrides: &'work MetadataOverrides,
    options: ListingOptions,
    progress: &'work ScanProgress<'work>,
    stopped: AtomicBool,
    abort: Mutex<Option<ScanAbort>>,
    changes: Mutex<Vec<(RowRef<'snapshot>, EntryMetadata)>>,
    metadata_bytes: AtomicUsize,
    max_groups: usize,
    timed: bool,
    visited: AtomicUsize,
    checked_rows: AtomicUsize,
}

impl<'snapshot> SubtreeProof<'snapshot, '_> {
    fn visit_parallel<'scope>(&'scope self, mut path: &'scope Path, scope: &rayon::Scope<'scope>) {
        while let Some(entries) = self.verify_listing(path) {
            let Some(first) = entries.iter().position(row_can_descend) else {
                return;
            };
            let width = (entries.len() - first - 1).div_ceil(self.max_groups).max(1);
            for start in (first + 1..entries.len()).step_by(width) {
                if self.stopped.load(Ordering::Relaxed) {
                    return;
                }
                let end = (start + width).min(entries.len());
                let paths = move || {
                    (start..end).filter_map(|index| entries.get(index).and_then(traversable_path))
                };
                if paths().next().is_some() {
                    scope.spawn(move |scope| {
                        for child in paths() {
                            if self.stopped.load(Ordering::Relaxed) {
                                return;
                            }
                            self.visit_parallel(child, scope);
                        }
                    });
                }
            }
            path = entries
                .get(first)
                .and_then(RowRef::directory_path)
                .expect("directory row path");
        }
    }

    fn visit_serial(&self, root: &Path) {
        let mut children = Vec::new();
        let mut next = Some(root);
        while let Some(entries) = next.and_then(|path| self.verify_listing(path)) {
            children.push(entries.iter());
            next = loop {
                let Some(listing) = children.last_mut() else {
                    break None;
                };
                if let Some(child) = listing.find_map(traversable_path) {
                    break Some(child);
                }
                children.pop();
            };
        }
    }

    fn verify_listing(&self, path: &Path) -> Option<&'snapshot DirectoryListing> {
        if self.stopped.load(Ordering::Relaxed) {
            return None;
        }
        match self.read_listing(path) {
            Ok(Some(entries)) => Some(entries),
            failure => {
                self.stopped.store(true, Ordering::Relaxed);
                if let Err(error) = failure {
                    self.abort.lock().unwrap().get_or_insert(error);
                }
                None
            }
        }
    }

    fn read_listing(&self, path: &Path) -> Result<Option<&'snapshot DirectoryListing>, ScanAbort> {
        self.progress.check()?;
        let Some(expected) = self.previous.directories.get(path) else {
            return Ok(None);
        };
        let ids = if let Some(identities) = self.previous.file_identities.as_ref() {
            let Some(ids) = identities
                .files
                .get(path)
                .filter(|ids| ids.len() == expected.len())
            else {
                return Ok(None);
            };
            Some(ids.as_ref())
        } else {
            None
        };
        let listing = if ids.is_some() {
            super::local_directory::read_identified(path)
        } else {
            super::local_directory::read(path)
        };
        let Ok(mut listing) = listing else {
            return Ok(None);
        };
        let cache = cache_dir().filter(|cache| listing_can_contain_cache(path, cache));
        let mut base = expected.iter().enumerate();
        let mut metadata = Vec::new();
        for (index, item) in std::iter::from_fn(|| listing.next_identified()).enumerate() {
            if index.is_multiple_of(256) {
                self.progress.check()?;
                if self.stopped.load(Ordering::Relaxed) {
                    return Ok(None);
                }
            }
            let Ok((entry, id)) = item else {
                return Ok(None);
            };
            if !self.options.is_visible(&entry)
                || cache.is_some_and(|cache| entry.path.starts_with(cache))
            {
                continue;
            }
            let Some((index, saved)) = base.next() else {
                return Ok(None);
            };
            if !delta::same_key(saved, &entry) || ids.is_some_and(|ids| Some(ids[index]) != id) {
                return Ok(None);
            }
            let base_metadata = saved.metadata();
            if self.overrides.get(&entry.path).unwrap_or(&base_metadata) != &entry.metadata {
                let bytes =
                    size_of::<(PathBuf, EntryMetadata)>() + entry.path.as_os_str().len() + 1;
                let old = self.metadata_bytes.fetch_add(bytes, Ordering::Relaxed);
                if old.saturating_add(bytes)
                    > (self.progress.limit)().min(MAX_DIRECTORY_EVENT_MEMORY)
                {
                    return Ok(None);
                }
                metadata.push((saved, entry.metadata));
            }
        }
        if base.next().is_some() {
            return Ok(None);
        }
        if !metadata.is_empty() {
            self.changes.lock().unwrap().extend(metadata);
        }
        if self.timed {
            self.visited.fetch_add(1, Ordering::Relaxed);
            self.checked_rows
                .fetch_add(expected.len(), Ordering::Relaxed);
        }
        Ok(Some(expected))
    }
}

fn reconcile_fallback(_code: &'static str) -> Result<Option<Snapshot>, ScanAbort> {
    #[cfg(feature = "search-perf")]
    if super::search_performance_trace() {
        eprintln!("altove_perf search_catalogue_reconcile_fallback {_code}");
    }
    #[cfg(test)]
    if std::env::var_os("ALTOVE_TEST_TRACE_NAME_INDEX").is_some() {
        eprintln!("catalogue fallback {_code}");
    }
    Ok(None)
}

impl Snapshot {
    fn can_save_listings(&self) -> bool {
        // Replay may retain saved file IDs even when a live listing has the
        // same names and metadata. Keep its generation and cursor together.
        !self.restored
            && self.metadata.is_empty()
            && self.folder_deltas.is_empty()
            && self.branch_deltas.is_empty()
    }

    fn branch_owner<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        if self.branch_deltas.is_empty() {
            return None;
        }
        path.ancestors()
            .find(|&ancestor| self.branch_deltas.contains_key(ancestor))
    }

    fn row_deltas(&self) -> impl Iterator<Item = &RowDelta> {
        self.folder_deltas
            .values()
            .chain(self.branch_deltas.values())
    }

    fn update_folder_delta(&mut self, path: &Path, patch: RowDelta, total: &mut usize) -> bool {
        let previous = self.folder_deltas.get(path);
        if previous == Some(&patch) {
            return true;
        }
        let updated = *total - previous.map_or(0, RowDelta::row_count) + patch.row_count();
        if updated > delta::MAX_DELTA_ROWS {
            return false;
        }
        *total = updated;
        Arc::make_mut(&mut self.folder_deltas).insert(path.to_owned(), patch);
        true
    }

    fn replace_branch(&mut self, parent: &Path, delta: RowDelta) {
        if self
            .metadata
            .keys()
            .any(|path| path != parent && path.starts_with(parent))
        {
            Arc::make_mut(&mut self.metadata)
                .retain(|path, _| path == parent || !path.starts_with(parent));
        }
        if self
            .folder_deltas
            .keys()
            .any(|path| path.starts_with(parent))
        {
            Arc::make_mut(&mut self.folder_deltas).retain(|path, _| !path.starts_with(parent));
        }
        let changes = Arc::make_mut(&mut self.branch_deltas);
        changes.retain(|path, _| !path.starts_with(parent));
        changes.insert(parent.to_path_buf(), delta);
    }

    fn update_metadata_at(&mut self, path: &Path, base: EntryMetadata, metadata: EntryMetadata) {
        let latest = self.metadata.get(path).unwrap_or(&base);
        if &metadata != latest {
            let overrides = Arc::make_mut(&mut self.metadata);
            if metadata == base {
                overrides.remove(path);
            } else {
                overrides.insert(path.to_owned(), metadata);
            }
        }
    }
}

fn metadata_memory(overrides: &MetadataOverrides) -> usize {
    overrides.capacity() * (size_of::<(PathBuf, EntryMetadata)>() + 1)
        + overrides
            .keys()
            .map(|path| path.as_os_str().len())
            .sum::<usize>()
}

fn delta_memory(folders: &HashMap<PathBuf, RowDelta>) -> usize {
    folders.capacity() * (size_of::<(PathBuf, RowDelta)>() + 1)
        + folders
            .iter()
            .map(|(path, delta)| path.as_os_str().len() + delta.memory())
            .sum::<usize>()
}

fn revalidate_exclusion<'a>(
    key: &Key,
    snapshot: &'a Snapshot,
    path: &Path,
    progress: &ScanProgress<'_>,
    verified: &mut HashMap<&'a Path, bool>,
) -> Result<Option<PathBuf>, ScanAbort> {
    let mut child = path;
    for parent in path.ancestors().skip(1) {
        if let Some((previous_path, previous)) = snapshot.directories.get_key_value(parent) {
            if !matches!(directory_reachable(key, parent), Ok(true)) {
                return Ok(Some(nearest_reachable_parent(key, parent)));
            }
            // A reachable branch might be a short or case alias of a previously
            // visible folder. Check the first missing component, not just its descendant.
            if !matches!(directory_reachable(key, child), Ok(false)) {
                return Ok(Some(parent.to_owned()));
            }
            if !might_list_directory(previous, child) {
                return Ok(None);
            }
            let stable = if let Some(&stable) = verified.get(parent) {
                stable
            } else {
                let (current, error) = read_dir(parent, key.options(), progress)?;
                let stable = error.is_none() && same_traversable_children(previous, &current);
                verified.insert(previous_path, stable);
                stable
            };
            return Ok((!stable).then(|| parent.to_owned()));
        }
        child = parent;
    }
    Ok(Some(key.root.clone()))
}

fn nearest_reachable_parent(key: &Key, path: &Path) -> PathBuf {
    path.ancestors()
        .skip(1)
        .take_while(|parent| parent.starts_with(&key.root))
        .find(|parent| matches!(directory_reachable(key, parent), Ok(true)))
        .unwrap_or(&key.root)
        .to_owned()
}

fn same_traversable_children(previous: &DirectoryListing, current: &[Entry]) -> bool {
    let mut current = current.iter().filter(|entry| can_descend(entry));
    previous
        .iter()
        .filter(|entry| row_can_descend(*entry))
        .all(|entry| {
            current
                .next()
                .is_some_and(|other| delta::same_key(entry, other))
        })
        && current.next().is_none()
}

fn find_listed_path(entries: &DirectoryListing, path: &Path) -> Option<usize> {
    let name = path.file_name()?;
    entries
        .iter()
        .position(|entry| entry.name() == name && entry.matches_path(path))
}

fn might_list_directory(entries: &DirectoryListing, path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return true;
    };
    if let Some(exact) = entries.iter().find(|entry| entry.name() == name) {
        return row_can_descend(exact);
    }
    #[cfg(windows)]
    let maybe_short_name = {
        use std::os::windows::ffi::OsStrExt;
        name.encode_wide().take(13).count() <= 12
    };
    #[cfg(not(windows))]
    let maybe_short_name = false;
    entries
        .iter()
        .filter(|entry| row_can_descend(*entry))
        .any(|entry| {
            if cfg!(windows) {
                // Watch events can contain a short alias instead of the enumerated name.
                maybe_short_name
                    || entry.name().eq_ignore_ascii_case(name)
                    || (!entry.name().as_encoded_bytes().is_ascii()
                        && !name.as_encoded_bytes().is_ascii())
            } else {
                false
            }
        })
}

fn directory_reachable(key: &Key, path: &Path) -> io::Result<bool> {
    let relative = path.strip_prefix(&key.root).map_err(io::Error::other)?;
    let mut ancestor = key.root.clone();
    let root = fs::symlink_metadata(&ancestor)?;
    if !root.is_dir() || is_reparse(&root) {
        return Ok(false);
    }
    for name in relative.components() {
        ancestor.push(name);
        if is_cache_path(&ancestor) {
            return Ok(false);
        }
        let metadata = match fs::symlink_metadata(&ancestor) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !metadata.is_dir()
            || is_reparse(&metadata)
            || !directory_visible(&metadata, key.options())
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn directory_visible(metadata: &fs::Metadata, options: ListingOptions) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        options.is_visible(&Entry {
            path: PathBuf::new(),
            name: Default::default(),
            kind: EntryKind::Directory,
            metadata: EntryMetadata {
                attributes: metadata.file_attributes(),
                ..EntryMetadata::default()
            },
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (metadata, options);
        true
    }
}

#[cfg(test)]
fn scan(
    key: &Key,
    previous: Option<&Snapshot>,
    dirty: &Dirty,
    processed: &AtomicUsize,
    should_stop: &(dyn Fn() -> bool + Sync),
    limit: &(dyn Fn() -> usize + Sync),
) -> Result<Snapshot, ScanAbort> {
    scan_with_coverage(key, previous, dirty, processed, should_stop, limit, None)
}

struct ScanCoverage<'a> {
    scope: &'a Scope,
    verified: HashMap<PathBuf, u64>,
    capture_ids: bool,
    relisted: AtomicUsize,
    relist_limit: Option<usize>,
}

struct PendingScanNotification {
    sequence: u64,
    children: Vec<PathBuf>,
}

fn catalogue_timing() -> Option<Instant> {
    std::env::var_os("ALTOVE_PERF").map(|_| Instant::now())
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1_000.0
}

fn scan_with_coverage(
    key: &Key,
    previous: Option<&Snapshot>,
    dirty: &Dirty,
    processed: &AtomicUsize,
    should_stop: &(dyn Fn() -> bool + Sync),
    limit: &(dyn Fn() -> usize + Sync),
    mut coverage: Option<&mut ScanCoverage<'_>>,
) -> Result<Snapshot, ScanAbort> {
    #[cfg(test)]
    let mut timing = std::env::var_os("ALTOVE_TEST_TRACE_NAME_INDEX")
        .map(|_| super::benchmark::PhaseTiming::start());
    processed.store(0, Ordering::Relaxed);
    let progress = ScanProgress {
        memory: AtomicUsize::new(0),
        processed,
        should_stop,
        limit,
    };
    let capture_ids = coverage
        .as_ref()
        .is_some_and(|coverage| coverage.capture_ids);
    // Fold live overrides into the new base through normal directory enumeration.
    let mut overlay_parents = HashSet::new();
    if let Some(previous) = previous.filter(|_| !dirty.all) {
        overlay_parents.extend(previous.metadata.keys().filter_map(|path| path.parent()));
        overlay_parents.extend(previous.folder_deltas.keys().map(PathBuf::as_path));
    }
    // Child keys are charged when their parent listing retains them.
    progress.record(directory_key_memory(&key.root), 0)?;
    #[cfg(all(windows, feature = "search-perf"))]
    let io_profile = super::local_directory::profile::ScanProfile::enabled();
    let open_dir = |path: DirectoryKey| {
        progress.record(directory_maps_memory(), 0)?;
        if let Some(entries) = previous
            .filter(|snapshot| {
                !dirty.contains(&path)
                    && !overlay_parents.contains(path.as_ref())
                    && snapshot.branch_owner(&path).is_none()
            })
            .and_then(|snapshot| snapshot.directories.get(&path))
        {
            progress.record(listing_memory(entries), entries.len())?;
            let ids = previous
                .and_then(|base| base.file_identities.as_ref())
                .and_then(|file_identities| file_identities.files.get(&path))
                .cloned();
            if let Some(ids) = &ids {
                progress.record(identity_memory(ids.len()), 0)?;
            }
            return Ok((path, entries.clone(), None, 0, ids));
        }
        // Read the sequence before opening the directory. Descendants are
        // scheduled only after this listing is complete.
        let sequence = if let Some(coverage) = &coverage {
            let relisted = coverage.relisted.fetch_add(1, Ordering::Relaxed);
            if coverage.relist_limit.is_some_and(|limit| relisted >= limit) {
                return Err(ScanAbort::Preempted);
            }
            coverage.scope.notification_sequence.load(Ordering::Acquire)
        } else {
            0
        };
        let read = || read_packed_listing(&path, key.options(), &progress, capture_ids);
        #[cfg(all(windows, feature = "search-perf"))]
        let (entries, error, ids) = match &io_profile {
            Some(profile) => profile.sample(read),
            None => read(),
        }?;
        #[cfg(not(all(windows, feature = "search-perf")))]
        let (entries, error, ids) = read()?;
        if previous.is_none()
            && error.is_none()
            && let Some(coverage) = &coverage
        {
            coverage.scope.preview_listing(entries.iter());
        }
        Ok((path, entries, error, sequence, ids))
    };
    let enumeration = catalogue_timing();
    let ranged = super::parallel_catalogue_enabled();
    #[cfg(all(windows, feature = "search-perf"))]
    let cpu_before = enumeration.and_then(|_| super::process_cpu_sample());
    let folders = open_directories(
        key.root.as_path().into(),
        directory_pool(),
        ranged,
        &open_dir,
    )?;
    #[cfg(all(windows, feature = "search-perf"))]
    if let Some(profile) = &io_profile {
        profile.log();
    }
    #[cfg(all(windows, feature = "search-perf"))]
    if let Some((user_before, kernel_before)) = cpu_before
        && let Some((user_after, kernel_after)) = super::process_cpu_sample()
    {
        eprintln!(
            "altove_perf search_catalogue_cpu {:.3} {:.3}",
            user_after.saturating_sub(user_before) as f64 / 10_000.0,
            kernel_after.saturating_sub(kernel_before) as f64 / 10_000.0,
        );
    }
    let folder_count = folders.iter().map(Vec::len).sum::<usize>();
    if let Some(started) = enumeration {
        let active = folders.iter().filter(|worker| !worker.is_empty()).count();
        eprintln!(
            "altove_perf search_catalogue_enumeration {:.3} {folder_count} {active}",
            elapsed_ms(started),
        );
    }
    #[cfg(test)]
    if let Some(timing) = &mut timing {
        timing.report("catalogue directory enumeration");
        let active = folders.iter().filter(|worker| !worker.is_empty()).count();
        eprintln!("catalogue directory workers: {active}/{}", folders.len());
    }
    let folding = catalogue_timing();
    let mut opened = Directories::with_capacity(folder_count);
    let mut incomplete = HashMap::new();
    let pending = coverage.as_mut().and_then(|coverage| {
        let state = coverage.scope.state.lock().unwrap();
        state
            .dirty
            .as_ref()
            .filter(|dirty| !dirty.all && !dirty.notifications.is_empty())
            .map(|pending| {
                let mut notifications: HashMap<_, _> = pending
                    .notifications
                    .iter()
                    .map(|(path, &sequence)| {
                        (
                            path.clone(),
                            PendingScanNotification {
                                sequence,
                                children: Vec::new(),
                            },
                        )
                    })
                    .collect();
                if previous.is_some() && !dirty.all {
                    for child in &pending.subtrees {
                        if let Some(notification) = child
                            .parent()
                            .and_then(|parent| notifications.get_mut(parent))
                        {
                            notification.children.push(child.clone());
                        }
                    }
                }
                notifications
            })
    });
    let pending_lookup = pending.as_ref().map(SparsePathMap::new);
    let mut identities =
        checkpoint::Identities::with_capacity(if capture_ids { folder_count } else { 0 });
    for (path, entries, error, sequence, ids) in folders.into_iter().flatten() {
        if let Some(error) = error {
            incomplete.insert(path.as_ref().to_owned(), error);
        } else if let Some(coverage) = &mut coverage
            && pending_lookup
                .as_ref()
                .and_then(|pending| pending.get(&path))
                .is_some_and(|notification| {
                    notification.sequence <= sequence
                        && (previous.is_none()
                            || dirty.covers_subtree(&path)
                            // A partial walk must see each exact child in the new
                            // parent listing. Windows may report a case or 8.3 alias.
                            || (!notification.children.is_empty()
                                && notification.children.iter().all(|child| {
                                    dirty.covers_subtree(child)
                                        && find_listed_path(&entries, child).is_some()
                                })))
                })
        {
            coverage.verified.insert(path.as_ref().to_owned(), sequence);
        }
        if capture_ids && let Some(ids) = ids {
            identities.insert(path.clone(), ids);
        }
        opened.insert(path, entries);
    }
    if let Some(coverage) = &mut coverage
        && !coverage.verified.is_empty()
    {
        for failed in incomplete.keys() {
            for ancestor in failed.ancestors() {
                coverage.verified.remove(ancestor);
            }
        }
    }
    if let Some(started) = folding {
        eprintln!(
            "altove_perf search_catalogue_folding {:.3} {folder_count}",
            elapsed_ms(started),
        );
    }
    let layout = directory_layout(&key.root, &opened, &incomplete, &progress)?;
    let mut denied = HashMap::new();
    for (path, error) in &incomplete {
        if capture_ids
            && opened[path.as_path()].is_empty()
            && error.kind() == io::ErrorKind::PermissionDenied
            && let Some(code) = error.raw_os_error()
        {
            denied.insert(path.clone(), code);
        }
        opened.remove(path.as_path());
    }
    let file_identities = (capture_ids
        && denied.len() == incomplete.len()
        && identities.len() == opened.len())
    .then(|| {
        Arc::new(checkpoint::FileIdentities {
            files: identities,
            denied,
        })
    });
    Ok(Snapshot {
        directories: Arc::new(opened),
        ranges: layout.ranges,
        rows: layout.rows,
        metadata: Arc::default(),
        metadata_memory: 0,
        folder_deltas: Arc::default(),
        branch_deltas: Arc::default(),
        delta: Arc::default(),
        delta_memory: 0,
        coverage: layout.coverage,
        memory: progress.memory.into_inner(),
        file_identities,
        restored: !dirty.all && previous.is_some_and(|snapshot| snapshot.restored),
    })
}

struct DirectoryLayout {
    ranges: Arc<DirectoryRanges>,
    rows: Arc<OrderedRows>,
    coverage: Coverage,
}

// Recent watch notifications and failed listings are usually small compared
// with the directory tree. Most lookups can stop after checking the final
// component, while the map still verifies all possible matches.
struct SparsePathMap<'a, V> {
    entries: &'a HashMap<PathBuf, V>,
    names: Option<[u64; 8]>,
}

impl<'a, V> SparsePathMap<'a, V> {
    fn new(entries: &'a HashMap<PathBuf, V>) -> Self {
        let names = (1..=64).contains(&entries.len()).then(|| {
            let mut names = [0_u64; 8];
            for path in entries.keys() {
                let (word, mask) = Self::name_bit(path);
                names[word] |= mask;
            }
            names
        });
        Self { entries, names }
    }

    fn get(&self, path: &Path) -> Option<&'a V> {
        if let Some(names) = &self.names {
            let (word, mask) = Self::name_bit(path);
            if names[word] & mask == 0 {
                return None;
            }
        }
        self.entries.get(path)
    }

    fn name_bit(path: &Path) -> (usize, u64) {
        let bit = path.file_name().map_or(0, |name| {
            let bytes = name.as_encoded_bytes();
            let first = usize::from(bytes[0]);
            let last = usize::from(bytes[bytes.len() - 1]);
            (bytes.len().wrapping_mul(13) ^ first.wrapping_mul(29) ^ last.wrapping_mul(37)) & 511
        });
        (bit / u64::BITS as usize, 1 << (bit % u64::BITS as usize))
    }
}

fn directory_layout(
    root: &Path,
    opened: &Directories,
    incomplete: &HashMap<PathBuf, io::Error>,
    progress: &ScanProgress<'_>,
) -> Result<DirectoryLayout, ScanAbort> {
    let layout = catalogue_timing();
    #[cfg(test)]
    let mut timing = std::env::var_os("ALTOVE_TEST_TRACE_NAME_INDEX")
        .map(|_| super::benchmark::PhaseTiming::start());
    // Retain depth-first row order independently of directory I/O completion order.
    let mut positions = Vec::with_capacity(progress.processed.load(Ordering::Relaxed));
    let mut listings = Vec::with_capacity(opened.len());
    let mut retain_listing = |listing: &Arc<DirectoryListing>| -> Result<u32, ScanAbort> {
        let index = u32::try_from(listings.len()).map_err(|_| ScanAbort::RowCapacity)?;
        u32::try_from(listing.len()).map_err(|_| ScanAbort::RowCapacity)?;
        // Keep partially read listings even if they cannot be reused on a later scan.
        listings.push(listing.clone());
        Ok(index)
    };
    let mut ranges = HashMap::with_capacity(opened.len() + incomplete.len());
    let mut issues = TreeReadIssues::default();
    let (root_key, root_listing) = opened.get_key_value(root).expect("opened root listing");
    let failed = SparsePathMap::new(incomplete);
    let root_error = failed.get(root);
    let root_unavailable = root_error.filter(|_| root_listing.is_empty());
    if let Some(error) = root_error.filter(|_| root_unavailable.is_none()) {
        issues.record_failure(error);
    }
    let mut stack = vec![(
        root_key,
        root_listing.iter().enumerate(),
        0,
        retain_listing(root_listing)?,
    )];
    while let Some((path, folder, start, listing)) = stack.last_mut() {
        let Some((offset, entry)) = folder.next() else {
            ranges.insert((*path).clone(), *start..positions.len());
            stack.pop();
            continue;
        };
        if positions.len().is_multiple_of(1_024) {
            progress.check()?;
        }
        positions.push(RowLocation {
            listing: *listing,
            offset: offset as u32,
        });
        if row_can_descend(entry) {
            let path = entry.directory_path().expect("directory row path");
            let error = failed.get(path);
            if let Some(error) = error {
                issues.record(error);
            }
            if let Some((key, child)) = opened.get_key_value(path) {
                stack.push((
                    key,
                    child.iter().enumerate(),
                    positions.len(),
                    retain_listing(child)?,
                ));
            } else if error.is_some() {
                ranges.insert(path.into(), positions.len()..positions.len());
            }
        }
    }
    #[cfg(test)]
    if let Some(timing) = &mut timing {
        timing.report("catalogue depth-first ordering");
    }
    progress.check()?;
    let rows = Arc::new(OrderedRows::from_listings(listings, positions));
    if let Some(started) = layout {
        eprintln!(
            "altove_perf search_catalogue_layout {:.3} {}",
            elapsed_ms(started),
            rows.len(),
        );
    }
    Ok(DirectoryLayout {
        rows,
        ranges: Arc::new(ranges),
        coverage: root_unavailable.map_or_else(
            || issues.finish(),
            |error| Coverage::unavailable(root, error),
        ),
    })
}

type OpenedDirectory = (
    DirectoryKey,
    Arc<DirectoryListing>,
    Option<io::Error>,
    u64,
    Option<Arc<[u64]>>,
);

fn open_directories(
    root: DirectoryKey,
    pool: Option<&rayon::ThreadPool>,
    ranged: bool,
    open: &(impl Fn(DirectoryKey) -> Result<OpenedDirectory, ScanAbort> + Sync),
) -> Result<Vec<Vec<OpenedDirectory>>, ScanAbort> {
    let Some(pool) = pool else {
        let mut folders = Vec::new();
        let mut pending = vec![root];
        while let Some(path) = pending.pop() {
            let folder = open(path)?;
            pending.extend(child_paths(&folder.1));
            folders.push(folder);
        }
        return Ok(vec![folders]);
    };
    let walk = DirectoryWalk {
        open,
        ranged,
        completed: (0..pool.current_num_threads())
            .map(|_| Mutex::default())
            .collect(),
        stopped: AtomicBool::new(false),
        failure: Mutex::new(None),
    };
    pool.scope(|scope| walk.visit(root, scope));
    if let Some(error) = walk.failure.into_inner().unwrap() {
        return Err(error);
    }
    Ok(walk
        .completed
        .into_iter()
        .map(|rows| rows.into_inner().unwrap())
        .collect())
}

struct DirectoryWalk<'a, F> {
    open: &'a F,
    ranged: bool,
    completed: Vec<Mutex<Vec<OpenedDirectory>>>,
    stopped: AtomicBool,
    failure: Mutex<Option<ScanAbort>>,
}

impl<F: Fn(DirectoryKey) -> Result<OpenedDirectory, ScanAbort> + Sync> DirectoryWalk<'_, F> {
    fn visit<'scope>(&'scope self, mut path: DirectoryKey, scope: &rayon::Scope<'scope>) {
        let worker = rayon::current_thread_index().expect("directory pool worker");
        while !self.stopped.load(Ordering::Relaxed) {
            let folder = match (self.open)(path) {
                Ok(folder) => folder,
                Err(error) => {
                    self.failure.lock().unwrap().get_or_insert(error);
                    self.stopped.store(true, Ordering::Relaxed);
                    return;
                }
            };
            if self.ranged && folder.1.len() >= MIN_DIRECTORY_RANGE_CHILDREN {
                let entries = folder.1.clone();
                self.completed[worker].lock().unwrap().push(folder);
                let Some(next) = self.schedule_wide(entries, scope) else {
                    return;
                };
                path = next;
                continue;
            }
            let mut children = child_paths(&folder.1);
            let next = children.next();
            for child in children {
                if self.stopped.load(Ordering::Relaxed) {
                    return;
                }
                scope.spawn(move |scope| self.visit(child, scope));
            }
            self.completed[worker].lock().unwrap().push(folder);
            let Some(next) = next else { return };
            path = next;
        }
    }

    fn schedule_wide<'scope>(
        &'scope self,
        entries: Arc<DirectoryListing>,
        scope: &rayon::Scope<'scope>,
    ) -> Option<DirectoryKey> {
        let children = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| row_can_descend(entry).then_some(index))
            .collect::<Vec<_>>();
        if children.len() < MIN_DIRECTORY_RANGE_CHILDREN {
            let mut paths = children
                .into_iter()
                .map(|index| child_key_at(&entries, index));
            let first = paths.next();
            for path in paths {
                if self.stopped.load(Ordering::Relaxed) {
                    return None;
                }
                scope.spawn(move |scope| self.visit(path, scope));
            }
            return first;
        }

        // Share the listing and distribute contiguous ranges of directory rows.
        // Each range can discover and schedule deeper work independently.
        let children = Arc::<[usize]>::from(children);
        let width = children.len().div_ceil(self.completed.len() * 2).max(4);
        for start in (width..children.len()).step_by(width) {
            let children = children.clone();
            let entries = entries.clone();
            scope.spawn(move |scope| {
                let end = (start + width).min(children.len());
                self.visit_range(&entries, &children[start..end], scope);
            });
        }
        let first = child_key_at(&entries, children[0]);
        scope.spawn(move |scope| self.visit_range(&entries, &children[1..width], scope));
        Some(first)
    }

    fn visit_range<'scope>(
        &'scope self,
        entries: &DirectoryListing,
        children: &[usize],
        scope: &rayon::Scope<'scope>,
    ) {
        for &index in children {
            if self.stopped.load(Ordering::Relaxed) {
                return;
            }
            self.visit(child_key_at(entries, index), scope);
        }
    }
}

fn child_key_at(entries: &DirectoryListing, index: usize) -> DirectoryKey {
    entries
        .get(index)
        .and_then(RowRef::shared_directory_path)
        .expect("directory row path")
}

fn child_paths(entries: &DirectoryListing) -> impl Iterator<Item = DirectoryKey> + '_ {
    entries
        .iter()
        .filter(|&entry| row_can_descend(entry))
        .filter_map(RowRef::shared_directory_path)
}

fn directory_range_memory(path: &Path) -> usize {
    directory_maps_memory() + directory_key_memory(path)
}

fn directory_maps_memory() -> usize {
    size_of::<(DirectoryKey, Range<usize>)>()
        + size_of::<(DirectoryKey, Arc<DirectoryListing>)>()
        + 2
}

fn can_descend(entry: &Entry) -> bool {
    entry.kind == EntryKind::Directory && !entry.metadata.is_reparse_point()
}

fn row_can_descend(entry: RowRef<'_>) -> bool {
    entry.kind() == EntryKind::Directory && entry.attributes() & browser::REPARSE_POINT == 0
}

fn traversable_path(entry: RowRef<'_>) -> Option<&Path> {
    row_can_descend(entry)
        .then(|| entry.directory_path())
        .flatten()
}

fn listing_memory(listing: &DirectoryListing) -> usize {
    listing
        .memory()
        .saturating_add(size_of::<RowLocation>().saturating_mul(listing.len()))
}

pub(super) fn directory_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let available = thread::available_parallelism().ok()?.get();
        let workers = directory_workers(available);
        #[cfg(any(test, feature = "search-perf"))]
        let workers = std::env::var("ALTOVE_TEST_CATALOGUE_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|&count| (1..=available).contains(&count))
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

#[cfg(windows)]
fn directory_workers(logical: usize) -> usize {
    use windows::Win32::{
        Foundation::ERROR_INSUFFICIENT_BUFFER,
        System::SystemInformation::{
            GetLogicalProcessorInformation, RelationProcessorCore,
            SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
        },
    };

    if logical > usize::BITS as usize {
        return logical;
    }
    let mut bytes = 0;
    if !matches!(
        unsafe { GetLogicalProcessorInformation(None, &mut bytes) },
        Err(error) if error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult()
    ) {
        return logical;
    }
    let width = size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
    let mut records =
        vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); (bytes as usize).div_ceil(width)];
    // The vector is aligned for this API's fixed-size records and is at
    // least as large as the buffer reported by the first call.
    if unsafe { GetLogicalProcessorInformation(Some(records.as_mut_ptr()), &mut bytes) }.is_err() {
        return logical;
    }
    records.truncate(bytes as usize / width);
    let threads_per_core = records
        .iter()
        .filter(|info| info.Relationship == RelationProcessorCore)
        .map(|info| info.ProcessorMask.count_ones());
    smt_directory_workers(logical, threads_per_core)
}

#[cfg(windows)]
fn smt_directory_workers(logical: usize, threads_per_core: impl Iterator<Item = u32>) -> usize {
    let mut physical = 0;
    for threads in threads_per_core {
        if threads != 2 {
            return logical;
        }
        physical += 1;
    }
    // Only tune the uniform SMT layout we measured. An incomplete CPU group
    // or a process with fewer available threads keeps its existing sizing.
    if physical >= 2 && physical * 2 == logical {
        // Fixed-drive enumeration benefits from some SMT overlap, but giving
        // it both threads on every core increased elapsed time on C:.
        physical + physical / 2
    } else {
        logical
    }
}

#[cfg(not(windows))]
fn directory_workers(logical: usize) -> usize {
    logical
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
        let memory = if bytes == 0 {
            self.memory.load(Ordering::Relaxed)
        } else {
            self.memory
                .fetch_add(bytes, Ordering::Relaxed)
                .saturating_add(bytes)
        };
        self.check_memory(memory)?;
        if count != 0 {
            self.processed.fetch_add(count, Ordering::Relaxed);
        }
        Ok(())
    }
}

fn read_dir(
    path: &Path,
    options: ListingOptions,
    progress: &ScanProgress<'_>,
) -> Result<(Vec<Entry>, Option<io::Error>), ScanAbort> {
    read_listing(path, options, progress, false).map(|(entries, error, _)| (entries, error))
}

type PackedListing = (Arc<DirectoryListing>, Option<io::Error>, Option<Arc<[u64]>>);

fn read_packed_listing(
    path: &Path,
    options: ListingOptions,
    progress: &ScanProgress<'_>,
    capture_ids: bool,
) -> Result<PackedListing, ScanAbort> {
    let mut builder = ListingBuilder::new(path);
    let mut first_error = None;
    let mut ids = capture_ids.then(Vec::<u64>::new);
    let mut charged = 0_usize;
    let mut counted = 0_usize;
    let opened = if capture_ids {
        super::local_directory::read_identified(path)
    } else {
        super::local_directory::read(path)
    };
    match opened {
        Ok(mut directory) => {
            let cache = cache_dir()
                .filter(|cache| listing_can_contain_cache(path, cache))
                .map(|cache| (cache, ChildPaths::new(path)));
            let mut scanned = 0_usize;
            loop {
                let Some(result) = directory.map_next(|row| {
                    if !options.is_visible_attributes(row.metadata.attributes)
                        || cache
                            .as_ref()
                            .is_some_and(|(cache, parent)| match row.name {
                                DirectoryName::Os(name) => parent.join(name).starts_with(cache),
                                #[cfg(windows)]
                                DirectoryName::Wide(name) => {
                                    use std::os::windows::ffi::OsStringExt;
                                    parent
                                        .join(&std::ffi::OsString::from_wide(name))
                                        .starts_with(cache)
                                }
                            })
                    {
                        return Some(false);
                    }
                    let file_id = row.file_id;
                    builder.push(row)?;
                    if let Some(identities) = &mut ids {
                        if let Some(id) = file_id {
                            identities.push(id);
                        } else {
                            ids = None;
                        }
                    }
                    Some(true)
                }) else {
                    break;
                };
                if scanned.is_multiple_of(256) {
                    progress.check()?;
                }
                scanned += 1;
                match result {
                    Ok(Some(true)) if builder.len().is_multiple_of(128) => {
                        let memory = builder.memory()
                            + size_of::<RowLocation>() * builder.len()
                            + ids
                                .as_ref()
                                .map_or(0, |ids| identity_memory(ids.capacity()));
                        progress.record(memory.saturating_sub(charged), builder.len() - counted)?;
                        charged = charged.max(memory);
                        counted = builder.len();
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => return Err(ScanAbort::RowCapacity),
                    Err(error) => record_listing_error(&mut first_error, error),
                }
            }
        }
        Err(error) => first_error = Some(error),
    }
    let completed = builder.finish();
    let ids = ids
        .filter(|_| first_error.is_none())
        .map(Arc::<[u64]>::from);
    let memory =
        listing_memory(&completed) + ids.as_ref().map_or(0, |ids| identity_memory(ids.len()));
    if charged > memory {
        progress
            .memory
            .fetch_sub(charged - memory, Ordering::Relaxed);
    }
    progress.record(memory.saturating_sub(charged), completed.len() - counted)?;
    Ok((completed, first_error, ids))
}

fn record_listing_error(first: &mut Option<io::Error>, error: io::Error) {
    // A permission error in this folder must not hide a later read failure
    // when the two are reported differently.
    if first.as_ref().is_none_or(|first| {
        first.kind() == io::ErrorKind::PermissionDenied
            && error.kind() != io::ErrorKind::PermissionDenied
    }) {
        *first = Some(error);
    }
}

type Listing = (Vec<Entry>, Option<io::Error>, Option<Vec<u64>>);

fn read_listing(
    path: &Path,
    options: ListingOptions,
    progress: &ScanProgress<'_>,
    capture_ids: bool,
) -> Result<Listing, ScanAbort> {
    let result = if capture_ids {
        super::local_directory::read_identified(path)
    } else {
        super::local_directory::read(path)
    };
    let mut directory = match result {
        Ok(directory) => directory,
        Err(error) => return Ok((Vec::new(), Some(error), None)),
    };
    let mut entries = Vec::new();
    let mut first_error: Option<io::Error> = None;
    let mut ids = capture_ids.then(Vec::new);
    let mut memory = if capture_ids { identity_memory(0) } else { 0 };
    let cache = cache_dir().filter(|cache| listing_can_contain_cache(path, cache));
    for (index, item) in std::iter::from_fn(|| directory.next_identified()).enumerate() {
        if index.is_multiple_of(256) {
            progress.check()?;
        }
        match item {
            Ok((entry, id))
                if options.is_visible(&entry)
                    && cache.is_none_or(|cache| !entry.path.starts_with(cache)) =>
            {
                memory += entry_memory(&entry);
                if let Some(identities) = &mut ids {
                    if let Some(id) = id {
                        identities.push(id);
                        memory += size_of::<u64>();
                    } else {
                        ids = None;
                    }
                }
                entries.push(entry);
                if entries.len().is_multiple_of(128) {
                    progress.record(memory, 128)?;
                    memory = 0;
                }
            }
            Ok(_) => {}
            Err(error) => record_listing_error(&mut first_error, error),
        }
    }
    progress.record(memory, entries.len() % 128)?;
    if first_error.is_some() {
        ids = None;
    }
    Ok((entries, first_error, ids))
}

fn identity_memory(count: usize) -> usize {
    size_of::<(DirectoryKey, Arc<[u64]>)>() + count * size_of::<u64>()
}

pub(super) fn listing_can_contain_cache(path: &Path, cache: &Path) -> bool {
    // A listing contains immediate children. Windows verbatim path joins can
    // also normalize the parent, so keep the per-entry check for those paths.
    matches!(path.components().next(), Some(std::path::Component::Prefix(prefix)) if prefix.kind().is_verbatim())
        || cache.parent() == Some(path)
        || path.starts_with(cache)
}

fn entry_memory(entry: &Entry) -> usize {
    size_of::<Entry>()
        + size_of::<RowLocation>()
        + entry.path.as_os_str().len()
        + entry.name.len()
        + 32
}

pub(super) fn cache_dir() -> Option<&'static Path> {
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
pub(super) fn fixed_drive(path: &Path) -> bool {
    use windows::{Win32::Storage::FileSystem::GetDriveTypeW, core::PCWSTR};
    browser::drive_letter(path).is_some_and(|letter| {
        let base = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
        // DRIVE_FIXED. Removable and remote locations use the non-persistent walker.
        unsafe { GetDriveTypeW(PCWSTR(base.as_ptr())) == 3 }
    })
}

#[cfg(not(windows))]
pub(super) fn fixed_drive(_: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_disk_stream_closes_a_full_queue_without_publishing_a_partial_snapshot() {
        let make_stream = || {
            let (send, receive) = flume::bounded(0);
            let tail = Arc::new(Mutex::new(None));
            let stream = PackedDiskStream {
                tail: tail.clone(),
                pending: Mutex::new(Some((send, PackedBatch::default()))),
                stopped: AtomicBool::new(false),
            };
            (stream, receive, tail)
        };
        let page = DirectoryListing::dense(Arc::from([Entry::new(
            "test.txt".into(),
            "test.txt".into(),
            EntryKind::File,
        )]));
        let (stream, receive, tail) = make_stream();
        for _ in 0..DISK_BATCH_ROWS {
            stream.record(&page);
        }
        assert!(!receive.is_disconnected());
        stream.record(&page);
        assert!(receive.is_disconnected());
        stream.finish(false);
        assert!(tail.lock().unwrap().is_none());

        let (stream, receive, tail) = make_stream();
        stream.record(&page);
        stream.finish(false);
        assert!(receive.is_disconnected());
        let (saved, partial) = tail.lock().unwrap().take().unwrap();
        assert!(!partial);
        assert_eq!(saved.len(), 1);
        assert!(Arc::ptr_eq(&saved[0], &page));
    }

    #[cfg(all(windows, feature = "search-perf"))]
    #[test]
    fn projected_results_only_publish_for_the_watched_generation() {
        let watch = ProjectedResults::default();
        let first = watch.generation();
        assert!(!watch.invalidate());
        assert!(!watch.publish(first));

        let next = watch.generation();
        assert!(watch.publish(next));
        assert!(watch.publish(next));
        assert!(watch.invalidate());
        assert!(!watch.invalidate());
        assert!(!watch.publish(next));
    }

    #[cfg(all(windows, feature = "search-perf"))]
    #[test]
    fn projected_leaf_parent_requires_live_identity_complete_read_and_no_new_match() {
        let fixture = Fixture::new();
        let parent = &fixture.0;
        fs::write(parent.join("unrelated.txt"), []).unwrap();
        let (volume, id) = super::super::local_directory::mft_scope_identity(parent).unwrap();
        let plan =
            super::super::MatchPlan::new("再照合", super::super::Options::default()).unwrap();
        let inspect = |expected, mut remaining, stop: bool| {
            projection_parent_has_match(
                parent,
                expected,
                ListingOptions::default(),
                &plan,
                &mut remaining,
                &|| stop,
            )
        };
        assert_eq!(inspect((volume, id), 1, false), Some(false));
        assert_eq!(inspect((volume, id), 0, false), None);
        assert_eq!(inspect((volume, id), 1, true), None);
        assert_eq!(inspect((volume, id ^ 1), 1, false), None);

        fs::rename(parent.join("unrelated.txt"), parent.join("新規-再照合.txt")).unwrap();
        assert_eq!(inspect((volume, id), 1, false), Some(true));
    }

    #[test]
    fn filtered_data_events_relist_parent_and_preserve_structural_events() {
        let root = PathBuf::from("scope");
        let directory = root.join("dir");
        let unrelated = PathBuf::from("neighbor").join("dir");
        let data = classify_paths(&root, [directory.clone(), unrelated], false).unwrap();
        assert_eq!(data.dirs, HashSet::from([root.clone()]));
        assert!(data.subtrees.is_empty());

        let mut merged = data;
        let structural = classify_paths(&root, [directory.clone()], true).unwrap();
        merged.merge(structural);
        assert_eq!(merged.subtrees, HashSet::from([directory]));
        assert!(classify_paths(&root, [root.clone()], true).unwrap().all);
    }

    #[test]
    fn restored_identity_fanout_matches_serial_for_hard_link_changes() {
        let root = PathBuf::from("scope");
        let left = root.join("left");
        let right = root.join("right");
        let directory = root.join("directory");
        let nested = right.join("nested");
        let left_link = left.join("first.txt");
        let right_link = right.join("second.txt");
        let dirs = Directories::from([
            (
                root.as_path().into(),
                DirectoryListing::dense(Arc::from([Entry::new(
                    directory.clone(),
                    "directory".into(),
                    EntryKind::Directory,
                )])),
            ),
            (
                left.as_path().into(),
                DirectoryListing::dense(Arc::from([Entry::new(
                    left_link.clone(),
                    "first.txt".into(),
                    EntryKind::File,
                )])),
            ),
            (
                right.as_path().into(),
                DirectoryListing::dense(Arc::from([
                    Entry::new(right_link.clone(), "second.txt".into(), EntryKind::File),
                    Entry::new(nested.clone(), "nested".into(), EntryKind::Directory),
                ])),
            ),
        ]);
        let identities = checkpoint::Identities::from([
            (root.into(), Arc::from([10])),
            (left.as_path().into(), Arc::from([42])),
            (right.as_path().into(), Arc::from([42, 11])),
        ]);
        let mut changes = HashMap::from([
            (
                10,
                IdentityChange {
                    relist_directory: true,
                    ..IdentityChange::default()
                },
            ),
            (
                11,
                IdentityChange {
                    relist_subtree: true,
                    ..IdentityChange::default()
                },
            ),
            (
                42,
                IdentityChange {
                    relist_parent: true,
                    ..IdentityChange::default()
                },
            ),
        ]);
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &AtomicUsize::new(0),
            should_stop: &|| false,
            limit: &unbounded,
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        for pool in [None, Some(&pool)] {
            let replay =
                replay_identity_changes(&dirs, &identities, &changes, &progress, pool).unwrap();
            assert_eq!(
                replay.dirty.dirs,
                HashSet::from([left.clone(), right.clone(), directory.clone()])
            );
            assert_eq!(replay.dirty.subtrees, HashSet::from([nested.clone()]));
            assert!(replay.saved_links.is_empty());
        }
        changes.get_mut(&42).unwrap().hard_link_change = true;
        for pool in [None, Some(&pool)] {
            let replay =
                replay_identity_changes(&dirs, &identities, &changes, &progress, pool).unwrap();
            assert_eq!(
                replay.dirty.dirs,
                HashSet::from([left.clone(), right.clone(), directory.clone()])
            );
            assert_eq!(
                replay.saved_links.into_iter().collect::<HashSet<_>>(),
                HashSet::from([(42, left_link.clone()), (42, right_link.clone())])
            );
        }
    }

    #[test]
    fn listing_cache_filter_only_checks_the_parent_and_cache_subtree() {
        let root = Path::new("data");
        let parent = root.join("Altove");
        let cache = parent.join("search-cache");
        assert!(!listing_can_contain_cache(root, &cache));
        assert!(!listing_can_contain_cache(
            &parent.join("search-other"),
            &cache
        ));
        assert!(listing_can_contain_cache(&parent, &cache));
        assert!(listing_can_contain_cache(&cache, &cache));
        assert!(listing_can_contain_cache(&cache.join("buffers"), &cache));
        #[cfg(windows)]
        assert!(listing_can_contain_cache(
            Path::new(r"\\?\C:\other"),
            &cache
        ));
    }

    fn unbounded() -> usize {
        usize::MAX
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let suffix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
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

    #[cfg(windows)]
    fn set_hidden(path: &Path) {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW},
            core::PCWSTR,
        };

        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        // The temporary path buffer contains a terminated Windows pathname.
        unsafe { SetFileAttributesW(PCWSTR(path.as_ptr()), FILE_ATTRIBUTE_HIDDEN) }.unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn catalogue_verifies_hidden_short_named_branches_without_invalidating_rows() {
        let fixture = Fixture::new();
        let visible = fixture.0.join("VisibleDirectory");
        let hidden = fixture.0.join("AppData");
        let below = hidden.join("child");
        fs::create_dir(&visible).unwrap();
        fs::create_dir_all(&below).unwrap();
        set_hidden(&hidden);
        let key = Key::new(fixture.0.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let before = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        assert!(!before.directories.contains_key(hidden.as_path()));
        assert!(might_list_directory(
            &before.directories[fixture.0.as_path()],
            &hidden
        ));

        let file = below.join("change.tmp");
        fs::write(&file, b"changed").unwrap();
        let mut dirty = Dirty {
            dirs: HashSet::from([fixture.0.clone(), below]),
            subtrees: HashSet::from([hidden, file]),
            ..Dirty::default()
        };
        let reconciled = reconcile_listings(&key, &before, &mut dirty, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&before.rows, &reconciled.rows));
    }

    #[cfg(windows)]
    #[test]
    fn catalogue_revalidates_ancestor_when_a_visible_branch_becomes_hidden() {
        let fixture = Fixture::new();
        let directory = fixture.0.join("AppData");
        let below = directory.join("child");
        fs::create_dir_all(&below).unwrap();
        let file = below.join("file.txt");
        fs::write(&file, b"before").unwrap();
        let key = Key::new(fixture.0.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let before = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        assert!(before.rows.iter().any(|row| row.path() == file));

        set_hidden(&directory);
        let mut dirty = Dirty {
            dirs: HashSet::from([fixture.0.join("APPDATA").join("child")]),
            ..Dirty::default()
        };
        assert!(
            reconcile_listings(&key, &before, &mut dirty, &|| false, &unbounded)
                .unwrap()
                .is_none()
        );
        assert!(dirty.subtrees.contains(&fixture.0));
        let rebased = scan(
            &key,
            Some(&before),
            &dirty,
            &processed,
            &|| false,
            &unbounded,
        )
        .unwrap();
        assert!(!rebased.rows.iter().any(|row| row.path() == file));
    }

    #[test]
    fn catalogue_reuses_identical_rows_after_a_file_notification() {
        use notify::event::ModifyKind;

        let fixture = Fixture::new();
        let root = &fixture.0;
        let file = root.join("note.txt");
        fs::write(&file, b"fixture").unwrap();
        let scope = Arc::new(Scope::new(Key::new(
            root.clone(),
            ListingOptions::default(),
        )));
        rebuild_scope(&scope, &|| false, &unbounded, false).unwrap();
        let before = scope
            .state
            .lock()
            .unwrap()
            .snapshot
            .as_ref()
            .unwrap()
            .rows
            .clone();

        let event = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(file.clone());
        scope.state.lock().unwrap().dirty = classify_change(root, Ok(event));
        assert!(rebuild_scope(&scope, &|| false, &unbounded, false).is_none());
        let state = scope.state.lock().unwrap();
        let after = state.snapshot.as_ref().unwrap();
        assert!(Arc::ptr_eq(&before, &after.rows));
        assert!(after.metadata.is_empty());
    }

    #[test]
    fn catalogue_verifies_nested_membership_on_a_directory_notification() {
        use notify::event::ModifyKind;

        let fixture = Fixture::new();
        let root = &fixture.0;
        let branch = root.join("branch");
        let nested = branch.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let removed = nested.join("before.txt");
        let added = nested.join("after.txt");
        fs::write(&removed, b"before").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let before = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let removed_row = before
            .rows
            .iter()
            .position(|entry| entry.path() == removed)
            .unwrap();

        fs::remove_file(&removed).unwrap();
        fs::write(&added, b"after").unwrap();
        let event = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(branch);
        let mut dirty = classify_change(root, Ok(event)).unwrap();
        let updated = reconcile_listings(&key, &before, &mut dirty, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&before.rows, &updated.rows));
        assert!(
            updated
                .delta
                .removed
                .contains(u32::try_from(removed_row).unwrap())
        );
        assert!(
            updated
                .delta
                .added
                .iter()
                .any(|row| row.entry.path == added)
        );
    }

    #[test]
    fn catalogue_replaces_complete_subtrees_and_falls_back_for_incomplete_ones() {
        use notify::event::ModifyKind;

        let fixture = Fixture::new();
        let root = &fixture.0;
        let branch = root.join("branch");
        let nested = branch.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let before = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let event = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(branch);
        let mut dirty = classify_change(root, Ok(event)).unwrap();

        let mut incomplete = before.clone();
        Arc::make_mut(&mut incomplete.directories).remove(nested.as_path());
        assert!(
            reconcile_listings(&key, &incomplete, &mut dirty, &|| false, &unbounded)
                .unwrap()
                .is_none()
        );

        let added = nested.join("new-directory");
        fs::create_dir(&added).unwrap();
        let updated = reconcile_listings(&key, &before, &mut dirty, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&before.rows, &updated.rows));
        assert!(updated.branch_deltas.contains_key(&nested));
        assert_eq!(updated.delta.added[0].entry.path, added);
    }

    #[test]
    fn catalogue_keeps_moved_subtrees_ordered_and_refreshes_their_new_paths() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let left = root.join("left");
        let right = root.join("right");
        let old = left.join("old");
        let new = right.join("new");
        fs::create_dir_all(old.join("nested")).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(old.join("nested").join("first.txt"), b"fixture").unwrap();
        fs::write(right.join("tail.txt"), b"tail").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let baseline = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();

        fs::rename(&old, &new).unwrap();
        let mut moved = Dirty {
            dirs: HashSet::from([left, right.clone()]),
            subtrees: HashSet::from([old, new.clone()]),
            ..Dirty::default()
        };
        let moved = reconcile_listings(&key, &baseline, &mut moved, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert_eq!(moved.branch_deltas.len(), 2);
        assert!(Arc::ptr_eq(&baseline.rows, &moved.rows));

        let nested = new.join("nested");
        let added = nested.join("second.txt");
        fs::write(&added, b"new arrival").unwrap();
        let mut changed = Dirty {
            dirs: HashSet::from([nested]),
            subtrees: HashSet::from([added]),
            ..Dirty::default()
        };
        let updated = reconcile_listings(&key, &moved, &mut changed, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&baseline.rows, &updated.rows));
        let actual = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        assert!(
            crate::search::merged_rows::merged_rows(updated.rows.iter(), &updated.delta)
                .map(RowRef::path)
                .eq(actual.rows.iter().map(RowRef::path))
        );

        let rebased = scan(
            &key,
            Some(&updated),
            &Dirty::default(),
            &processed,
            &|| false,
            &unbounded,
        )
        .unwrap();
        assert!(rebased.can_save_listings());
        assert!(
            rebased
                .rows
                .iter()
                .map(RowRef::path)
                .eq(actual.rows.iter().map(RowRef::path))
        );

        fs::rename(&right, root.join("right-renamed")).unwrap();
        let mut owner_only = Dirty {
            subtrees: HashSet::from([right]),
            ..Dirty::default()
        };
        let renamed = reconcile_listings(&key, &updated, &mut owner_only, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(renamed.branch_deltas.contains_key(root));
        let actual = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        assert!(
            crate::search::merged_rows::merged_rows(renamed.rows.iter(), &renamed.delta)
                .map(RowRef::path)
                .eq(actual.rows.iter().map(RowRef::path))
        );
    }

    #[cfg(windows)]
    #[test]
    fn catalogue_replay_resolves_hard_links_under_a_replaced_branch() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let branch = root.join("branch");
        let outside = root.join("outside");
        let source = outside.join("source.txt");
        fs::create_dir(&branch).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(&source, b"source").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let mut base = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let files = base
            .directories
            .iter()
            .map(|(parent, entries)| {
                let ids: Arc<[_]> = entries
                    .iter()
                    .map(|entry| super::super::local_directory::file_id(&entry.path()).unwrap())
                    .collect();
                (parent.clone(), ids)
            })
            .collect();
        base.file_identities = Some(Arc::new(checkpoint::FileIdentities {
            files,
            denied: HashMap::new(),
        }));

        let nested = branch.join("new");
        let alias = nested.join("alias.txt");
        fs::create_dir(&nested).unwrap();
        fs::hard_link(&source, &alias).unwrap();
        let mut dirty = Dirty {
            dirs: HashSet::from([branch.clone()]),
            ..Dirty::default()
        };
        let updated = reconcile_listings(&key, &base, &mut dirty, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &processed,
            should_stop: &|| false,
            limit: &unbounded,
        };
        let event = || {
            vec![super::super::resident_watch::WatchChange {
                path: alias.clone(),
                subtree: false,
            }]
        };
        let dirty = restored_dirty(&key, &updated, event(), None, &progress).unwrap();
        assert!(dirty.dirs.contains(&branch));
        assert!(dirty.dirs.contains(&outside));

        fs::remove_file(&alias).unwrap();
        assert!(restored_dirty(&key, &updated, event(), None, &progress).is_none());
    }

    #[test]
    fn catalogue_bounds_expanded_directory_notifications() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let branch = root.join("branch");
        fs::create_dir(&branch).unwrap();
        for number in 0..MAX_DIRECTORY_EVENT_FOLDERS {
            fs::create_dir(branch.join(number.to_string())).unwrap();
        }
        let existing = branch.join("0").join("existing.txt");
        fs::write(&existing, b"old").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let before = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let mut events = DirectoryEvents::default();
        assert_eq!(
            events.add(&before, &branch),
            Err("directory-event-capacity")
        );
        assert!(events.paths.is_empty());
        assert_eq!(events.prior_rows, 0);

        let dirty = || Dirty {
            dirs: HashSet::from([root.clone()]),
            subtrees: HashSet::from([branch.clone()]),
            ..Dirty::default()
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        fs::write(&existing, b"updated file").unwrap();
        for pool in [None, Some(&pool)] {
            let reused = reconcile_listings_with_pool(
                &key,
                &before,
                &mut dirty(),
                &|| false,
                &unbounded,
                pool,
            )
            .unwrap()
            .unwrap();
            assert!(Arc::ptr_eq(&before.rows, &reused.rows));
            assert_eq!(reused.coverage, before.coverage);
            assert_eq!(reused.metadata[&existing].size, Some(12));
            assert_eq!(reused.delta.row_count(), 0);
        }

        fs::write(branch.join("0").join("new.txt"), b"new").unwrap();
        let mut dirty = dirty();
        assert!(
            reconcile_listings_with_pool(
                &key,
                &before,
                &mut dirty,
                &|| false,
                &unbounded,
                Some(&pool)
            )
            .unwrap()
            .is_none()
        );
        assert!(dirty.subtrees.contains(&branch));
    }

    #[test]
    fn sparse_path_map_keeps_exact_and_normalized_path_matches() {
        let root = PathBuf::from("scope");
        let first = root.join("first");
        let same_name_elsewhere = root.join("other").join("first");
        let entries = HashMap::from([(root.clone(), 1), (first.clone(), 2)]);
        let index = SparsePathMap::new(&entries);
        assert_eq!(index.get(&root.join("")), Some(&1));
        assert_eq!(index.get(&first.join("")), Some(&2));
        assert_eq!(index.get(&same_name_elsewhere), None);
        assert_eq!(index.get(&root.join("missing")), None);

        let entries: HashMap<_, _> = (0..65)
            .map(|number| (root.join(number.to_string()), number))
            .collect();
        let index = SparsePathMap::new(&entries);
        assert_eq!(index.get(&root.join("64")), Some(&64));
        assert_eq!(index.get(&root.join("65")), None);
    }

    #[test]
    fn live_catalogue_shares_the_walked_key_with_the_listing_and_range() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let child = root.join("日本語");
        fs::create_dir(&child).unwrap();
        let snapshot = scan(
            &Key::new(root.clone(), ListingOptions::default()),
            None,
            &Dirty::all(),
            &AtomicUsize::new(0),
            &|| false,
            &unbounded,
        )
        .unwrap();
        let listed_key = snapshot.directories[root.as_path()]
            .get(0)
            .unwrap()
            .shared_directory_path()
            .unwrap();
        let (directory_key, _) = snapshot.directories.get_key_value(child.as_path()).unwrap();
        let (range_key, range) = snapshot.ranges.get_key_value(child.as_path()).unwrap();
        assert!(Arc::ptr_eq(&listed_key, directory_key));
        assert!(Arc::ptr_eq(directory_key, range_key));
        assert!(range.is_empty());
    }

    #[test]
    fn directory_layout_separates_denied_children_from_read_failures() {
        let root = PathBuf::from("scope");
        let denied = root.join("denied");
        let broken = root.join("broken");
        let visible = root.join("visible.txt");
        let mut opened = Directories::from([(
            root.as_path().into(),
            DirectoryListing::dense(Arc::from([
                Entry::new(denied.clone(), "denied".into(), EntryKind::Directory),
                Entry::new(broken.clone(), "broken".into(), EntryKind::Directory),
                Entry::new(visible.clone(), "visible.txt".into(), EntryKind::File),
            ])),
        )]);
        let processed = AtomicUsize::new(3);
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &processed,
            should_stop: &|| false,
            limit: &unbounded,
        };
        let mut incomplete =
            HashMap::from([(denied, io::Error::from(io::ErrorKind::PermissionDenied))]);
        let layout = directory_layout(&root, &opened, &incomplete, &progress).unwrap();
        assert_eq!(layout.rows.get(2).unwrap().path(), visible);
        assert_eq!(layout.coverage.denied, 1);
        assert!(layout.coverage.warning.is_none());
        assert!(layout.coverage.is_partial());

        let partial = broken.join("partial.txt");
        opened.insert(
            broken.as_path().into(),
            DirectoryListing::dense(Arc::from([Entry::new(
                partial.clone(),
                "partial.txt".into(),
                EntryKind::File,
            )])),
        );
        incomplete.insert(broken.clone(), io::Error::other("directory read failed"));
        processed.store(4, Ordering::Relaxed);
        let layout = directory_layout(&root, &opened, &incomplete, &progress).unwrap();
        assert_eq!(layout.ranges[broken.as_path()], 2..3);
        assert!(std::ptr::eq(
            layout.rows.get(2).unwrap().as_entry().unwrap(),
            opened[broken.as_path()].get(0).unwrap().as_entry().unwrap()
        ));
        opened.remove(broken.as_path());
        assert_eq!(layout.rows.get(2).unwrap().path(), partial);
        assert_eq!(layout.rows.get(3).unwrap().path(), visible);
        assert_eq!(layout.coverage.denied, 1);
        assert!(
            layout
                .coverage
                .warning
                .unwrap()
                .contains("directory read failed")
        );

        let unreadable_root = Directories::from([(
            root.as_path().into(),
            DirectoryListing::dense(Arc::from([])),
        )]);
        let incomplete = HashMap::from([(
            root.clone(),
            io::Error::from(io::ErrorKind::PermissionDenied),
        )]);
        let layout = directory_layout(&root, &unreadable_root, &incomplete, &progress).unwrap();
        assert_eq!(layout.rows.len(), 0);
        assert_eq!(layout.coverage.denied, 0);
        assert!(
            layout
                .coverage
                .warning
                .unwrap()
                .contains("アクセス権がありません")
        );
    }

    #[test]
    fn catalogue_reuses_only_verified_empty_denials() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let empty = root.join("denied");
        let partial = root.join("partial");
        fs::create_dir(&empty).unwrap();
        fs::create_dir(&partial).unwrap();
        fs::write(partial.join("known.txt"), b"visible before").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let mut before =
            scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let listings = Arc::make_mut(&mut before.directories);
        listings.remove(empty.as_path());
        listings.remove(partial.as_path());

        let mut memo = HashSet::new();
        let descendant = empty.join("unobserved").join("parent");
        let denied = revalidate_empty_denial(&key, &before, &descendant, &mut memo, |path| {
            assert_eq!(path, empty.as_path());
            Ok((
                Vec::new(),
                Some(io::Error::from(io::ErrorKind::PermissionDenied)),
            ))
        })
        .unwrap();
        assert_eq!(denied, PriorDenial::StillDenied);
        assert_eq!(
            revalidate_empty_denial(&key, &before, &empty, &mut memo, |_| panic!(
                "already verified"
            ))
            .unwrap(),
            PriorDenial::StillDenied
        );
        assert_eq!(
            revalidate_empty_denial(&key, &before, &partial, &mut memo, |_| panic!(
                "prior range has rows"
            ))
            .unwrap(),
            PriorDenial::NonemptyPriorRange
        );

        memo.clear();
        assert_eq!(
            revalidate_empty_denial(&key, &before, &empty, &mut memo, |_| Ok((Vec::new(), None)))
                .unwrap(),
            PriorDenial::NowListable
        );
        assert_eq!(
            revalidate_empty_denial(&key, &before, &empty, &mut memo, |_| {
                Ok((Vec::new(), Some(io::Error::from(io::ErrorKind::NotFound))))
            })
            .unwrap(),
            PriorDenial::OtherListingError
        );
        fs::remove_dir(&empty).unwrap();
        assert_eq!(
            revalidate_empty_denial(&key, &before, &empty, &mut memo, |_| panic!(
                "canonical path no longer exists"
            ))
            .unwrap(),
            PriorDenial::CanonicalPathUnreachable
        );
    }

    #[test]
    fn catalogue_updates_file_metadata_without_replacing_candidate_rows() {
        use notify::event::ModifyKind;

        let fixture = Fixture::new();
        let root = &fixture.0;
        let directory = root.join("directory");
        let file = root.join("note.txt");
        fs::create_dir(&directory).unwrap();
        fs::write(&file, b"fixture").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let before = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let dirty = |path: PathBuf| {
            let event = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path);
            classify_change(root, Ok(event)).unwrap()
        };
        assert!(
            reconcile_listings(&key, &before, &mut dirty(directory), &|| false, &unbounded)
                .unwrap()
                .is_some()
        );
        let base = before
            .rows
            .iter()
            .find(|entry| entry.path() == file)
            .unwrap()
            .metadata();
        fs::write(&file, b"new file length").unwrap();
        let mut changed = dirty(file.clone());
        assert!(
            reconcile_listings(&key, &before, &mut changed, &|| false, &|| before.memory)
                .unwrap()
                .is_none()
        );
        let updated = reconcile_listings(&key, &before, &mut changed, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&before.rows, &updated.rows));
        assert_eq!(updated.metadata[&file].size, Some(15));
        assert!(before.can_save_listings());
        assert!(!updated.can_save_listings());
        assert!(updated.memory > before.memory);

        fs::write(&file, b"fixture").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(base.modified.unwrap()))
            .unwrap();
        let restored = reconcile_listings(&key, &updated, &mut changed, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&before.rows, &restored.rows));
        assert!(restored.metadata.is_empty());
        assert!(restored.can_save_listings());
        assert_eq!(restored.memory, before.memory);
    }

    #[test]
    fn catalogue_reenumerates_override_parents_when_rebuilding_rows() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let edited = root.join("edited");
        let added = root.join("added");
        let file = edited.join("note.txt");
        fs::create_dir(&edited).unwrap();
        fs::create_dir(&added).unwrap();
        fs::write(&file, b"before").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let original = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        fs::write(&file, b"updated file length").unwrap();
        let mut changed = Dirty {
            dirs: HashSet::from([edited]),
            ..Dirty::default()
        };
        let first = reconcile_listings(&key, &original, &mut changed, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert_eq!(first.metadata[&file].size, Some(19));
        fs::create_dir(added.join("new-directory")).unwrap();
        let mut structural = Dirty {
            dirs: HashSet::from([added]),
            ..Dirty::default()
        };
        let patched = reconcile_listings(&key, &first, &mut structural, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        let rebuilt = scan(
            &key,
            Some(&patched),
            &structural,
            &processed,
            &|| false,
            &unbounded,
        )
        .unwrap();
        assert!(rebuilt.metadata.is_empty());
        assert_eq!(
            rebuilt
                .rows
                .iter()
                .find(|entry| entry.path() == file)
                .unwrap()
                .metadata()
                .size,
            Some(19)
        );
    }

    #[test]
    fn catalogue_merges_nested_insertions_and_deletions_in_depth_first_order() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let branch = root.join("middle");
        let old = branch.join("old.txt");
        let nested = branch.join("tail.txt");
        let before = root.join("alpha.txt");
        let after = root.join("zulu.txt");
        fs::create_dir(&branch).unwrap();
        fs::write(&old, b"old").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let original = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();

        fs::remove_file(&old).unwrap();
        fs::write(&nested, b"nested").unwrap();
        let mut nested_change = Dirty {
            dirs: HashSet::from([branch]),
            ..Dirty::default()
        };
        let first = reconcile_listings(&key, &original, &mut nested_change, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        fs::write(&before, b"before").unwrap();
        fs::write(&after, b"after").unwrap();
        let mut parent_change = Dirty {
            dirs: HashSet::from([root.clone()]),
            ..Dirty::default()
        };
        let second = reconcile_listings(&key, &first, &mut parent_change, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&original.rows, &second.rows));
        assert!(!second.can_save_listings());
        assert_eq!(second.delta.removed.iter().collect::<Vec<_>>(), [1]);
        assert_eq!(second.delta.added.len(), 3);
        let mut added = second.delta.added.iter().peekable();
        let mut merged = Vec::new();
        for index in 0..=second.rows.len() {
            while let Some(row) = added.next_if(|row| row.anchor == index) {
                merged.push(row.entry.path.as_path().into());
            }
            if let Some(row) = second.rows.get(index)
                && !second.delta.removed.contains(index as u32)
            {
                merged.push(row.path());
            }
        }
        let actual = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        assert!(merged.into_iter().eq(actual.rows.iter().map(RowRef::path)));

        let rebased = scan(
            &key,
            Some(&second),
            &Dirty::default(),
            &processed,
            &|| false,
            &unbounded,
        )
        .unwrap();
        assert!(rebased.delta.added.is_empty() && rebased.delta.removed.is_empty());
        assert!(rebased.can_save_listings());
        assert!(
            rebased
                .rows
                .iter()
                .map(RowRef::to_entry)
                .eq(actual.rows.iter().map(RowRef::to_entry))
        );
    }

    #[test]
    fn catalogue_replaces_overlay_metadata_when_a_file_becomes_a_delta_row() {
        let fixture = Fixture::new();
        let file = fixture.0.join("existing.txt");
        let added = fixture.0.join("new.txt");
        fs::write(&file, b"base").unwrap();
        let key = Key::new(fixture.0.clone(), ListingOptions::default());
        let processed = AtomicUsize::new(0);
        let original = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        let mut dirty = Dirty {
            dirs: HashSet::from([fixture.0.clone()]),
            ..Dirty::default()
        };
        fs::write(&file, b"updated").unwrap();
        let metadata_only = reconcile_listings(&key, &original, &mut dirty, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert_eq!(metadata_only.metadata[&file].size, Some(7));

        fs::write(&file, b"changed again").unwrap();
        fs::write(&added, b"new").unwrap();
        let replaced = reconcile_listings(&key, &metadata_only, &mut dirty, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&original.rows, &replaced.rows));
        assert!(replaced.metadata.is_empty());
        assert!(replaced.delta.removed.contains(0));
        assert_eq!(
            replaced
                .delta
                .added
                .iter()
                .find(|row| row.entry.path == file)
                .unwrap()
                .entry
                .metadata
                .size,
            Some(13)
        );

        fs::remove_file(&added).unwrap();
        let restored = reconcile_listings(&key, &replaced, &mut dirty, &|| false, &unbounded)
            .unwrap()
            .unwrap();
        assert!(restored.delta.added.is_empty() && restored.delta.removed.is_empty());
        assert_eq!(restored.metadata[&file].size, Some(13));
    }

    #[test]
    fn catalogue_keeps_detail_until_the_dirty_limit_is_exceeded() {
        let root = Path::new("root");
        let mut dirty = Dirty::default();
        let items = (0..MAX_DIRTY_PATHS).map(|row| root.join(row.to_string()));
        dirty.merge(Dirty {
            subtrees: items.collect(),
            ..Dirty::default()
        });
        assert!(!dirty.all);
        assert!(dirty.contains(&root.join("0").join("child")));
        assert!(!dirty.contains(&root.join("unchanged")));
        dirty.merge(Dirty {
            dirs: HashSet::from([root.to_owned()]),
            ..Dirty::default()
        });
        assert!(dirty.all);
        assert!(dirty.contains(&root.join("unchanged")));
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
        let coverage = super::super::scan_tree(
            &fixture.0,
            key.options(),
            &AtomicBool::new(false),
            |_, entry| depth_first.push(entry.path),
        );
        assert_eq!(coverage, Some(Coverage::default()));
        assert!(
            snapshot
                .rows
                .iter()
                .map(RowRef::path)
                .eq(depth_first.into_iter().map(std::borrow::Cow::<Path>::Owned))
        );
        assert_eq!(processed.load(Ordering::Relaxed), 48);
        assert_eq!(snapshot.directories.len(), 33);
    }

    #[test]
    fn parallel_catalogue_opens_descendants_without_waiting_for_a_slow_sibling() {
        let fixture = Fixture::new();
        let leaf = fixture.0.join("branch").join("leaf");
        let slow = fixture.0.join("slow");
        fs::create_dir_all(&leaf).unwrap();
        fs::create_dir(&slow).unwrap();
        let (finished, descendant) = flume::bounded(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let folders = open_directories(fixture.0.as_path().into(), Some(&pool), false, &|path| {
            if path.as_ref() == slow {
                descendant.recv_timeout(Duration::from_secs(5)).unwrap();
            } else if path.as_ref() == leaf {
                finished.send(()).unwrap();
            }
            let mut entries = fs::read_dir(&path)
                .unwrap()
                .map(|entry| Entry::from_dir_entry(&entry.unwrap()).unwrap())
                .collect::<Vec<_>>();
            entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
            Ok((path, DirectoryListing::dense(entries.into()), None, 0, None))
        })
        .unwrap();
        assert_eq!(folders.iter().map(Vec::len).sum::<usize>(), 4);
    }

    #[test]
    fn catalogue_directory_candidate_preserves_rows_across_range_boundary() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let root = PathBuf::from("scope");
        let denied = root.join("00");
        let nested = root.join("01").join("nested");
        for count in [
            MIN_DIRECTORY_RANGE_CHILDREN - 1,
            MIN_DIRECTORY_RANGE_CHILDREN,
        ] {
            let open = |path: DirectoryKey| {
                let entries = if path.as_ref() == root {
                    (0..count)
                        .map(|number| {
                            let name = format!("{number:02}");
                            Entry::new(root.join(&name), name.into(), EntryKind::Directory)
                        })
                        .collect::<Vec<_>>()
                } else if path.as_ref() == nested.parent().unwrap() {
                    vec![Entry::new(
                        nested.clone(),
                        "nested".into(),
                        EntryKind::Directory,
                    )]
                } else if path.as_ref() == nested {
                    vec![Entry::new(
                        nested.join("result.txt"),
                        "result.txt".into(),
                        EntryKind::File,
                    )]
                } else {
                    Vec::new()
                };
                let error =
                    (path.as_ref() == denied).then(|| io::ErrorKind::PermissionDenied.into());
                Ok((
                    path,
                    DirectoryListing::dense(entries.into()),
                    error,
                    0,
                    None,
                ))
            };
            let run = |ranged| {
                let mut opened = Directories::new();
                let mut incomplete = HashMap::new();
                for (path, entries, error, _, _) in
                    open_directories(root.as_path().into(), Some(&pool), ranged, &open)
                        .unwrap()
                        .into_iter()
                        .flatten()
                {
                    if let Some(error) = error {
                        incomplete.insert(path.as_ref().to_owned(), error);
                    }
                    assert!(opened.insert(path, entries).is_none());
                }
                assert_eq!(opened.len(), count + 2);
                let progress = ScanProgress {
                    memory: AtomicUsize::new(0),
                    processed: &AtomicUsize::new(count + 2),
                    should_stop: &|| false,
                    limit: &unbounded,
                };
                directory_layout(&root, &opened, &incomplete, &progress).unwrap()
            };
            let serial_schedule = run(false);
            let ranged_schedule = run(true);
            assert!(
                serial_schedule
                    .rows
                    .iter()
                    .map(RowRef::to_entry)
                    .eq(ranged_schedule.rows.iter().map(RowRef::to_entry))
            );
            assert_eq!(serial_schedule.ranges, ranged_schedule.ranges);
            assert_eq!(serial_schedule.coverage, ranged_schedule.coverage);
            assert_eq!(ranged_schedule.coverage.denied, 1);
        }
    }

    #[test]
    fn catalogue_directory_candidate_matches_serial_dirty_delta_and_skips_unreachable_branch() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let dirs = (0..5)
            .map(|number| root.join(number.to_string()))
            .collect::<Vec<_>>();
        let child = dirs[0].join("child");
        let independent = root.join("another").join("level");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&independent).unwrap();
        for dir in &dirs[1..] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(dirs[0].join("old.txt"), b"rename").unwrap();
        fs::write(dirs[1].join("delete.txt"), b"remove").unwrap();
        fs::write(dirs[2].join("update.txt"), b"size").unwrap();
        fs::write(child.join("nested.txt"), b"before").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let before = scan(
            &key,
            None,
            &Dirty::all(),
            &AtomicUsize::new(0),
            &|| false,
            &unbounded,
        )
        .unwrap();
        fs::rename(dirs[0].join("old.txt"), dirs[0].join("renamed.txt")).unwrap();
        fs::remove_file(dirs[1].join("delete.txt")).unwrap();
        fs::write(dirs[2].join("update.txt"), b"larger size").unwrap();
        fs::write(dirs[4].join("created.txt"), b"new").unwrap();
        fs::write(child.join("nested.txt"), b"new contents").unwrap();

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let paths = [
            dirs[1].as_path(),
            &independent,
            &dirs[2],
            &dirs[3],
            &dirs[4],
            &dirs[0],
            &child,
        ];
        let dirty = Dirty {
            dirs: paths.iter().map(|path| path.to_path_buf()).collect(),
            ..Dirty::default()
        };
        let eligible =
            eligible_dirty_listings(&paths, &dirty, &DirectoryEvents::default(), &before);
        assert_eq!(eligible, [true, true, true, true, true, false, false]);
        assert!(parallel_dirty_batch(&paths[..4], &eligible[..4], 0, &before, 2).is_empty());
        assert_eq!(
            parallel_dirty_batch(&paths, &eligible, 0, &before, 2),
            [(0, paths[0]), (2, paths[2]), (3, paths[3]), (4, paths[4])]
        );
        let dirty_paths = || Dirty {
            dirs: dirty.dirs.clone(),
            ..Dirty::default()
        };
        let run = |pool, dirty: &mut Dirty| {
            reconcile_listings_with_pool(&key, &before, dirty, &|| false, &unbounded, pool).unwrap()
        };
        let serial = run(None, &mut dirty_paths()).unwrap();
        let parallel = run(Some(&pool), &mut dirty_paths()).unwrap();
        assert!(Arc::ptr_eq(&serial.rows, &parallel.rows));
        assert!(serial.delta == parallel.delta);
        assert_eq!(parallel.metadata[&child.join("nested.txt")].size, Some(12));
        assert_eq!(serial.metadata, parallel.metadata);

        fs::rename(&dirs[0], root.join("moved")).unwrap();
        let mut removed_parent = dirty_paths();
        assert!(run(Some(&pool), &mut removed_parent).is_none());
        assert_eq!(removed_parent.subtrees, HashSet::from([root.clone()]));
    }

    #[test]
    #[ignore = "opt-in timing of live dirty-directory reads"]
    fn catalogue_directory_candidate_dirty_timing() {
        let fixture = Fixture::new();
        let key = Key::new(fixture.0.clone(), ListingOptions::default());
        let dirs: HashSet<_> = (0..32)
            .map(|number| {
                let dir = fixture.0.join(format!("directory-{number:02}"));
                fs::create_dir(&dir).unwrap();
                for row in 0..(32 + number % 4 * 32) {
                    fs::write(dir.join(format!("{row:03}.txt")), b"before").unwrap();
                }
                dir
            })
            .collect();
        let processed = AtomicUsize::new(0);
        let before = scan(&key, None, &Dirty::all(), &processed, &|| false, &unbounded).unwrap();
        for dir in &dirs {
            fs::write(dir.join("000.txt"), b"modified metadata").unwrap();
        }
        let pool = directory_pool().expect("benchmark requires at least two directory workers");
        let run = |parallel: bool| {
            let mut dirty = Dirty {
                dirs: dirs.clone(),
                ..Dirty::default()
            };
            let started = Instant::now();
            let snapshot = reconcile_listings_with_pool(
                &key,
                &before,
                &mut dirty,
                &|| false,
                &unbounded,
                parallel.then_some(pool),
            )
            .unwrap()
            .expect("all dirty directories are independently listable");
            (elapsed_ms(started), snapshot)
        };
        let (_, expected) = run(false);
        let mut serial = Vec::new();
        let mut parallel = Vec::new();
        for pair in 0..11 {
            for candidate in [pair % 2 != 0, pair % 2 == 0] {
                let (ms, snapshot) = run(candidate);
                assert!(Arc::ptr_eq(&snapshot.rows, &expected.rows));
                assert!(snapshot.delta == expected.delta);
                assert_eq!(snapshot.metadata, expected.metadata);
                if candidate {
                    parallel.push(ms);
                } else {
                    serial.push(ms);
                }
            }
        }
        serial.sort_by(f64::total_cmp);
        parallel.sort_by(f64::total_cmp);
        eprintln!(
            "altove_perf search_catalogue_dirty_compare {} {:.3} {:.3} {:.3} {:.3}",
            dirs.len(),
            serial[5],
            parallel[5],
            serial[10],
            parallel[10]
        );
    }

    #[test]
    fn catalogue_directory_candidate_discards_speculation_at_memory_and_cancel_boundaries() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        fs::write(root.join("entry.txt"), b"data").unwrap();
        let key = Key::new(root.clone(), ListingOptions::default());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let cancelled = AtomicBool::new(false);
        let processed = AtomicUsize::new(0);
        let progress = ScanProgress {
            memory: AtomicUsize::new(0),
            processed: &processed,
            should_stop: &|| cancelled.load(Ordering::Relaxed),
            limit: &|| 1,
        };
        assert!(
            prefetch_dirty_listings(&pool, &[(0, root)], &key, &progress)
                .unwrap()
                .is_none()
        );
        assert_eq!(progress.memory.load(Ordering::Relaxed), 0);
        assert_eq!(processed.load(Ordering::Relaxed), 0);
        cancelled.store(true, Ordering::Relaxed);
        assert!(matches!(
            prefetch_dirty_listings(&pool, &[(0, root)], &key, &progress),
            Err(ScanAbort::Preempted)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn directory_workers_tune_only_a_complete_uniform_smt_layout() {
        assert_eq!(smt_directory_workers(16, [2; 8].into_iter()), 12);
        assert_eq!(smt_directory_workers(4, [2; 2].into_iter()), 3);
        assert_eq!(smt_directory_workers(2, [2].into_iter()), 2);
        assert_eq!(
            smt_directory_workers(12, [2, 2, 2, 2, 1, 1, 1, 1].into_iter()),
            12
        );
        assert_eq!(smt_directory_workers(8, [2; 8].into_iter()), 8);
        assert_eq!(smt_directory_workers(16, std::iter::empty()), 16);
    }

    #[test]
    fn full_scan_settles_notifications_only_through_the_directory_open_sequence() {
        fn notification(parent: &Path, child: &str, sequence: u64) -> Dirty {
            let mut dirty = Dirty {
                dirs: HashSet::from([parent.to_owned()]),
                subtrees: HashSet::from([parent.join(child)]),
                ..Dirty::default()
            };
            dirty.record_notification(sequence);
            dirty
        }

        let fixture = Fixture::new();
        let branch = fixture.0.join("branch");
        fs::create_dir(&branch).unwrap();
        fs::write(branch.join("present.txt"), b"verified").unwrap();
        let scope = Scope::new(Key::new(fixture.0.clone(), ListingOptions::default()));
        scope.notification_sequence.store(4, Ordering::Release);
        scope.state.lock().unwrap().dirty = Some(notification(&branch, "present.txt", 4));
        let mut coverage = ScanCoverage {
            scope: &scope,
            verified: HashMap::new(),
            capture_ids: false,
            relisted: AtomicUsize::new(0),
            relist_limit: None,
        };
        let snapshot = scan_with_coverage(
            &scope.key,
            None,
            &Dirty::all(),
            &scope.processed,
            &|| false,
            &unbounded,
            Some(&mut coverage),
        )
        .unwrap();
        assert!(
            snapshot
                .rows
                .iter()
                .any(|entry| entry.path() == branch.join("present.txt"))
        );

        let mut pending = scope.state.lock().unwrap().dirty.take().unwrap();
        assert_eq!(pending.discard_verified(&coverage.verified), 1);
        assert!(pending.dirs.is_empty() && pending.subtrees.is_empty());

        pending.merge(notification(&branch, "late.txt", 5));
        pending.merge(notification(&branch, "queued-before-retry.txt", 3));
        assert_eq!(pending.discard_verified(&coverage.verified), 0);
        assert!(pending.subtrees.contains(&branch.join("late.txt")));
        pending.merge(Dirty::all());
        assert_eq!(pending.discard_verified(&coverage.verified), 0);
        assert!(pending.all);
    }

    #[test]
    fn incremental_scan_only_settles_notifications_for_fully_walked_children() {
        let fixture = Fixture::new();
        let branch = fixture.0.join("branch");
        let sibling = fixture.0.join("sibling");
        fs::create_dir(&branch).unwrap();
        fs::create_dir(&sibling).unwrap();
        let scope = Scope::new(Key::new(fixture.0.clone(), ListingOptions::default()));
        let previous = scan(
            &scope.key,
            None,
            &Dirty::all(),
            &scope.processed,
            &|| false,
            &unbounded,
        )
        .unwrap();
        let added = branch.join("new.txt");
        fs::write(&added, b"new").unwrap();
        scope.notification_sequence.store(2, Ordering::Release);
        let walked = Dirty {
            dirs: HashSet::from([fixture.0.clone()]),
            subtrees: HashSet::from([branch.clone()]),
            ..Dirty::default()
        };

        for extra_child in [None, Some(sibling.clone()), Some(fixture.0.join("SIBLING"))] {
            let mut walked = Dirty {
                dirs: walked.dirs.clone(),
                subtrees: walked.subtrees.clone(),
                ..Dirty::default()
            };
            if let Some(alias) = extra_child.as_ref().filter(|child| **child != sibling) {
                // The event used a spelling that cannot match the canonical row.
                walked.subtrees.insert(alias.clone());
            }
            let mut pending = Dirty {
                dirs: HashSet::from([fixture.0.clone(), branch.clone()]),
                subtrees: HashSet::from([branch.clone(), added.clone()]),
                ..Dirty::default()
            };
            if let Some(child) = &extra_child {
                pending.subtrees.insert(child.clone());
            }
            pending.record_notification(2);
            scope.state.lock().unwrap().dirty = Some(pending);
            let mut coverage = ScanCoverage {
                scope: &scope,
                verified: HashMap::new(),
                capture_ids: false,
                relisted: AtomicUsize::new(0),
                relist_limit: None,
            };
            let snapshot = scan_with_coverage(
                &scope.key,
                Some(&previous),
                &walked,
                &scope.processed,
                &|| false,
                &unbounded,
                Some(&mut coverage),
            )
            .unwrap();
            assert!(snapshot.rows.iter().any(|entry| entry.path() == added));
            assert!(Arc::ptr_eq(
                &snapshot.directories[sibling.as_path()],
                &previous.directories[sibling.as_path()],
            ));
            let mut pending = scope.state.lock().unwrap().dirty.take().unwrap();
            assert_eq!(
                pending.discard_verified(&coverage.verified),
                if extra_child.is_some() { 1 } else { 2 }
            );
            assert_eq!(pending.dirs.contains(&fixture.0), extra_child.is_some());
            assert!(!pending.dirs.contains(&branch));
        }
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
        let processed = AtomicUsize::new(0);
        let exact = scan(
            &scope.key,
            None,
            &Dirty::all(),
            &processed,
            &|| false,
            &unbounded,
        )
        .unwrap()
        .memory;
        assert!(rebuild_scope(&scope, &|| false, &|| exact - 1, false).is_none());
        {
            let mut state = scope.state.lock().unwrap();
            assert_eq!(state.direct, Some(DirectReason::MemoryLimit(exact - 1)));
            assert!(state.reconcile_memory_limit(exact - 1).is_none());
            assert!(state.direct.is_some());
            assert!(state.reconcile_memory_limit(exact).is_none());
            assert!(state.direct.is_none());
        }
        assert!(rebuild_scope(&scope, &|| false, &|| exact, false).is_some());
        let mut state = scope.state.lock().unwrap();
        assert!(state.reconcile_memory_limit(exact).is_none());
        let evicted = state.reconcile_memory_limit(exact - 1).unwrap();
        assert_eq!(evicted.memory, exact);
        assert_eq!(evicted.rows.get(0).unwrap().path(), result);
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
        assert!(rebuild_scope(&scope, &|| false, &limit, false).is_none());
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
        assert!(rebuild_scope(&scope, &|| true, &unbounded, false).is_none());
        mark_dirty(&scope, Dirty::all());
        {
            let state = scope.state.lock().unwrap();
            assert!(state.snapshot.is_none());
            assert!(state.dirty.is_some());
            assert!(state.direct.is_none());
            assert!(!state.queued);
        }
        assert!(rebuild_scope(&scope, &|| false, &unbounded, false).is_some());
        let state = scope.state.lock().unwrap();
        assert_eq!(
            state.snapshot.as_ref().unwrap().rows.get(0).unwrap().path(),
            result
        );
    }

    #[test]
    fn startup_checkpoint_miss_leaves_the_live_catalogue_available_on_demand() {
        let fixture = Fixture::new();
        let result = fixture.0.join("a-file.txt");
        fs::write(&result, b"fixture").unwrap();
        let scope = Arc::new(Scope::new(Key::new(
            fixture.0.clone(),
            ListingOptions::default(),
        )));

        assert!(rebuild_scope(&scope, &|| false, &unbounded, true).is_none());
        assert_eq!(scope.processed.load(Ordering::Relaxed), 0);
        {
            let state = scope.state.lock().unwrap();
            assert!(state.snapshot.is_none() && state.direct.is_none());
            assert!(state.dirty.as_ref().is_some_and(|dirty| dirty.all));
            assert!(!state.running && !state.queued);
        }

        rebuild_scope(&scope, &|| false, &unbounded, false);
        let state = scope.state.lock().unwrap();
        assert_eq!(
            state.snapshot.as_ref().unwrap().rows.get(0).unwrap().path(),
            result
        );
    }

    #[test]
    fn startup_checkpoint_only_yields_to_other_queued_work() {
        let root = Key::new(PathBuf::from("root"), ListingOptions::default());
        let other = Key::new(PathBuf::from("other"), ListingOptions::default());
        let mut queue = PrewarmQueue::default();

        assert!(queue.has_other_work(&root, 1));
        queue.pending = Some((root.clone(), PrewarmLease::default()));
        assert!(!queue.has_other_work(&root, 1));
        assert!(queue.has_other_work(&root, 2));
        assert!(queue.has_other_work(&other, 1));
    }

    #[cfg(all(windows, feature = "search-perf"))]
    #[test]
    fn fallback_prewarm_preview_hands_off_to_foreground_and_clears_unowned_preview() {
        use crate::{
            browser::RequestKey,
            search::{MatchPlan, Options, Request, Source, Spec},
        };

        let root = PathBuf::from("preview-root");
        let options = ListingOptions::default();
        let scope = Scope::new(Key::new(root.clone(), options));
        let request = Request {
            key: RequestKey {
                view: 1,
                generation: 1,
            },
            query_generation: 1,
            query: "report".into(),
            options: Options::default(),
            spec: Spec::default(),
            listing_root: None,
            source: Source::Tree {
                root: root.clone(),
                options,
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let plan = MatchPlan::new(&request.query, request.options).unwrap();
        let preview = Arc::new(LiveSearchPreview::new(&request, &root, plan.clone()));
        let other = Arc::new(LiveSearchPreview::new(&request, &root, plan));
        let prewarm = PrewarmPreview::start(&scope, &preview).unwrap();
        let foreground = {
            let _state = scope.state.lock().unwrap();
            Demand::new(&scope, Some(&preview))
        };
        assert!(PrewarmPreview::start(&scope, &other).is_none());
        drop(prewarm);
        assert!(scope.preview_pending.load(Ordering::Relaxed));
        assert_eq!(
            scope.preview.lock().unwrap().subscriber.as_ptr(),
            Arc::as_ptr(&preview)
        );
        drop(foreground);
        assert!(!scope.preview_pending.load(Ordering::Relaxed));

        let prewarm = PrewarmPreview::start(&scope, &preview).unwrap();
        let foreground = {
            let _state = scope.state.lock().unwrap();
            Demand::new(&scope, None)
        };
        drop(prewarm);
        assert!(!scope.preview_pending.load(Ordering::Relaxed));
        drop(foreground);
    }

    #[cfg(all(windows, feature = "search-perf"))]
    #[test]
    fn fallback_prewarm_lease_stops_on_cancellation_or_mft_success() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let lease = PrewarmLease {
            checkpoint_only: false,
            fallback: Some(FallbackPrewarm {
                cancelled: cancelled.clone(),
                stop: stop.clone(),
                preview: None,
            }),
        };
        assert!(!lease.stopped());
        cancelled.store(true, Ordering::Relaxed);
        assert!(lease.stopped());
        cancelled.store(false, Ordering::Relaxed);
        stop.store(true, Ordering::Relaxed);
        assert!(lease.stopped());
        assert!(!PrewarmLease::default().stopped());
    }

    #[test]
    fn catalogue_progress_runs_without_locking_out_the_index_publisher() {
        let scope = Arc::new(Scope::new(Key::new(
            PathBuf::new(),
            ListingOptions::default(),
        )));
        scope.state.lock().unwrap().running = true;
        let cancelled = AtomicBool::new(false);
        let result = read_scope(&scope, &cancelled, None, &mut |processed| {
            assert_eq!(processed, 0);
            let mut state = scope.state.try_lock().unwrap();
            state.running = false;
            state.dirty = None;
            state.snapshot = Some(Snapshot {
                directories: Arc::new(Directories::new()),
                ranges: Arc::default(),
                rows: Arc::default(),
                metadata: Arc::default(),
                metadata_memory: 0,
                folder_deltas: Arc::default(),
                branch_deltas: Arc::default(),
                delta: Arc::default(),
                delta_memory: 0,
                coverage: Coverage::default(),
                memory: 0,
                file_identities: None,
                restored: false,
            });
        });
        assert!(matches!(
            result,
            Some(Read::Ready(
                _,
                Coverage {
                    denied: 0,
                    warning: None
                },
                _,
                _,
                false
            ))
        ));
        assert!(matches!(
            read_scope(&scope, &cancelled, None, &mut |_| panic!(
                "warm read reported progress"
            )),
            Some(Read::Ready(
                _,
                Coverage {
                    denied: 0,
                    warning: None
                },
                _,
                _,
                false
            ))
        ));
    }

    #[test]
    fn live_preview_returns_a_match_while_the_catalogue_is_still_running() {
        use crate::{
            browser::RequestKey,
            search::{MatchPlan, Options, Request, Source, Spec},
        };

        let root = PathBuf::from("preview-root");
        let options = ListingOptions::default();
        let scope = Arc::new(Scope::new(Key::new(root.clone(), options)));
        scope.state.lock().unwrap().running = true;
        let request = Request {
            key: RequestKey {
                view: 1,
                generation: 2,
            },
            query_generation: 3,
            query: "report".into(),
            options: Options::default(),
            spec: Spec::default(),
            listing_root: None,
            source: Source::Tree {
                root: root.clone(),
                options,
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let plan = MatchPlan::new(&request.query, request.options).unwrap();
        let preview = Arc::new(LiveSearchPreview::new(&request, &root, plan));
        let (registered, wait) = flume::bounded(1);
        let (show, visible) = flume::bounded(1);
        thread::scope(|threads| {
            let reader = threads.spawn(|| {
                read_scope(&scope, &request.cancelled, Some(&preview), &mut |_| {
                    let _ = registered.try_send(());
                    if let Some(entry) = preview.take() {
                        let _ = show.try_send(entry.path);
                    }
                })
            });
            let first = wait.recv_timeout(Duration::from_secs(3)).and_then(|()| {
                scope.preview_listing(
                    [
                        Entry::new(
                            root.join("monthlyreport.txt"),
                            "monthlyreport.txt".into(),
                            EntryKind::File,
                        ),
                        Entry::new(
                            root.join("Report.txt"),
                            "Report.txt".into(),
                            EntryKind::File,
                        ),
                    ]
                    .iter()
                    .map(RowRef::from),
                );
                visible.recv_timeout(Duration::from_secs(3))
            });
            request.cancelled.store(true, Ordering::Relaxed);
            scope.ready.notify_all();
            assert!(reader.join().unwrap().is_none());
            assert!(scope.state.lock().unwrap().snapshot.is_none());
            assert_eq!(first.unwrap(), root.join("monthlyreport.txt"));
            assert!(!scope.preview_pending.load(Ordering::Relaxed));
        });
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
            &original.directories[unchanged.as_path()],
            &updated.directories[unchanged.as_path()]
        ));
        assert!(updated.rows.iter().any(|row| row.path() == after));
        assert!(
            updated
                .rows
                .iter()
                .any(|row| row.path() == from.join("alias.txt"))
        );
        assert!(!updated.rows.iter().any(|row| row.path() == before));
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

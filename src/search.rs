use std::{
    borrow::{Borrow, Cow},
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use crate::browser::REPARSE_POINT;
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use roaring::RoaringBitmap;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

use crate::browser::{self, Entry, EntryKind, EntryMetadata, ListingOptions, RequestKey};
use rows::{RowRef, RowView, Rows};

#[cfg(all(test, windows))]
mod benchmark;
mod catalogue;
mod content;
mod disk_index;
#[cfg(windows)]
mod filtered_watch;
mod journal;
mod local_directory;
mod merged_rows;
mod mft;
mod name_index;
mod path_query;
mod preview_index;
mod resident_watch;
mod rows;

pub use content::Preview;
pub(crate) use content::run_extract_worker;
pub(crate) use resident_watch::run_worker as run_resident_watch;

pub(crate) fn run_mft_worker(
    arguments: &mut std::iter::Peekable<impl Iterator<Item = std::ffi::OsString>>,
) -> bool {
    mft::run_worker(arguments)
}

#[cfg(all(windows, feature = "search-perf"))]
pub(crate) fn run_mft_audit(
    arguments: &mut std::iter::Peekable<impl Iterator<Item = std::ffi::OsString>>,
) {
    let _ = mft::audit::run_worker(arguments);
}

pub(crate) const DEFAULT_INDEX_MEMORY_MIB: u32 = 180;
pub(crate) const INDEX_MEMORY_PRESETS_MIB: &[u32] =
    &[180, 512, 1_024, 2_048, 4_096, 8_192, 16_384, 32_768];
pub(crate) const DEFAULT_DISK_INDEX_GIB: u32 = 4;
pub(crate) const MAX_DISK_INDEX_GIB: u32 = 32;
static RESIDENT_WATCH_PREFERENCE: AtomicBool = AtomicBool::new(false);
static MFT_PREVIEW: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SearchBackend {
    Mft,
    #[default]
    #[serde(other)]
    Directory,
}

pub(crate) fn set_backend(backend: SearchBackend) {
    let enabled = backend == SearchBackend::Mft;
    if MFT_PREVIEW.swap(enabled, Ordering::AcqRel) != enabled {
        if !enabled {
            mft::release_access();
        }
        if INDEX_MEMORY_MIB.load(Ordering::Relaxed) >= MIN_MFT_RESIDENT_TOTAL_MIB {
            notify_index_memory_change();
        }
    }
}

pub(crate) fn request_mft_access(owner: isize) -> bool {
    #[cfg(feature = "ui-test-visuals")]
    if deny_mft_uac_for_test() {
        return false;
    }
    mft::request_access(owner)
}

pub(crate) fn mft_access_available() -> bool {
    mft::available()
}

#[cfg(feature = "ui-test-visuals")]
fn deny_mft_uac_for_test() -> bool {
    std::env::var_os("ALTOVE_TEST_DENY_MFT_UAC").is_some_and(|value| value == "1")
}

pub(crate) fn report_mft_test_hook() {
    #[cfg(feature = "ui-test-visuals")]
    if deny_mft_uac_for_test() {
        eprintln!("altove_test mft_uac_denial_ready");
    }
}

fn mft_preview_enabled() -> bool {
    MFT_PREVIEW.load(Ordering::Acquire)
}

#[cfg(any(test, feature = "search-perf"))]
fn parallel_search_mode() -> &'static str {
    static MODE: LazyLock<&'static str> = LazyLock::new(|| {
        if std::env::var_os("ALTOVE_PERF").is_none() {
            return "baseline";
        }
        match std::env::var("ALTOVE_TEST_PARALLEL_SEARCH").as_deref() {
            Ok("catalogue") => "catalogue",
            Ok("vectors") => "vectors",
            Ok("both") => "both",
            _ => "baseline",
        }
    });
    *MODE
}

fn parallel_catalogue_enabled() -> bool {
    #[cfg(any(test, feature = "search-perf"))]
    return matches!(parallel_search_mode(), "catalogue" | "both");
    #[cfg(not(any(test, feature = "search-perf")))]
    false
}

fn parallel_vectors_enabled() -> bool {
    #[cfg(any(test, feature = "search-perf"))]
    return matches!(parallel_search_mode(), "vectors" | "both");
    #[cfg(not(any(test, feature = "search-perf")))]
    false
}

#[cfg(feature = "search-perf")]
pub(crate) fn log_parallel_search_mode() {
    if search_performance_trace() {
        eprintln!(
            "altove_perf search_parallel_mode {}",
            parallel_search_mode()
        );
    }
}

#[cfg(feature = "search-perf")]
pub(crate) fn perf_ordered_digest(entries: &[Entry]) {
    eprintln!(
        "altove_perf search_ordered_digest {} {:016x}",
        entries.len(),
        ordered_digest(entries),
    );
}

#[cfg(feature = "search-perf")]
fn ordered_digest(entries: &[Entry]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let mut hash = DefaultHasher::new();
    entries.len().hash(&mut hash);
    for entry in entries {
        entry.path.as_os_str().hash(&mut hash);
    }
    hash.finish()
}

#[cfg(feature = "search-perf")]
fn search_performance_trace() -> bool {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| std::env::var_os("ALTOVE_PERF").is_some());
    *ENABLED
}

#[cfg(feature = "search-perf")]
pub(crate) fn perf_requested_query(query: &str) -> bool {
    static EXPECTED: LazyLock<Option<std::ffi::OsString>> =
        LazyLock::new(|| std::env::var_os("ALTOVE_TEST_RENDER_EXPECT_QUERY"));
    EXPECTED.as_ref().is_none_or(|expected| expected == query)
}

#[cfg(feature = "search-perf")]
fn perf_lap(previous: &mut Option<Instant>) -> f64 {
    previous.as_mut().map_or(0.0, |started| {
        let next = Instant::now();
        let elapsed = next.duration_since(*started).as_secs_f64() * 1_000.0;
        *started = next;
        elapsed
    })
}

#[cfg(all(windows, feature = "search-perf"))]
fn process_cpu_sample() -> Option<(u64, u64)> {
    use windows::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentProcess, GetProcessTimes},
    };

    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // The process pseudo-handle and output values remain live for the call.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }
    .ok()?;
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    Some((ticks(user), ticks(kernel)))
}

pub(crate) fn set_disk_index_gib(gib: u32) {
    disk_index::set_budget_mib(gib.min(MAX_DISK_INDEX_GIB) * 1_024);
    resident_watch::set_enabled(gib > 0 && RESIDENT_WATCH_PREFERENCE.load(Ordering::Acquire));
}

pub(crate) fn set_resident_watch(enabled: bool) {
    RESIDENT_WATCH_PREFERENCE.store(enabled, Ordering::Release);
    resident_watch::set_enabled(enabled && disk_index::enabled());
}

pub(crate) fn close_disk_index() {
    disk_index::close();
}

pub(crate) fn clear_disk_index() -> Result<(), String> {
    disk_index::clear()
}

pub(crate) fn flush_disk_index(timeout: Duration) -> bool {
    !disk_index::enabled() || catalogue::flush_disk(Instant::now() + timeout)
}

pub(crate) fn saving_disk_index() -> bool {
    disk_index::enabled() && catalogue::saving()
}

const MIB: usize = 1_024 * 1_024;
const MIN_MFT_RESIDENT_TOTAL_MIB: u32 = 512;
static INDEX_MEMORY_MIB: AtomicU32 = AtomicU32::new(DEFAULT_INDEX_MEMORY_MIB);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IndexMemoryLimits {
    catalogue: usize,
    candidate_cache: usize,
    candidate_build: usize,
}

pub(crate) fn normalize_index_memory_mib(mib: u32) -> u32 {
    mib.clamp(
        DEFAULT_INDEX_MEMORY_MIB,
        INDEX_MEMORY_PRESETS_MIB[INDEX_MEMORY_PRESETS_MIB.len() - 1],
    )
}

fn split_index_memory(mib: u32, mft_enabled: bool, unlimited: bool) -> (IndexMemoryLimits, u32) {
    if unlimited {
        return (
            IndexMemoryLimits {
                catalogue: usize::MAX,
                candidate_cache: usize::MAX,
                candidate_build: usize::MAX,
            },
            if mft_enabled { u32::MAX } else { 0 },
        );
    }
    let total = (mib as usize).saturating_mul(MIB);
    let catalogue = (total / 9) * 5;
    let candidate_memory = total - catalogue;
    // Leave the catalogue's budget intact. At higher budgets, share candidate
    // memory with the MFT inventory, rounded down to whole MiB for the broker.
    let mft_mib = if mft_enabled && mib >= MIN_MFT_RESIDENT_TOTAL_MIB {
        (candidate_memory / (2 * MIB)) as u32
    } else {
        0
    };
    let candidate_cache = candidate_memory - mft_mib as usize * MIB;
    (
        IndexMemoryLimits {
            catalogue,
            candidate_cache,
            candidate_build: candidate_cache / 5 * 3,
        },
        mft_mib,
    )
}

fn unlimited_index_memory() -> bool {
    #[cfg(any(test, feature = "search-perf"))]
    {
        static UNLIMITED: LazyLock<bool> =
            LazyLock::new(|| std::env::var_os("ALTOVE_TEST_UNLIMITED_SEARCH_MEMORY").is_some());
        *UNLIMITED
    }
    #[cfg(not(any(test, feature = "search-perf")))]
    false
}

fn current_index_memory() -> (IndexMemoryLimits, u32) {
    split_index_memory(
        INDEX_MEMORY_MIB.load(Ordering::Relaxed),
        cfg!(windows) && mft_preview_enabled(),
        unlimited_index_memory(),
    )
}

fn index_memory_limits() -> IndexMemoryLimits {
    current_index_memory().0
}

pub(in crate::search) fn mft_resident_budget_mib() -> u32 {
    current_index_memory().1
}

fn notify_index_memory_change() {
    static CHANGES: LazyLock<Option<flume::Sender<()>>> = LazyLock::new(|| {
        let (sender, receiver) = flume::bounded(1);
        thread::Builder::new()
            .name("altove-index-memory".into())
            .spawn(move || {
                while receiver.recv().is_ok() {
                    catalogue::memory_limit_changed();
                    name_index::memory_limit_changed();
                }
            })
            .ok()?;
        Some(sender)
    });
    if let Some(sender) = CHANGES.as_ref() {
        let _ = sender.try_send(());
    }
}

pub(crate) fn set_index_memory_mib(mib: u32) {
    let mib = normalize_index_memory_mib(mib);
    let before = mft_resident_budget_mib();
    if INDEX_MEMORY_MIB.swap(mib, Ordering::Relaxed) != mib {
        if mft_resident_budget_mib() != before {
            mft::clear_resident();
        }
        notify_index_memory_change();
    }
}

const RESULT_LIMIT: usize = 100;
const QUEUE_CAPACITY: usize = 16;
const DELIVERY_INTERVAL: Duration = Duration::from_millis(25);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const PARALLEL_THRESHOLD: usize = 4_096;
const RANK_CHUNK: usize = 1_024;
const LOCAL_READS: usize = 4;
const CONTENT_BATCH: usize = 32;

static SEARCH_CPU: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
    let workers = thread::available_parallelism().map_or(1, |cores| cores.get());
    #[cfg(feature = "ui-test-visuals")]
    let workers = std::env::var("ALTOVE_TEST_SEARCH_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|&count| (1..=workers).contains(&count))
        .unwrap_or(workers);
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .thread_name(|index| format!("altove-search-cpu-{index}"))
        .build()
        .ok()
});

static LOCAL_CONTENT: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(LOCAL_READS)
        .thread_name(|index| format!("altove-search-read-{index}"))
        .build()
        .ok()
});
static REMOTE_CONTENT: Mutex<()> = Mutex::new(());

fn search_pool(rows: usize) -> Option<&'static rayon::ThreadPool> {
    if rows < PARALLEL_THRESHOLD {
        return None;
    }
    SEARCH_CPU
        .as_ref()
        .filter(|pool| pool.current_num_threads() > 1)
}

fn lower_index_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // The current-thread pseudo-handle stays valid for this call and is not owned.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
}

pub enum Event {
    Progress {
        key: RequestKey,
        query_generation: u64,
        processed: usize,
    },
    Batch(Finished),
    DiskBatch(Finished),
    Finished(Finished),
    ScopeChanged(PathBuf),
}

pub struct Finished {
    pub key: RequestKey,
    pub query_generation: u64,
    pub entries: Arc<[Entry]>,
    pub coverage: Coverage,
    pub invalid_pattern: Option<String>,
    pub previews: HashMap<PathBuf, Preview>,
    pub skipped: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    pub denied: usize,
    pub warning: Option<String>,
}

impl Coverage {
    fn is_partial(&self) -> bool {
        self.denied > 0 || self.warning.is_some()
    }

    fn unavailable(root: &Path, error: &io::Error) -> Self {
        Self {
            denied: 0,
            warning: Some(format!(
                "検索先を読み取れません · {} · {}",
                root.display(),
                read_error_label(error)
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub match_case: bool,
    pub whole_word: bool,
    pub regex: bool,
}

impl Options {
    pub fn pattern(self, query: &str) -> &str {
        if self.regex { query } else { query.trim() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    Name,
    Path,
    Content,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub extension: Option<String>,
    pub kind: Option<EntryKind>,
    pub required_attributes: u32,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        self.extension.is_none() && self.kind.is_none() && self.required_attributes == 0
    }

    fn normalize(&mut self) {
        self.extension = self.extension.take().and_then(|extension| {
            let extension = extension.trim().trim_start_matches('.');
            (!extension.is_empty()).then(|| name_index::folded(extension))
        });
    }

    fn matches<'a>(&self, entry: impl Into<RowRef<'a>>) -> bool {
        let entry = entry.into();
        self.kind.is_none_or(|kind| kind == entry.kind())
            && entry.attributes() & self.required_attributes == self.required_attributes
            && self
                .extension
                .as_ref()
                .is_none_or(|ext| name_index::extension(entry).as_deref() == Some(ext.as_str()))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spec {
    pub target: Target,
    pub filter: Filter,
    pub cp932: bool,
    pub cache_content: bool,
}

#[derive(Clone)]
struct Request {
    key: RequestKey,
    query_generation: u64,
    query: String,
    options: Options,
    spec: Spec,
    listing_root: Option<PathBuf>,
    source: Source,
    cancelled: Arc<AtomicBool>,
}

impl Request {
    fn root(&self) -> Option<&Path> {
        match &self.source {
            Source::Listing(_) => self.listing_root.as_deref(),
            Source::Tree { root, .. } => Some(root),
        }
    }

    fn normalized_query(&self) -> Cow<'_, str> {
        let raw = self.options.pattern(&self.query);
        if self.spec.target == Target::Path
            && cfg!(windows)
            && !self.options.regex
            && raw.contains('/')
        {
            Cow::Owned(raw.replace('/', "\\"))
        } else {
            Cow::Borrowed(raw)
        }
    }
}

pub fn clear_content_cache() -> Result<(), String> {
    content::clear_cache()
}

pub fn invalidate_scope(path: &Path) {
    catalogue::invalidate(path);
}

#[cfg(all(windows, feature = "search-perf"))]
fn checkpoint_projection_enabled() -> bool {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| std::env::var("ALTOVE_TEST_CHECKPOINT_PROJECTION").as_deref() == Ok("1"));
    *ENABLED
}

pub(crate) fn prepare_nested(root: PathBuf, options: ListingOptions) {
    #[cfg(all(windows, feature = "search-perf"))]
    if checkpoint_projection_enabled() {
        return;
    }
    #[cfg(all(windows, feature = "search-perf"))]
    if let Some(mode) = mft_experiment_mode() {
        if mode.is_probe() {
            return;
        }
        if mode == MftExperiment::Prepared && mft_preview_enabled() {
            mft::prepare_experimental(root, options);
            return;
        }
    }
    catalogue::prewarm(root, options);
}

pub(crate) fn prepare_saved_volume(root: &Path, options: ListingOptions) {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};

        #[cfg(feature = "search-perf")]
        if mft_experiment_mode().is_some() || checkpoint_projection_enabled() {
            return;
        }
        if !disk_index::enabled() || !resident_watch::enabled() {
            return;
        }
        let mut path = root.components();
        if let Some(Component::Prefix(prefix)) = path.next()
            && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            && path.next() == Some(Component::RootDir)
            && path.next().is_none()
        {
            catalogue::prewarm_checkpoint(root.to_path_buf(), options);
        }
    }
    #[cfg(not(windows))]
    let _ = (root, options);
}

#[derive(Clone)]
enum Source {
    Listing(Arc<[Entry]>),
    Tree {
        root: PathBuf,
        options: ListingOptions,
    },
}

#[derive(Clone, Copy)]
enum Lane {
    Listing,
    Classify,
    Local,
    Remote,
}

impl From<browser::Lane> for Lane {
    fn from(lane: browser::Lane) -> Self {
        match lane {
            browser::Lane::Classify => Self::Classify,
            browser::Lane::Local => Self::Local,
            browser::Lane::Remote => Self::Remote,
        }
    }
}

#[derive(Default)]
struct SearchState {
    // The view limit bounds the queue, with at most one pending search per view.
    listing: VecDeque<Request>,
    classify: VecDeque<Request>,
    local: VecDeque<Request>,
    remote: VecDeque<Request>,
    active: HashMap<u64, Arc<AtomicBool>>,
    shutdown: bool,
}

impl SearchState {
    fn queue(&mut self, lane: Lane) -> &mut VecDeque<Request> {
        match lane {
            Lane::Listing => &mut self.listing,
            Lane::Classify => &mut self.classify,
            Lane::Local => &mut self.local,
            Lane::Remote => &mut self.remote,
        }
    }

    fn cancel(&mut self, view: u64) {
        if let Some(request) = self.active.remove(&view) {
            request.store(true, Ordering::Relaxed);
        }
        for lane in [Lane::Listing, Lane::Classify, Lane::Local, Lane::Remote] {
            self.queue(lane).retain(|request| request.key.view != view);
        }
    }
}

struct Shared {
    state: Mutex<SearchState>,
    available: Condvar,
}

pub struct Search {
    shared: Arc<Shared>,
    system_drive: Option<u8>,
}

pub fn start() -> (Search, flume::Receiver<Event>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(SearchState::default()),
        available: Condvar::new(),
    });
    let (send, receive) = flume::bounded(QUEUE_CAPACITY);
    catalogue::subscribe(send.clone());
    for lane in [Lane::Listing, Lane::Local, Lane::Remote] {
        let worker = shared.clone();
        let sender = send.clone();
        thread::spawn(move || work(&worker, &sender, lane));
    }
    let classifier = shared.clone();
    thread::spawn(move || classify(&classifier));
    let system_drive = std::env::var_os("SystemDrive")
        .as_deref()
        .and_then(|name| browser::drive_letter(Path::new(name)));
    (
        Search {
            shared,
            system_drive,
        },
        receive,
    )
}

impl Search {
    #[cfg(test)]
    pub fn request(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        options: Options,
        entries: Arc<[Entry]>,
    ) {
        self.enqueue(
            Request {
                key,
                query_generation,
                query,
                options,
                spec: Spec::default(),
                listing_root: None,
                source: Source::Listing(entries),
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            Lane::Listing,
        );
    }

    #[cfg(test)]
    pub fn request_recursive(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        root: PathBuf,
    ) {
        self.request_with_spec(
            key,
            query_generation,
            query,
            Options::default(),
            Spec::default(),
            root,
            true,
            Arc::from([]),
            ListingOptions::default(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request_with_spec(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        options: Options,
        mut spec: Spec,
        root: PathBuf,
        recursive: bool,
        entries: Arc<[Entry]>,
        listing_options: ListingOptions,
    ) {
        let lane = if recursive || spec.target == Target::Content {
            browser::route(&root, self.system_drive).into()
        } else {
            Lane::Listing
        };
        let (source, listing_root) = if recursive {
            (
                Source::Tree {
                    root,
                    options: listing_options,
                },
                None,
            )
        } else {
            (Source::Listing(entries), Some(root))
        };
        spec.filter.normalize();
        self.enqueue(
            Request {
                key,
                query_generation,
                query,
                options,
                spec,
                listing_root,
                source,
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            lane,
        );
    }

    fn enqueue(&self, request: Request, lane: Lane) {
        let mut state = self.shared.state.lock().unwrap();
        state.cancel(request.key.view);
        state
            .active
            .insert(request.key.view, request.cancelled.clone());
        state.queue(lane).push_back(request);
        self.shared.available.notify_all();
    }

    pub fn cancel(&self, view: u64) {
        self.shared.state.lock().unwrap().cancel(view);
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        state.shutdown = true;
        for cancelled in state.active.values() {
            cancelled.store(true, Ordering::Relaxed);
        }
        self.shared.available.notify_all();
    }
}

fn next(shared: &Shared, lane: Lane) -> Option<Request> {
    let mut state = shared.state.lock().unwrap();
    while !state.shutdown {
        if let Some(request) = state.queue(lane).pop_front() {
            return Some(request);
        }
        state = shared.available.wait(state).unwrap();
    }
    None
}

fn classify(shared: &Shared) {
    while let Some(request) = next(shared, Lane::Classify) {
        let Some(root) = request.root() else {
            continue;
        };
        if request.cancelled.load(Ordering::Relaxed) {
            continue;
        }
        let lane = browser::classify_path(root).into();
        let mut state = shared.state.lock().unwrap();
        if !state.shutdown && !request.cancelled.load(Ordering::Relaxed) {
            state.queue(lane).push_back(request);
            shared.available.notify_all();
        }
    }
}

fn work(shared: &Shared, sender: &flume::Sender<Event>, lane: Lane) {
    while let Some(request) = next(shared, lane) {
        #[cfg(all(windows, feature = "search-perf"))]
        let suppress_mft_preview = matches!(lane, Lane::Local)
            && (mft_final_requested(&request)
                || mft_experiment_mode() == Some(MftExperiment::Prepared));
        #[cfg(not(all(windows, feature = "search-perf")))]
        let suppress_mft_preview = false;
        let (candidate_preview, allow_live_preview) = match &request.source {
            Source::Tree { root, options }
                if matches!(lane, Lane::Local)
                    && request.spec.target != Target::Content
                    && catalogue::ready_entries(root, *options).is_none() =>
            {
                let saved = disk_index::preview_available(root, *options);
                let mft = request.spec.target == Target::Name
                    && mft_preview_enabled()
                    && mft_access_available();
                let preview = (saved != disk_index::SavedPreview::None
                    || (mft && !suppress_mft_preview))
                    .then(|| {
                        preview_index::schedule(
                            &request,
                            sender,
                            saved != disk_index::SavedPreview::None,
                            mft && !suppress_mft_preview,
                        )
                    })
                    .flatten();
                (preview, saved != disk_index::SavedPreview::Index || mft)
            }
            _ => (None, false),
        };
        let mut last_progress = Instant::now();
        #[cfg(feature = "ui-test-visuals")]
        let mut pause_after = match &request.source {
            Source::Listing(entries) if crate::loading_test::pause_search(&request.query) => {
                Some((entries.len() / 2).max(1))
            }
            _ => None,
        };
        let mut progress = |processed| {
            let now = Instant::now();
            let report = now.duration_since(last_progress) >= PROGRESS_INTERVAL;
            #[cfg(feature = "ui-test-visuals")]
            let pause = pause_after == Some(processed);
            #[cfg(feature = "ui-test-visuals")]
            let report = report || pause;
            if report {
                let _ = sender.try_send(Event::Progress {
                    key: request.key,
                    query_generation: request.query_generation,
                    processed,
                });
                last_progress = now;
            }
            #[cfg(feature = "ui-test-visuals")]
            if pause {
                pause_after = None;
                thread::sleep(crate::loading_test::DELAY);
            }
        };
        let mut batch = |outcome| {
            if let Some(preview) = &candidate_preview {
                preview.stop();
            }
            if !request.cancelled.load(Ordering::Relaxed) {
                let _ = sender.try_send(Event::Batch(completion(&request, outcome)));
            }
        };
        let mut report = Reporter {
            progress: &mut progress,
            batch: &mut batch,
            last_batch: None,
        };
        let outcome = execute(
            &request,
            matches!(lane, Lane::Remote),
            allow_live_preview,
            &mut report,
        );
        drop(candidate_preview);
        let Some(outcome) = outcome else {
            continue;
        };
        let mut event = Event::Finished(completion(&request, outcome));
        while !request.cancelled.load(Ordering::Relaxed) {
            match sender.send_timeout(event, DELIVERY_INTERVAL) {
                Ok(()) => break,
                Err(flume::SendTimeoutError::Timeout(pending)) => event = pending,
                Err(flume::SendTimeoutError::Disconnected(_)) => return,
            }
        }
    }
}

#[derive(Default)]
struct Outcome {
    entries: Vec<Entry>,
    coverage: Coverage,
    invalid_pattern: Option<String>,
    previews: HashMap<PathBuf, Preview>,
    skipped: usize,
}

fn completion(request: &Request, outcome: Outcome) -> Finished {
    Finished {
        key: request.key,
        query_generation: request.query_generation,
        entries: outcome.entries.into(),
        coverage: outcome.coverage,
        invalid_pattern: outcome.invalid_pattern,
        previews: outcome.previews,
        skipped: outcome.skipped,
    }
}

struct Reporter<'a> {
    progress: &'a mut dyn FnMut(usize),
    batch: &'a mut dyn FnMut(Outcome),
    last_batch: Option<Instant>,
}

impl Reporter<'_> {
    fn batch(&mut self, make_outcome: impl FnOnce() -> Outcome) {
        let now = Instant::now();
        if self
            .last_batch
            .is_none_or(|last| now - last >= PROGRESS_INTERVAL)
        {
            (self.batch)(make_outcome());
            self.last_batch = Some(now);
        }
    }
}

fn execute(
    request: &Request,
    remote: bool,
    allow_live_preview: bool,
    report: &mut Reporter<'_>,
) -> Option<Outcome> {
    if request.cancelled.load(Ordering::Relaxed) {
        return None;
    }
    #[cfg(all(windows, feature = "search-perf"))]
    if mft_experiment_mode().is_some_and(MftExperiment::is_probe)
        && !perf_requested_query(&request.query)
    {
        return Some(Outcome::default());
    }
    let query = request.normalized_query();
    if query.is_empty()
        && (request.spec.target == Target::Content || request.spec.filter.is_empty())
    {
        return Some(Outcome::default());
    }

    // Validate the pattern before reading directory or file data.
    let prepared = if request.spec.target == Target::Content {
        content::Query::new(
            &query,
            request.options,
            request.spec.cp932,
            request.spec.cache_content && !remote,
        )
        .map(Box::new)
        .map(Prepared::Content)
    } else {
        MatchPlan::new(&query, request.options)
            .map(Prepared::Name)
            .map_err(|err| err.to_string())
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(details) => {
            return Some(Outcome {
                invalid_pattern: Some(
                    details
                        .lines()
                        .last()
                        .unwrap_or(&details)
                        .trim_start_matches("error: ")
                        .to_owned(),
                ),
                ..Outcome::default()
            });
        }
    };
    #[cfg(all(windows, feature = "search-perf"))]
    if !remote
        && checkpoint_projection_enabled()
        && perf_requested_query(&request.query)
        && request.spec.target == Target::Name
        && request.spec.filter.is_empty()
        && let Source::Tree { root, options } = &request.source
        && let Prepared::Name(plan @ MatchPlan::Terms { terms, .. }) = &prepared
        && terms.len() == 1
    {
        let started = Instant::now();
        if let Some(outcome) =
            catalogue::project_saved_names(root, *options, plan, &request.cancelled)
        {
            if search_performance_trace() {
                let elapsed = started.elapsed().as_secs_f64() * 1_000.0;
                let rows = outcome.entries.len();
                eprintln!("altove_perf search_checkpoint_projected {elapsed:.3} {rows}");
                eprintln!("altove_perf search_pipeline {elapsed:.3} 0.000 0.000 0.000 {rows}");
            }
            return Some(outcome);
        }
    }
    #[cfg(all(windows, feature = "search-perf"))]
    let mut mft_head_start = None;
    #[cfg(all(windows, feature = "search-perf"))]
    if !remote
        && mft_final_requested(request)
        && let Some(mode) = mft_experiment_mode()
        && let (Source::Tree { root, options }, Prepared::Name(plan)) = (&request.source, &prepared)
    {
        let proof = || experimental_mft_outcome(request, &query, &prepared, mode);
        let outcome = if matches!(mode, MftExperiment::Live | MftExperiment::OverlapProbe) {
            let head_start = MftCatalogueHeadStart {
                stop: Arc::new(AtomicBool::new(false)),
                preview: allow_live_preview
                    .then(|| Arc::new(LiveSearchPreview::new(request, root, plan.clone()))),
            };
            let outcome = head_start.during_proof(request, root, *options, proof);
            mft_head_start = Some(head_start);
            outcome
        } else {
            proof()
        };
        if outcome.is_some() {
            return outcome;
        }
    }
    if request.cancelled.load(Ordering::Relaxed) {
        return None;
    }
    if !remote
        && request.options.regex
        && request.spec.target == Target::Path
        && matches!(request.source, Source::Tree { .. })
        && let Prepared::Name(plan) = &prepared
        && let Some(path) = path_query::AnchoredPath::parse(&query, !request.options.match_case)
    {
        let result = rank_tree(request, plan, Some(&path), false, report)?;
        return (!request.cancelled.load(Ordering::Relaxed)).then_some(result);
    }
    #[cfg(feature = "search-perf")]
    let mut phase = search_performance_trace().then(Instant::now);
    let input = match &request.source {
        Source::Listing(entries) => Some(CachedRows {
            entries: Rows::Listing(entries.clone()),
            coverage: Coverage::default(),
            metadata: None,
            delta: None,
            restored: false,
        }),
        Source::Tree { root, options } if !remote => {
            #[cfg(all(windows, feature = "search-perf"))]
            let started_preview = mft_head_start
                .as_ref()
                .and_then(|head| head.preview.clone());
            #[cfg(not(all(windows, feature = "search-perf")))]
            let started_preview: Option<Arc<LiveSearchPreview>> = None;
            let preview = started_preview.or_else(|| match &prepared {
                Prepared::Name(plan @ MatchPlan::Terms { .. }) if allow_live_preview => Some(
                    Arc::new(LiveSearchPreview::new(request, root, plan.clone())),
                ),
                _ => None,
            });
            let mut emit_preview = || {
                if let Some(entry) = preview.as_ref().and_then(|preview| preview.take()) {
                    report.batch(|| Outcome {
                        entries: vec![entry],
                        ..Outcome::default()
                    });
                }
            };
            emit_preview();
            let read = catalogue::read(
                root,
                *options,
                &request.cancelled,
                preview.as_ref(),
                &mut |_| emit_preview(),
            )?;
            match read {
                catalogue::Read::Ready(entries, coverage, metadata, delta, restored)
                    if !restored || matches!(&prepared, Prepared::Name(_)) =>
                {
                    Some(CachedRows {
                        entries: Rows::Tree(entries),
                        coverage,
                        metadata: (!metadata.is_empty()).then_some(metadata),
                        delta: (!delta.added.is_empty() || !delta.removed.is_empty())
                            .then_some(delta),
                        restored,
                    })
                }
                _ => None,
            }
        }
        Source::Tree { .. } => None,
    };
    #[cfg(feature = "search-perf")]
    let catalogue_ms = perf_lap(&mut phase);
    let restored = input.as_ref().is_some_and(|cached| cached.restored);
    let mut result = match (prepared, input) {
        (prepared, Some(cached)) => {
            search_cached(request, prepared, &query, cached, remote, report)?
        }
        (Prepared::Name(plan), None) => rank_tree(request, &plan, None, !remote, report)?,
        (Prepared::Content(query), None) => {
            let mut search = ContentSearch::new(request, *query, remote);
            search.tree(report)?
        }
    };
    #[cfg(feature = "search-perf")]
    let ranking_ms = perf_lap(&mut phase);
    #[cfg(feature = "search-perf")]
    let mut verification_ms = 0.0;
    #[cfg(feature = "search-perf")]
    let mut fallback_ms = 0.0;
    if restored && let Source::Tree { root, options } = &request.source {
        let stop = || request.cancelled.load(Ordering::Relaxed);
        let verified = result.entries.iter_mut().all(|entry| {
            let Some(current) = entry
                .path
                .strip_prefix(root)
                .ok()
                .and_then(|path| preview_index::verify(root, path, *options, &stop))
            else {
                return false;
            };
            if entry.path != current.path
                || entry.kind != current.kind
                || entry.metadata.attributes != current.metadata.attributes
            {
                return false;
            }
            *entry = current;
            true
        });
        #[cfg(feature = "search-perf")]
        {
            verification_ms = perf_lap(&mut phase);
        }
        if !verified {
            catalogue::invalidate(root);
            let plan = MatchPlan::new(&query, request.options).ok()?;
            result = rank_tree(request, &plan, None, true, report)?;
            #[cfg(feature = "search-perf")]
            {
                fallback_ms = perf_lap(&mut phase);
            }
        }
    }
    #[cfg(feature = "search-perf")]
    if phase.is_some()
        && perf_requested_query(&request.query)
        && !request.cancelled.load(Ordering::Relaxed)
    {
        eprintln!(
            "altove_perf search_pipeline {catalogue_ms:.3} {ranking_ms:.3} {verification_ms:.3} {fallback_ms:.3} {}",
            result.entries.len()
        );
    }
    (!request.cancelled.load(Ordering::Relaxed)).then_some(result)
}

#[cfg(all(windows, feature = "search-perf"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum MftExperiment {
    Live,
    Prepared,
    SerialProbe,
    OverlapProbe,
}

#[cfg(all(windows, feature = "search-perf"))]
impl MftExperiment {
    fn is_probe(self) -> bool {
        matches!(self, Self::SerialProbe | Self::OverlapProbe)
    }
}

#[cfg(all(windows, feature = "search-perf"))]
fn mft_experiment_mode() -> Option<MftExperiment> {
    static MODE: LazyLock<Option<MftExperiment>> =
        LazyLock::new(|| match std::env::var("ALTOVE_TEST_MFT_FINAL").as_deref() {
            Ok("1") => Some(MftExperiment::Live),
            Ok("prepared") => Some(MftExperiment::Prepared),
            Ok("probe-serial") => Some(MftExperiment::SerialProbe),
            Ok("probe-overlap") => Some(MftExperiment::OverlapProbe),
            _ => None,
        });
    *MODE
}

#[cfg(all(windows, feature = "search-perf"))]
fn mft_final_requested(request: &Request) -> bool {
    mft_experiment_mode()
        .is_some_and(|mode| mode.is_probe() || (mft_preview_enabled() && mft_access_available()))
        && request.spec.target == Target::Name
        && request.spec.filter.is_empty()
        && !request.options.regex
        && !request.options.whole_word
        && perf_requested_query(&request.query)
        && request.query.split_whitespace().count() == 1
        && matches!(&request.source, Source::Tree { root, options } if catalogue::ready_entries(root, *options).is_none())
}

#[cfg(all(windows, feature = "search-perf"))]
struct MftCatalogueHeadStart {
    stop: Arc<AtomicBool>,
    preview: Option<Arc<LiveSearchPreview>>,
}

#[cfg(all(windows, feature = "search-perf"))]
impl MftCatalogueHeadStart {
    fn during_proof(
        &self,
        request: &Request,
        root: &Path,
        options: ListingOptions,
        proof: impl FnOnce() -> Option<Outcome>,
    ) -> Option<Outcome> {
        thread::scope(|scope| {
            let (finished, pending) = flume::bounded::<()>(0);
            let _ = thread::Builder::new()
                .name("altove-mft-fallback".into())
                .spawn_scoped(scope, move || {
                    if pending.recv_timeout(Duration::from_millis(150))
                        == Err(flume::RecvTimeoutError::Timeout)
                        && !request.cancelled.load(Ordering::Relaxed)
                        && !self.stop.load(Ordering::Acquire)
                    {
                        catalogue::prewarm_fallback(
                            root.to_path_buf(),
                            options,
                            Arc::clone(&request.cancelled),
                            Arc::clone(&self.stop),
                            self.preview.clone(),
                        );
                        eprintln!("altove_perf search_mft_fallback_prewarm");
                    }
                });
            let result = proof();
            if result.is_some() {
                self.stop.store(true, Ordering::Release);
            }
            drop(finished);
            result
        })
    }
}

#[cfg(all(windows, feature = "search-perf"))]
impl Drop for MftCatalogueHeadStart {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[cfg(all(windows, feature = "search-perf"))]
fn experimental_mft_outcome(
    request: &Request,
    term: &str,
    prepared: &Prepared,
    mode: MftExperiment,
) -> Option<Outcome> {
    let (Source::Tree { root, options }, Prepared::Name(plan @ MatchPlan::Terms { .. })) =
        (&request.source, prepared)
    else {
        return None;
    };
    let started = Instant::now();
    if mode.is_probe() {
        let decline_at = started + Duration::from_millis(825);
        while let Some(remaining) = decline_at.checked_duration_since(Instant::now()) {
            if request.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            thread::sleep(remaining.min(DELIVERY_INTERVAL));
        }
        eprintln!("altove_perf search_mft_final fallback probe_delay");
        return None;
    }
    let deadline = started + Duration::from_millis(900);
    let stop = || request.cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline;
    let candidates = mft::experimental_exact(
        root,
        *options,
        term,
        !request.options.match_case,
        mode == MftExperiment::Prepared,
        deadline,
        &stop,
    );
    let Some(entries) = candidates.filter(|_| !stop()) else {
        if !request.cancelled.load(Ordering::Relaxed) {
            eprintln!("altove_perf search_mft_final fallback proof_unavailable");
        }
        return None;
    };
    let mut matcher = plan.matcher();
    if entries.iter().enumerate().any(|(index, entry)| {
        matcher
            .rank_in_order(RowOrder::base(index), &entry.name.to_string_lossy())
            .is_none()
    }) {
        eprintln!("altove_perf search_mft_final fallback candidate_changed");
        return None;
    }
    if stop() {
        return None;
    }
    let count = entries.len();
    let elapsed = started.elapsed().as_secs_f64() * 1_000.0;
    let signal = if mode == MftExperiment::Prepared {
        "prepared"
    } else {
        "complete"
    };
    eprintln!("altove_perf search_mft_final {signal} {count}");
    eprintln!("altove_perf search_pipeline {elapsed:.3} 0.000 0.000 0.000 {count}");
    Some(Outcome {
        entries,
        coverage: Coverage {
            denied: 0,
            warning: Some("MFT の計測結果 · アクセス権で除外したフォルダー総数は未計測".into()),
        },
        ..Outcome::default()
    })
}

struct LiveSearchPreview {
    plan: MatchPlan,
    root: PathBuf,
    target: Target,
    filter: Filter,
    cancelled: Arc<AtomicBool>,
    found: AtomicBool,
    first: Mutex<Option<Entry>>,
}

impl LiveSearchPreview {
    fn new(request: &Request, root: &Path, plan: MatchPlan) -> Self {
        Self {
            plan,
            root: root.to_owned(),
            target: request.spec.target,
            filter: request.spec.filter.clone(),
            cancelled: request.cancelled.clone(),
            found: AtomicBool::new(false),
            first: Mutex::default(),
        }
    }

    fn observe<'a>(&self, entries: impl Iterator<Item = RowRef<'a>>) -> bool {
        if self.found.load(Ordering::Relaxed) || self.cancelled.load(Ordering::Relaxed) {
            return true;
        }
        let mut matcher = self.plan.matcher();
        let mut path_buffer = String::new();
        for entry in entries {
            if self.found.load(Ordering::Relaxed) || self.cancelled.load(Ordering::Relaxed) {
                return true;
            }
            if self.filter.matches(entry)
                && matcher
                    .score(&row_text(
                        entry,
                        self.target,
                        Some(&self.root),
                        &mut path_buffer,
                    ))
                    .is_some()
            {
                if !self.found.swap(true, Ordering::AcqRel) {
                    *self.first.lock().unwrap() = Some(entry.to_entry());
                }
                return true;
            }
        }
        false
    }

    fn take(&self) -> Option<Entry> {
        if self.found.load(Ordering::Relaxed) && !self.cancelled.load(Ordering::Relaxed) {
            return self.first.lock().unwrap().take();
        }
        None
    }
}

struct CachedRows {
    entries: Rows,
    coverage: Coverage,
    metadata: Option<Arc<HashMap<PathBuf, EntryMetadata>>>,
    delta: Option<Arc<catalogue::RowDelta>>,
    restored: bool,
}

fn search_cached(
    request: &Request,
    prepared: Prepared,
    query: &str,
    cached: CachedRows,
    remote: bool,
    report: &mut Reporter<'_>,
) -> Option<Outcome> {
    let metadata = cached.metadata.as_deref();
    let refresh = |outcome: &mut Outcome| {
        if let Some(metadata) = metadata {
            for entry in &mut outcome.entries {
                if let Some(current) = metadata.get(&entry.path) {
                    entry.metadata.clone_from(current);
                }
            }
        }
    };
    let batch = &mut *report.batch;
    let mut distribute = |mut outcome| {
        if !cached.restored {
            refresh(&mut outcome);
            batch(outcome);
        }
    };
    let mut report = Reporter {
        progress: report.progress,
        batch: &mut distribute,
        last_batch: report.last_batch,
    };
    let mut outcome = match prepared {
        Prepared::Name(plan) => rank_names(
            request,
            &plan,
            query,
            &cached.entries,
            cached.delta.as_deref(),
            &mut report,
        )?,
        Prepared::Content(query) => {
            let mut search = ContentSearch::new(request, *query, remote);
            match (&cached.entries, cached.delta.as_deref()) {
                (Rows::Listing(entries), None) => search.list(entries, &mut report)?,
                (rows, None) => search.list_rows(rows.iter(), &mut report)?,
                (rows, Some(delta)) => {
                    search.list_rows(merged_rows::merged_rows(rows.iter(), delta), &mut report)?;
                }
            }
            search.outcome()
        }
    };
    refresh(&mut outcome);
    outcome.coverage = cached.coverage;
    Some(outcome)
}

enum Prepared {
    Name(MatchPlan),
    Content(Box<content::Query>),
}

fn entry_text<'a>(entry: &'a Entry, target: Target, root: Option<&Path>) -> Cow<'a, str> {
    if target == Target::Path {
        return path_text(&entry.path, root);
    }
    entry.name.to_string_lossy()
}

fn path_text<'a>(path: &'a Path, root: Option<&Path>) -> Cow<'a, str> {
    let path = root
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path)
        .to_string_lossy();
    if cfg!(windows) && path.contains('/') {
        Cow::Owned(path.replace('/', "\\"))
    } else {
        path
    }
}

fn row_text<'a>(
    entry: RowRef<'a>,
    target: Target,
    root: Option<&Path>,
    buffer: &'a mut String,
) -> Cow<'a, str> {
    if target != Target::Path {
        return entry.name().to_string_lossy();
    }
    if let Some(parent) = entry.compact_parent().filter(|parent| parent.is_absolute())
        && let Some(relative) = root.map_or(Some(parent), |root| parent.strip_prefix(root).ok())
    {
        if relative.as_os_str().is_empty() {
            return entry.name().to_string_lossy();
        }
        let parent = relative.to_string_lossy();
        buffer.clear();
        if cfg!(windows) && parent.contains('/') {
            let mut components = parent.split('/');
            buffer.push_str(components.next().unwrap_or_default());
            for component in components {
                buffer.push('\\');
                buffer.push_str(component);
            }
        } else {
            buffer.push_str(&parent);
        }
        if !buffer.ends_with(std::path::MAIN_SEPARATOR) {
            buffer.push(std::path::MAIN_SEPARATOR);
        }
        buffer.push_str(&entry.name().to_string_lossy());
        return Cow::Borrowed(buffer);
    }
    match entry.path() {
        Cow::Borrowed(path) => path_text(path, root),
        Cow::Owned(path) => Cow::Owned(path_text(&path, root).into_owned()),
    }
}

fn scan_tree(
    root: &Path,
    options: ListingOptions,
    cancelled: &AtomicBool,
    visit: impl FnMut(usize, Entry),
) -> Option<Coverage> {
    walk_tree(root, options, cancelled, None, visit)
}

fn walk_tree(
    root: &Path,
    options: ListingOptions,
    cancelled: &AtomicBool,
    path: Option<&path_query::AnchoredPath>,
    mut visit: impl FnMut(usize, Entry),
) -> Option<Coverage> {
    let first = match open_tree_directory(root) {
        Ok(directory) => directory,
        Err(error) => return Some(Coverage::unavailable(root, &error)),
    };
    let mut directories = vec![first];
    let mut order = 0;
    let mut issues = TreeReadIssues::default();

    // Keep only ancestor iterators, so a wide tree does not queue every directory path.
    while let Some(index) = directories.len().checked_sub(1) {
        let directory = &mut directories[index];
        let depth = index + 1;
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let item = match directory.next() {
            Some(Ok(item)) => item,
            Some(Err(error)) => {
                if index == 0 {
                    issues.record_failure(&error);
                } else {
                    issues.record(&error);
                }
                directories.pop();
                continue;
            }
            None => {
                directories.pop();
                continue;
            }
        };
        if path.is_some_and(|path| !path.accepts(depth, &item.file_name())) {
            continue;
        }
        let entry = match Entry::from_dir_entry(&item) {
            Ok(entry) => entry,
            Err(error) => {
                issues.record(&error);
                continue;
            }
        };
        if !visible_tree_entry(&entry, options) {
            continue;
        }
        if path.is_none_or(|path| path.descend(depth)) && tree_folder(&entry) {
            match fs::read_dir(&entry.path) {
                Ok(directory) => directories.push(directory),
                Err(error) => issues.record(&error),
            }
        }
        if path.is_none_or(|path| path.visit(depth)) {
            visit(order, entry);
            order += 1;
        }
    }
    Some(issues.finish())
}

fn open_tree_directory(path: &Path) -> io::Result<fs::ReadDir> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    let is_reparse_point = metadata.file_attributes() & REPARSE_POINT != 0;
    #[cfg(not(windows))]
    let is_reparse_point = metadata.is_symlink();
    if is_reparse_point {
        return Err(io::Error::other("再解析ポイントは再帰検索の対象外です"));
    }
    fs::read_dir(path)
}

fn visible_tree_entry(entry: &Entry, options: ListingOptions) -> bool {
    options.is_visible(entry)
        && !(entry.kind == EntryKind::Directory && catalogue::is_cache_path(&entry.path))
}

fn tree_folder(entry: &Entry) -> bool {
    entry.kind == EntryKind::Directory && !entry.metadata.is_reparse_point()
}

const LOCAL_DIRECTORY_PAGE: usize = 128;

struct LocalDirectory {
    stream: Option<local_directory::LocalDirectory>,
    entries: VecDeque<io::Result<Entry>>,
    scheduled: bool,
}

impl LocalDirectory {
    fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            stream: Some(local_directory::read(path)?),
            entries: VecDeque::new(),
            scheduled: false,
        })
    }

    fn fill(&mut self, options: ListingOptions, cancelled: &AtomicBool, count: usize) {
        self.scheduled = false;
        for _ in 0..count {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            match self.stream.as_mut().and_then(Iterator::next) {
                Some(Ok(entry)) if visible_tree_entry(&entry, options) => {
                    self.entries.push_back(Ok(entry));
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    self.entries.push_back(Err(error));
                    self.stream = None;
                    break;
                }
                None => {
                    self.stream = None;
                    break;
                }
            }
        }
    }
}

fn walk_local_tree(
    root: &Path,
    options: ListingOptions,
    cancelled: &AtomicBool,
    pool: &rayon::ThreadPool,
    mut visit: impl FnMut(usize, Entry),
) -> Option<Coverage> {
    let first = match LocalDirectory::open(root) {
        Ok(directory) => directory,
        Err(error) => return Some(Coverage::unavailable(root, &error)),
    };
    let slots = pool.current_num_threads().saturating_mul(2);
    let mut stack = vec![first];
    let mut prefetched = HashMap::new();
    let mut order = 0;
    let mut issues = TreeReadIssues::default();

    while !stack.is_empty() {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        // Each live page owns at most LOCAL_DIRECTORY_PAGE entries. Keep the
        // combined read-ahead bounded even if the tree has many nested branches.
        let last = stack.last().unwrap();
        let empty = last.entries.is_empty();
        let available = if empty || !last.scheduled {
            let buffered = stack
                .iter()
                .filter(|folder| !folder.entries.is_empty())
                .count();
            slots.saturating_sub(prefetched.len() + buffered + usize::from(empty))
        } else {
            0
        };
        let folder = stack.last_mut().unwrap();
        if folder.entries.is_empty() {
            if folder.stream.is_none() {
                stack.pop();
                continue;
            }
            let count = if available == 0 {
                1
            } else {
                LOCAL_DIRECTORY_PAGE
            };
            folder.fill(options, cancelled, count);
            if folder.entries.is_empty() {
                continue;
            }
        }
        if !folder.scheduled {
            // The current page takes a slot. Keep later sibling pages bounded
            // while the coordinator visits children in filesystem order.
            let count = available.min(pool.current_num_threads());
            let paths: Vec<_> = folder
                .entries
                .iter()
                .filter_map(|entry| entry.as_ref().ok())
                .filter(|entry| tree_folder(entry) && !prefetched.contains_key(&entry.path))
                .map(|entry| entry.path.clone())
                .take(count)
                .collect();
            if paths.len() >= 2 {
                let pages: Vec<_> = pool.install(|| {
                    paths
                        .into_par_iter()
                        .map(|path| {
                            let page = LocalDirectory::open(&path).map(|mut directory| {
                                directory.fill(options, cancelled, LOCAL_DIRECTORY_PAGE);
                                directory
                            });
                            (path, page)
                        })
                        .collect()
                });
                prefetched.extend(pages);
            }
            folder.scheduled = true;
        }
        let result = folder.entries.pop_front().unwrap();
        if folder.entries.is_empty() {
            folder.entries = VecDeque::new();
        }
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                if stack.len() == 1 {
                    issues.record_failure(&error);
                } else {
                    issues.record(&error);
                }
                continue;
            }
        };
        if tree_folder(&entry) {
            let child = prefetched
                .remove(&entry.path)
                .unwrap_or_else(|| LocalDirectory::open(&entry.path));
            match child {
                Ok(directory) => stack.push(directory),
                Err(error) => issues.record(&error),
            }
        }
        visit(order, entry);
        order += 1;
    }
    Some(issues.finish())
}

#[derive(Default)]
struct TreeReadIssues {
    denied: usize,
    failures: usize,
    first_failure: Option<String>,
}

impl TreeReadIssues {
    fn record(&mut self, error: &io::Error) {
        if error.kind() == io::ErrorKind::PermissionDenied {
            self.denied += 1;
        } else {
            self.record_failure(error);
        }
    }

    fn record_failure(&mut self, error: &io::Error) {
        self.failures += 1;
        self.first_failure
            .get_or_insert_with(|| read_error_label(error));
    }

    fn finish(self) -> Coverage {
        Coverage {
            denied: self.denied,
            warning: self
                .first_failure
                .map(|error| format!("{} 件の範囲を読み取れませんでした · {error}", self.failures)),
        }
    }
}

fn read_error_label(error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::PermissionDenied {
        "アクセス権がありません".into()
    } else {
        error.to_string()
    }
}

fn rank_tree(
    request: &Request,
    plan: &MatchPlan,
    path: Option<&path_query::AnchoredPath>,
    local: bool,
    report: &mut Reporter<'_>,
) -> Option<Outcome> {
    let Source::Tree { root, options } = &request.source else {
        return None;
    };
    let mut wave = Vec::new();
    let mut start = 0;
    let mut wave_size = RANK_CHUNK;
    let mut top = Top::new();
    let flush = |wave: &[Entry], start, top: &mut Top<Entry>| {
        let work = NameSearch {
            request,
            plan,
            entries: RowView::Listing(wave),
            delta: None,
            pool: search_pool(wave.len()),
        };
        let mut local = Top::new();
        work.pass(0..wave.len(), &mut local, None)?;
        for Reverse(found) in local.best {
            let rank = Rank {
                index: Reverse(RowOrder::base(start + found.value)),
                ..found.rank
            };
            top.insert(rank, wave[found.value].clone());
        }
        Some(())
    };
    let local_scope = local && path.is_none() && catalogue::fixed_drive(root);
    let local_pool = local_scope.then(catalogue::directory_pool).flatten();
    let mut disk = local_scope
        .then(|| catalogue::DiskStream::start(root, *options))
        .flatten();
    let rank_wave = local_pool
        .and_then(|_| search_pool(PARALLEL_THRESHOLD))
        .map_or(PARALLEL_THRESHOLD, |pool| {
            pool.current_num_threads()
                .saturating_mul(RANK_CHUNK)
                .max(PARALLEL_THRESHOLD)
        });
    let visit = |index, entry| {
        if let Some(stream) = disk.as_mut()
            && !stream.record(&entry)
        {
            disk = None;
        }
        if wave.is_empty() {
            start = index;
        }
        wave.push(entry);
        if wave.len() == wave_size {
            let _ = flush(&wave, start, &mut top);
            wave.clear();
            wave_size = rank_wave;
            if !top.is_empty() {
                report.batch(|| Outcome {
                    entries: top.ordered().into_iter().cloned().collect(),
                    ..Outcome::default()
                });
            }
        }
        (report.progress)(index + 1);
    };
    let coverage = if let Some(pool) = local_pool {
        walk_local_tree(root, *options, &request.cancelled, pool, visit)
    } else {
        walk_tree(root, *options, &request.cancelled, path, visit)
    }?;
    if !wave.is_empty() {
        flush(&wave, start, &mut top)?;
    }
    if !request.cancelled.load(Ordering::Relaxed)
        && let Some(disk) = disk
    {
        disk.finish(coverage.is_partial());
    }
    Some(Outcome {
        entries: top.finish().collect(),
        coverage,
        ..Outcome::default()
    })
}

struct NameSearch<'a> {
    request: &'a Request,
    plan: &'a MatchPlan,
    entries: RowView<'a>,
    delta: Option<&'a catalogue::RowDelta>,
    pool: Option<&'a rayon::ThreadPool>,
}

impl NameSearch<'_> {
    fn outcome(&self, top: &Top<usize>) -> Outcome {
        Outcome {
            entries: top
                .ordered()
                .into_iter()
                .map(|&index| self.entry(index).to_entry())
                .collect(),
            ..Outcome::default()
        }
    }

    fn entry(&self, index: usize) -> RowRef<'_> {
        if let Some(entry) = self.entries.get(index) {
            entry
        } else {
            RowRef::from(
                &self.delta.expect("added row requires a delta").added[index - self.entries.len()]
                    .entry,
            )
        }
    }

    fn finish(&self, mut top: Top<usize>) -> Option<Outcome> {
        if let Some(delta) = self.delta {
            let mut mode = self.plan.matcher();
            let mut path_buffer = String::new();
            for (offset, added) in delta.added.iter().enumerate() {
                if self.request.cancelled.load(Ordering::Relaxed) {
                    return None;
                }
                if let Some(rank) = self.rank_entry(
                    &mut mode,
                    &mut path_buffer,
                    RowRef::from(&added.entry),
                    RowOrder {
                        anchor: added.anchor,
                        depth: Reverse(added.depth),
                        order: added.order,
                    },
                ) {
                    top.insert(rank, self.entries.len() + offset);
                }
            }
        }
        Some(self.outcome(&top))
    }

    fn pass(
        &self,
        mut rows: impl Iterator<Item = usize>,
        top: &mut Top<usize>,
        mut report: Option<&mut Reporter<'_>>,
    ) -> Option<()> {
        let pool = self.pool.filter(|_| {
            rows.size_hint()
                .1
                .is_none_or(|count| count >= PARALLEL_THRESHOLD)
        });
        let Some(pool) = pool else {
            let mut mode = self.plan.matcher();
            let mut path_buffer = String::new();
            for row in rows {
                if self.request.cancelled.load(Ordering::Relaxed) {
                    return None;
                }
                self.score(&mut mode, &mut path_buffer, top, row);
                if let Some(report) = report.as_deref_mut() {
                    (report.progress)(row + 1);
                    if (row + 1).is_multiple_of(RANK_CHUNK) && !top.is_empty() {
                        report.batch(|| self.outcome(top));
                    }
                }
            }
            return Some(());
        };
        let wave_size = pool.current_num_threads().saturating_mul(RANK_CHUNK);
        let mut wave = Vec::with_capacity(wave_size);
        loop {
            if self.request.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            wave.clear();
            wave.extend(rows.by_ref().take(wave_size));
            let Some(&last) = wave.last() else {
                return Some(());
            };
            let chunks: Vec<_> = pool.install(|| {
                wave.par_chunks(RANK_CHUNK)
                    .map(|chunk| {
                        let mut local = Top::new();
                        let mut mode = self.plan.matcher();
                        let mut path_buffer = String::new();
                        for &row in chunk {
                            if self.request.cancelled.load(Ordering::Relaxed) {
                                break;
                            }
                            self.score(&mut mode, &mut path_buffer, &mut local, row);
                        }
                        local
                    })
                    .collect()
            });
            for chunk in chunks {
                for Reverse(found) in chunk.best {
                    top.insert(found.rank, found.value);
                }
            }
            if let Some(report) = report.as_deref_mut() {
                (report.progress)(last + 1);
                if !top.is_empty() {
                    report.batch(|| self.outcome(top));
                }
            }
        }
    }

    fn exact_rows(&self, rows: impl Iterator<Item = u32>, top: &mut Top<usize>) -> Option<()> {
        let mut mode = self.plan.matcher();
        let mut path_buffer = String::new();
        for row in rows {
            if self.request.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(rank) = self.rank_base_row(&mut mode, &mut path_buffer, row as usize)
                && rank.tier == 3
            {
                top.insert(rank, row as usize);
            }
            if top.len() == RESULT_LIMIT {
                break;
            }
        }
        Some(())
    }

    fn score(
        &self,
        mode: &mut MatchMode<'_>,
        path_buffer: &mut String,
        top: &mut Top<usize>,
        row: usize,
    ) {
        if let Some(rank) = self.rank_base_row(mode, path_buffer, row) {
            top.insert(rank, row);
        }
    }

    fn rank_base_row(
        &self,
        mode: &mut MatchMode<'_>,
        path_buffer: &mut String,
        row: usize,
    ) -> Option<Rank> {
        if self
            .delta
            .is_some_and(|delta| u32::try_from(row).is_ok_and(|row| delta.removed.contains(row)))
        {
            return None;
        }
        self.rank_entry(
            mode,
            path_buffer,
            self.entries.get(row)?,
            RowOrder::base(row),
        )
    }

    fn rank_entry(
        &self,
        mode: &mut MatchMode<'_>,
        path_buffer: &mut String,
        entry: RowRef<'_>,
        order: RowOrder,
    ) -> Option<Rank> {
        if !self.request.spec.filter.matches(entry) {
            return None;
        }
        mode.rank_in_order(
            order,
            &row_text(
                entry,
                self.request.spec.target,
                self.request.root(),
                path_buffer,
            ),
        )
    }
}

fn rank_names(
    request: &Request,
    plan: &MatchPlan,
    query: &str,
    entries: &Rows,
    delta: Option<&catalogue::RowDelta>,
    report: &mut Reporter<'_>,
) -> Option<Outcome> {
    let parallel = entries.len() >= PARALLEL_THRESHOLD;
    let work = NameSearch {
        request,
        plan,
        entries: entries.view(),
        delta,
        pool: search_pool(entries.len()),
    };
    let path =
        (request.spec.target == Target::Path).then(|| request.root().unwrap_or(Path::new("")));
    if parallel
        && path.is_some()
        && request.options.regex
        && let Some(suffix) = path_query::end_of_name(query, !request.options.match_case)
        && let Some(index) = name_index::lookup(entries, None)
        && let Some(rows) = match suffix {
            path_query::NameSuffix::Exact(names) => Some(Cow::Owned(
                names
                    .iter()
                    .flat_map(|name| index.exact_candidates(name))
                    .collect(),
            )),
            path_query::NameSuffix::Regex(pattern) => {
                index.regex_candidates(&pattern, false, &request.cancelled)
            }
        }
        && rows.len() < PARALLEL_THRESHOLD as u64
    {
        let mut top = Top::new();
        work.pass(rows.iter().map(|row| row as usize), &mut top, Some(report))?;
        return work.finish(top);
    }
    let index = parallel
        .then(|| name_index::lookup(entries, path))
        .flatten();
    rank_indexed(&work, query, index.as_deref(), report)
}

fn rank_indexed(
    work: &NameSearch<'_>,
    query: &str,
    index: Option<&name_index::Index>,
    report: &mut Reporter<'_>,
) -> Option<Outcome> {
    let NameSearch {
        request, entries, ..
    } = *work;
    let mut eligible =
        index.and_then(|index| index.filter(&request.spec.filter, &request.cancelled));
    let mut top = Top::new();
    let mut already_matched = RoaringBitmap::new();
    if let Some(index) = index
        && (request.options.regex || request.options.whole_word)
        && !query.is_empty()
    {
        let pattern: Cow<'_, str> = if request.options.regex {
            Cow::Borrowed(query)
        } else {
            Cow::Owned(regex::escape(query))
        };
        if let Some(mut rows) =
            index.regex_candidates(&pattern, !request.options.match_case, &request.cancelled)
        {
            if let Some(eligible) = eligible.as_deref() {
                *rows.to_mut() &= eligible;
            }
            work.pass(rows.iter().map(|row| row as usize), &mut top, Some(report))?;
            return work.finish(top);
        }
    }
    if let Some(index) = index
        && let MatchPlan::Terms {
            query: comparable,
            terms,
            match_case,
            ..
        } = work.plan
    {
        let folded = if *match_case {
            Cow::Owned(name_index::folded(query))
        } else {
            Cow::Borrowed(comparable.as_str())
        };
        work.exact_rows(
            index
                .exact_candidates(&folded)
                .filter(|&row| eligible.as_ref().is_none_or(|rows| rows.contains(row))),
            &mut top,
        )?;
        if top.len() == RESULT_LIMIT {
            return work.finish(top);
        }
        already_matched.extend(top.best.iter().map(|Reverse(found)| found.value as u32));

        for term in terms {
            let folded_term = if *match_case {
                Cow::Owned(name_index::folded(term))
            } else {
                Cow::Borrowed(term.as_str())
            };
            if let Some(candidates) = index.contains(&folded_term, &request.cancelled) {
                if let Some(rows) = &mut eligible {
                    *rows.to_mut() &= candidates.as_ref();
                } else {
                    eligible = Some(candidates);
                }
                if eligible.as_ref().is_some_and(|rows| rows.is_empty()) {
                    break;
                }
            }
        }
    }
    if let Some(eligible) = eligible {
        work.pass(
            eligible
                .iter()
                .filter(|&row| !already_matched.contains(row))
                .map(|row| row as usize),
            &mut top,
            Some(report),
        )?;
    } else if already_matched.is_empty() {
        work.pass(0..entries.len(), &mut top, Some(report))?;
    } else {
        work.pass(
            (0..entries.len())
                .filter(|&row| !u32::try_from(row).is_ok_and(|row| already_matched.contains(row))),
            &mut top,
            Some(report),
        )?;
    }
    work.finish(top)
}

struct ContentSearch<'a> {
    request: &'a Request,
    query: content::Query,
    remote: bool,
    best: Top<(Entry, Preview)>,
    skipped: usize,
}

impl<'a> ContentSearch<'a> {
    fn new(request: &'a Request, query: content::Query, remote: bool) -> Self {
        Self {
            request,
            query,
            remote,
            best: Top::new(),
            skipped: 0,
        }
    }

    fn match_entry(&self, entry: &Entry) -> Result<Option<Preview>, content::ContentError> {
        if self.request.cancelled.load(Ordering::Relaxed)
            || entry.kind == EntryKind::Directory
            || !self.request.spec.filter.matches(entry)
        {
            return Ok(None);
        }
        self.query.search(entry, &self.request.cancelled)
    }

    fn wave(
        &mut self,
        start: usize,
        entries: &[impl Borrow<Entry> + Sync],
        report: &mut Reporter<'_>,
    ) -> Option<()> {
        if self.request.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let matches: Vec<_> = if self.remote {
            let _slot = REMOTE_CONTENT.lock().unwrap();
            entries
                .iter()
                .map(|entry| self.match_entry(entry.borrow()))
                .collect()
        } else if entries.len() > 1
            && let Some(pool) = LOCAL_CONTENT.as_ref()
        {
            pool.install(|| {
                entries
                    .par_iter()
                    .map(|entry| self.match_entry(entry.borrow()))
                    .collect()
            })
        } else {
            entries
                .iter()
                .map(|entry| self.match_entry(entry.borrow()))
                .collect()
        };
        if self.request.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let mut changed = false;
        for (offset, matched) in matches.into_iter().enumerate() {
            match matched {
                Ok(Some(preview)) if self.best.len() < RESULT_LIMIT => {
                    let rank = Rank {
                        tier: 0,
                        score: 0,
                        index: Reverse(RowOrder::base(start + offset)),
                    };
                    self.best
                        .insert(rank, (entries[offset].borrow().clone(), preview));
                    changed = true;
                }
                Err(_) => self.skipped += 1,
                _ => {}
            }
        }
        (report.progress)(start + entries.len());
        if changed {
            report.batch(|| self.outcome());
        }
        Some(())
    }

    fn list(&mut self, entries: &[Entry], report: &mut Reporter<'_>) -> Option<()> {
        let first_size = entries.len().min(if self.remote { 1 } else { LOCAL_READS });
        let (first, remaining) = entries.split_at(first_size);
        if !first.is_empty() {
            self.wave(0, first, report)?;
        }
        let size = if self.remote { 1 } else { CONTENT_BATCH };
        for (chunk, batch) in remaining.chunks(size).enumerate() {
            self.wave(first_size + chunk * size, batch, report)?;
        }
        Some(())
    }

    fn list_rows<'row>(
        &mut self,
        mut rows: impl Iterator<Item = RowRef<'row>>,
        report: &mut Reporter<'_>,
    ) -> Option<()> {
        let mut batch = Vec::with_capacity(CONTENT_BATCH);
        let mut offset = 0;
        let mut count = if self.remote { 1 } else { LOCAL_READS };
        loop {
            batch.extend(rows.by_ref().take(count).map(|row| {
                row.as_entry()
                    .map_or_else(|| Cow::Owned(row.to_entry()), Cow::Borrowed)
            }));
            if batch.is_empty() {
                return Some(());
            }
            self.wave(offset, &batch, report)?;
            offset += batch.len();
            batch.clear();
            if !self.remote {
                count = CONTENT_BATCH;
            }
        }
    }

    fn tree(&mut self, report: &mut Reporter<'_>) -> Option<Outcome> {
        let Source::Tree { root, options } = &self.request.source else {
            return None;
        };
        let mut wave_size = if self.remote { 1 } else { LOCAL_READS };
        let mut wave = Vec::with_capacity(CONTENT_BATCH);
        let mut start = 0;
        let coverage = scan_tree(root, *options, &self.request.cancelled, |index, entry| {
            if wave.is_empty() {
                start = index;
            }
            wave.push(entry);
            if wave.len() == wave_size {
                let _ = self.wave(start, &wave, report);
                wave.clear();
                if !self.remote {
                    wave_size = CONTENT_BATCH;
                }
            }
        })?;
        if !wave.is_empty() {
            self.wave(start, &wave, report)?;
        }
        let mut result = self.outcome();
        result.coverage = coverage;
        Some(result)
    }

    fn outcome(&self) -> Outcome {
        let mut entries = Vec::with_capacity(self.best.len());
        let mut previews = HashMap::with_capacity(self.best.len());
        for (entry, preview) in self.best.ordered() {
            entries.push(entry.clone());
            previews.insert(entry.path.clone(), preview.clone());
        }
        Outcome {
            entries,
            previews,
            skipped: self.skipped,
            ..Outcome::default()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    tier: u8,
    score: u32,
    // Ties follow the traversal's order.
    index: Reverse<RowOrder>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RowOrder {
    anchor: usize,
    // Insertions at a shared anchor put descendants before ancestor siblings.
    depth: Reverse<usize>,
    order: usize,
}

impl RowOrder {
    fn base(anchor: usize) -> Self {
        Self {
            anchor,
            depth: Reverse(0),
            order: 0,
        }
    }
}

struct Ranked<T> {
    rank: Rank,
    value: T,
}

impl<T> PartialEq for Ranked<T> {
    fn eq(&self, other: &Self) -> bool {
        self.rank == other.rank
    }
}

impl<T> Eq for Ranked<T> {}

impl<T> PartialOrd for Ranked<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for Ranked<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank.cmp(&other.rank)
    }
}

enum MatchMode<'a> {
    FilterOnly,
    Terms {
        query: &'a str,
        terms: &'a [String],
        match_case: bool,
        ascii_term: Option<AsciiTerm<'a>>,
        folded_name: String,
    },
    Spans {
        pattern: &'a Regex,
        whole_word: bool,
    },
}

enum AsciiTerm<'a> {
    Exact(memchr::memmem::Finder<'a>),
    IgnoreCase(&'a [u8]),
}

impl<'a> AsciiTerm<'a> {
    fn new(term: &'a str, match_case: bool) -> Option<Self> {
        if term.len() < 8 || !term.is_ascii() {
            return None;
        }
        Some(if match_case {
            Self::Exact(memchr::memmem::Finder::new(term))
        } else {
            Self::IgnoreCase(term.as_bytes())
        })
    }

    fn may_match(&self, name: &str) -> bool {
        let bytes = name.as_bytes();
        match self {
            Self::Exact(finder) => finder.find(bytes).is_some(),
            Self::IgnoreCase(term) => {
                let initial = term[0];
                let found = bytes.len().checked_sub(term.len()).is_some_and(|last| {
                    memchr::memchr2_iter(
                        initial.to_ascii_lowercase(),
                        initial.to_ascii_uppercase(),
                        &bytes[..=last],
                    )
                    .any(|start| {
                        bytes[start + 1..start + term.len()].eq_ignore_ascii_case(&term[1..])
                    })
                });
                // Unicode lowercasing can introduce ASCII, such as K becoming k.
                found || !name.is_ascii()
            }
        }
    }
}

#[derive(Clone)]
enum MatchPlan {
    FilterOnly,
    Terms {
        query: String,
        terms: Vec<String>,
        match_case: bool,
    },
    Spans {
        pattern: Regex,
        whole_word: bool,
    },
}

impl MatchPlan {
    fn new(query: &str, options: Options) -> Result<Self, regex::Error> {
        if query.is_empty() {
            return Ok(Self::FilterOnly);
        }
        if options.regex || options.whole_word {
            let literal;
            let pattern = if options.regex {
                query
            } else {
                literal = regex::escape(query);
                &literal
            };
            return Ok(Self::Spans {
                pattern: RegexBuilder::new(pattern)
                    .case_insensitive(!options.match_case)
                    .build()?,
                whole_word: options.whole_word,
            });
        }
        let query = if options.match_case {
            query.to_owned()
        } else {
            name_index::folded(query)
        };
        let mut terms = query
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        terms.sort_unstable_by(|left, right| {
            right.len().cmp(&left.len()).then_with(|| left.cmp(right))
        });
        terms.dedup();
        Ok(Self::Terms {
            query,
            terms,
            match_case: options.match_case,
        })
    }

    fn matcher(&self) -> MatchMode<'_> {
        match self {
            Self::FilterOnly => MatchMode::FilterOnly,
            Self::Terms {
                query,
                terms,
                match_case,
            } => MatchMode::Terms {
                query,
                terms,
                match_case: *match_case,
                ascii_term: terms
                    .first()
                    .and_then(|term| AsciiTerm::new(term, *match_case)),
                folded_name: String::new(),
            },
            Self::Spans {
                pattern,
                whole_word,
            } => MatchMode::Spans {
                pattern,
                whole_word: *whole_word,
            },
        }
    }
}

impl MatchMode<'_> {
    fn rank_in_order(&mut self, index: RowOrder, name: &str) -> Option<Rank> {
        let (tier, score) = self.score(name)?;
        Some(Rank {
            tier,
            score,
            index: Reverse(index),
        })
    }

    fn score(&mut self, name: &str) -> Option<(u8, u32)> {
        let (query, terms, match_case, folded_name) = match self {
            Self::FilterOnly => return Some((0, 0)),
            Self::Spans {
                pattern,
                whole_word,
            } => {
                let first = pattern
                    .find_iter(name)
                    .find(|span| !*whole_word || is_whole_word(name, span.start(), span.end()))?;
                let tier = if first.start() == 0 && first.end() == name.len() {
                    3
                } else {
                    2
                };
                return Some((tier, 0));
            }
            Self::Terms {
                query,
                terms,
                match_case,
                ascii_term,
                folded_name,
            } => {
                if ascii_term
                    .as_ref()
                    .is_some_and(|term| !term.may_match(name))
                {
                    return None;
                }
                (query, terms, match_case, folded_name)
            }
        };
        let comparable = if *match_case
            || name
                .bytes()
                .all(|c| c.is_ascii() && !c.is_ascii_uppercase())
        {
            name
        } else {
            folded_name.clear();
            folded_name.extend(name.chars().flat_map(char::to_lowercase));
            folded_name
        };
        if comparable == *query {
            return Some((3, 0));
        }
        terms
            .iter()
            .all(|term| comparable.contains(term))
            .then_some((2, 0))
    }
}

fn is_whole_word(name: &str, start: usize, end: usize) -> bool {
    static WORD_CHAR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\w").expect("Unicode word character"));
    let word_char = |character: char| {
        if character.is_ascii() {
            character.is_ascii_alphanumeric() || character == '_'
        } else {
            WORD_CHAR.is_match(character.encode_utf8(&mut [0; 4]))
        }
    };
    start != end
        && !name[..start].chars().next_back().is_some_and(word_char)
        && !name[end..].chars().next().is_some_and(word_char)
}

struct Top<T> {
    best: BinaryHeap<Reverse<Ranked<T>>>,
}

impl<T> Top<T> {
    fn new() -> Self {
        Self {
            best: BinaryHeap::with_capacity(RESULT_LIMIT + 1),
        }
    }

    fn len(&self) -> usize {
        self.best.len()
    }

    fn is_empty(&self) -> bool {
        self.best.is_empty()
    }

    fn insert(&mut self, rank: Rank, value: T) {
        if self.best.len() < RESULT_LIMIT {
            self.best.push(Reverse(Ranked { rank, value }));
        } else if self.best.peek().is_some_and(|worst| worst.0.rank < rank) {
            *self.best.peek_mut().unwrap() = Reverse(Ranked { rank, value });
        }
    }

    fn finish(self) -> impl Iterator<Item = T> {
        self.best
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse(item)| item.value)
    }

    fn ordered(&self) -> Vec<&T> {
        let mut ranked: Vec<_> = self.best.iter().map(|Reverse(item)| item).collect();
        ranked.sort_unstable_by_key(|item| Reverse(item.rank));
        ranked.into_iter().map(|item| &item.value).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mft_inventory_memory_is_reserved_from_existing_candidate_budget() {
        for mib in INDEX_MEMORY_PRESETS_MIB.iter().copied().skip(1) {
            let (directory, no_reservation) = split_index_memory(mib, false, false);
            let (mft, reserved_mib) = split_index_memory(mib, true, false);
            assert_eq!(no_reservation, 0);
            assert!(reserved_mib > 0);
            assert_eq!(mft.catalogue, directory.catalogue);
            assert_eq!(
                mft.candidate_cache + reserved_mib as usize * MIB,
                directory.candidate_cache
            );
            assert_eq!(
                mft.catalogue + mft.candidate_cache + reserved_mib as usize * MIB,
                (mib as usize).saturating_mul(MIB)
            );
            assert!(mft.candidate_build < directory.candidate_build);
        }
    }

    #[test]
    fn mft_inventory_memory_has_an_explicit_opt_in_boundary_and_perf_override() {
        for mib in [DEFAULT_INDEX_MEMORY_MIB, MIN_MFT_RESIDENT_TOTAL_MIB - 1] {
            assert_eq!(
                split_index_memory(mib, true, false),
                split_index_memory(mib, false, false)
            );
        }
        assert_eq!(
            split_index_memory(MIN_MFT_RESIDENT_TOTAL_MIB, true, false).1,
            113
        );
        let (directory, no_reservation) = split_index_memory(DEFAULT_INDEX_MEMORY_MIB, false, true);
        let (mft, unlimited) = split_index_memory(DEFAULT_INDEX_MEMORY_MIB, true, true);
        assert_eq!(no_reservation, 0);
        assert_eq!(unlimited, u32::MAX);
        assert_eq!(mft, directory);
        assert_eq!(mft.candidate_cache, usize::MAX);
        assert_eq!(mft.candidate_build, usize::MAX);
    }

    fn add(ranking: &mut Top<usize>, mode: &mut MatchMode<'_>, index: usize, name: &str) {
        let rank = mode.rank_in_order(RowOrder::base(index), name).unwrap();
        ranking.insert(rank, index);
    }

    fn perform(request: &Request, mut progress: impl FnMut(usize)) -> Option<Outcome> {
        execute(
            request,
            false,
            false,
            &mut Reporter {
                progress: &mut progress,
                batch: &mut |_| {},
                last_batch: None,
            },
        )
    }

    #[test]
    fn filename_search_combines_word_boundaries_regex_and_case() {
        let options = Options {
            whole_word: true,
            ..Options::default()
        };
        let plan = MatchPlan::new("cat", options).unwrap();
        let mut word = plan.matcher();
        assert_eq!(word.score("cat"), Some((3, 0)));
        for hit in ["cat.txt", "CAT.txt", "a-cat.txt", "catalog-cat.txt"] {
            assert!(word.score(hit).is_some(), "{hit}");
        }
        for miss in [
            "catalog",
            "bobcat.txt",
            "other_cat.txt",
            "猫cat.txt",
            "cat\u{0301}.txt",
        ] {
            assert!(word.score(miss).is_none(), "{miss}");
        }
        let regex_options = Options {
            match_case: true,
            regex: true,
            ..options
        };
        let plan = MatchPlan::new("ca[tr]", regex_options).unwrap();
        let mut regex = plan.matcher();
        assert!(regex.score("car.txt").is_some());
        assert!(regex.score("CAR.txt").is_none());
        assert!(regex.score("carts.txt").is_none());

        let plan = MatchPlan::new(
            "AbC",
            Options {
                match_case: true,
                ..Options::default()
            },
        )
        .unwrap();
        let mut case = plan.matcher();
        assert_eq!(case.score("AbC"), Some((3, 0)));
        assert!(case.score("abc").is_none());
    }

    #[test]
    fn invalid_regex_is_rejected_before_listing_the_root() {
        let request = Request {
            key: RequestKey {
                view: 1,
                generation: 1,
            },
            query_generation: 1,
            query: "[".into(),
            options: Options {
                regex: true,
                ..Options::default()
            },
            spec: Spec::default(),
            listing_root: None,
            source: Source::Tree {
                root: PathBuf::new(),
                options: ListingOptions::default(),
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let outcome = perform(&request, |_| {}).unwrap();
        assert!(outcome.invalid_pattern.is_some());
        assert!(!outcome.coverage.is_partial());
        assert!(outcome.entries.is_empty());
    }

    #[test]
    fn exact_precedes_term_matches_and_results_are_bounded() {
        let plan = MatchPlan::new("ABC", Options::default()).unwrap();
        let mut mode = plan.matcher();
        let mut ranking = Top::new();
        assert!(mode.score("a-b-c").is_none());
        assert_eq!(mode.score("outside_abc"), Some((2, 0)));
        for id in 2..250 {
            add(&mut ranking, &mut mode, id, "outside abc");
        }
        add(&mut ranking, &mut mode, 1000, "abc");
        let ranks: Vec<_> = ranking.finish().collect();
        assert_eq!(ranks.len(), RESULT_LIMIT);
        assert_eq!(&ranks[..3], [1000, 2, 3]);
    }

    #[test]
    fn normal_search_requires_each_substring_and_searches_extensions() {
        let plan = MatchPlan::new(" q3\u{3000}報告  ", Options::default()).unwrap();
        let mut matching = plan.matcher();
        for name in [
            "報告 Q3.txt",
            "Q3\t報告.txt",
            "月次報告 Q3.txt",
            "報告 Q30.txt",
            "報告-Q3.txt",
        ] {
            assert_eq!(matching.score(name), Some((2, 0)), "{name}");
        }
        for miss in ["報告.txt", "Q3.txt", "報 Q3告.txt"] {
            assert_eq!(matching.score(miss), None, "{miss}");
        }
        let plan = MatchPlan::new("報告", Options::default()).unwrap();
        let mut matching = plan.matcher();
        assert_eq!(matching.score("月次報告.txt"), Some((2, 0)));
        let plan = MatchPlan::new("TX", Options::default()).unwrap();
        assert_eq!(plan.matcher().score("報告.txt"), Some((2, 0)));
        let plan = MatchPlan::new("報告.txt", Options::default()).unwrap();
        assert_eq!(plan.matcher().score("報告.txt"), Some((3, 0)));
    }

    #[test]
    fn ascii_prefilter_preserves_term_matching_and_unicode_folding() {
        let exact = Some((3, 0));
        let partial = Some((2, 0));
        let cases = [
            ("kernelrust", "KERNELRUST", [exact, None]),
            (
                "kernelrust",
                "prefixkernelrustsuffix.txt",
                [partial, partial],
            ),
            ("kernelrust", "prefixKernelRust.txt", [partial, None]),
            ("kernelrust", "KernelRust", [exact, None]),
            ("kernelrust", "КernelRust", [None, None]),
            ("kernelrust", "root/KernelRust.txt", [partial, None]),
            ("kernelrust q3", "q30-kernelrust.txt", [partial, partial]),
            ("kernelrust q3", "kernelrust.txt", [None, None]),
            ("12345678", "1234567", [None, None]),
        ];
        for (query, name, expected) in cases {
            for (match_case, expected) in [false, true].into_iter().zip(expected) {
                let options = Options {
                    match_case,
                    ..Options::default()
                };
                let plan = MatchPlan::new(query, options).unwrap();
                let mut reference = plan.matcher();
                let MatchMode::Terms { ascii_term, .. } = &mut reference else {
                    unreachable!();
                };
                assert!(ascii_term.take().is_some());
                let result = plan.matcher().score(name);
                assert_eq!(result, reference.score(name), "{query}, {name}");
                assert_eq!(result, expected, "{query}, {name}, match_case={match_case}");
            }
        }
        assert!(AsciiTerm::new("1234567", false).is_none());
        assert!(AsciiTerm::new("12345678", false).is_some());
    }

    #[test]
    fn folder_search_returns_matching_entry_with_request_generation() {
        let (search, results) = start();
        let key = RequestKey {
            view: 2,
            generation: 7,
        };
        let report = PathBuf::from("current/Report.txt");
        search.request(
            key,
            12,
            "REPORT".into(),
            Options::default(),
            Arc::new([
                Entry::new(report.clone(), "Report.txt".into(), EntryKind::File),
                Entry::new("current/Notes".into(), "Notes".into(), EntryKind::Directory),
            ]),
        );
        let event = finished(&results);
        assert_eq!(event.key, key);
        assert_eq!(event.query_generation, 12);
        assert_eq!(event.entries.len(), 1);
        assert_eq!(event.entries[0].path, report);
        assert!(!event.coverage.is_partial());
    }

    #[test]
    fn recursive_search_reads_children_and_reports_missing_roots() {
        let root =
            std::env::temp_dir().join(format!("altove-recursive-search-{}", std::process::id()));
        let child = root.join("child");
        let nested = child.join("Report.txt");
        fs::create_dir_all(&child).unwrap();
        fs::write(&nested, b"report").unwrap();
        let (search, results) = start();
        let key = RequestKey {
            view: 3,
            generation: 1,
        };
        let request = Request {
            key,
            query_generation: 5,
            query: "report".into(),
            options: Options::default(),
            spec: Spec::default(),
            listing_root: None,
            source: Source::Tree {
                root: root.clone(),
                options: ListingOptions::default(),
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut processed = Vec::new();
        perform(&request, |count| processed.push(count)).unwrap();
        search.request_recursive(key, 5, "report".into(), root.clone());
        let event = finished(&results);
        assert_eq!(event.key, key);
        assert_eq!(event.query_generation, 5);
        assert!(!event.coverage.is_partial());
        assert_eq!(event.entries[0].path, nested);
        assert_eq!(event.entries.len(), 1);
        search.request_recursive(key, 6, "report".into(), child.join("missing"));
        let event = finished(&results);
        fs::remove_file(nested).unwrap();
        fs::remove_dir(child).unwrap();
        fs::remove_dir(root).unwrap();
        assert_eq!(processed, [1, 2]);
        assert_eq!(event.query_generation, 6);
        assert!(event.coverage.warning.is_some());
        assert_eq!(event.coverage.denied, 0);
        assert!(event.entries.is_empty());
    }

    #[test]
    fn cancelled_search_does_not_return_matches() {
        let request = Request {
            key: RequestKey {
                view: 1,
                generation: 1,
            },
            query_generation: 1,
            query: "file".into(),
            options: Options::default(),
            spec: Spec::default(),
            listing_root: None,
            source: Source::Listing(Arc::new([Entry::new(
                "file".into(),
                "file".into(),
                EntryKind::File,
            )])),
            cancelled: Arc::new(AtomicBool::new(true)),
        };
        assert!(
            perform(&request, |_| panic!(
                "canceled search must not report progress"
            ))
            .is_none()
        );
    }

    #[test]
    fn local_direct_search_preserves_streaming_dfs_order_and_cancels() {
        let root =
            std::env::temp_dir().join(format!("altove-local-direct-search-{}", std::process::id()));
        for name in ["first", "second", "third", "fourth"] {
            let folder = root.join(name).join("nested");
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("equal.txt"), b"fixture").unwrap();
        }
        let wide = root.join("first");
        for row in 0..=LOCAL_DIRECTORY_PAGE {
            fs::write(wide.join(format!("entry-{row:03}.txt")), b"fixture").unwrap();
        }
        let requested = AtomicBool::new(false);
        let options = ListingOptions::default();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let mut serial = Vec::new();
        let mut parallel = Vec::new();
        let stable_row = |order, row: Entry| (order, row.path, row.kind, row.metadata.size);
        let expected_coverage = scan_tree(&root, options, &requested, |order, row| {
            serial.push(stable_row(order, row))
        });
        let actual_coverage = walk_local_tree(&root, options, &requested, &pool, |order, row| {
            parallel.push(stable_row(order, row))
        });
        assert_eq!(actual_coverage, expected_coverage);
        assert_eq!(parallel.len(), serial.len());
        for (actual, expected) in parallel.iter().zip(&serial) {
            assert_eq!(actual, expected);
        }

        let result = walk_local_tree(&root, options, &requested, &pool, |order, _| {
            assert_eq!(order, 0);
            requested.store(true, Ordering::Relaxed);
        });
        assert!(result.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn anchored_path_search_matches_full_walk_with_visibility_and_filter() {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW},
            core::PCWSTR,
        };

        let root =
            std::env::temp_dir().join(format!("altove-anchored-path-{}", std::process::id()));
        let program = root.join("Windows").join("Tools");
        let hidden = program.join("Archive");
        let rival = root.join("Windows.old").join("Tools");
        for folder in [&program, &hidden, &rival] {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("Runner.exe"), b"fixture").unwrap();
        }
        let wide: Vec<_> = hidden.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN) }.unwrap();

        let options = Options {
            regex: true,
            ..Options::default()
        };
        let mut request = Request {
            key: RequestKey {
                view: 1,
                generation: 1,
            },
            query_generation: 1,
            query: String::new(),
            options,
            spec: Spec {
                target: Target::Path,
                filter: Filter {
                    kind: Some(EntryKind::File),
                    ..Filter::default()
                },
                ..Spec::default()
            },
            listing_root: None,
            source: Source::Tree {
                root: root.clone(),
                options: ListingOptions::default(),
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        for pattern in [
            r"^WINDOWS\\tools\\runner\.exe$",
            r"^Windows\\Tools\\.*\.exe$",
        ] {
            request.query = pattern.into();
            let plan = MatchPlan::new(pattern, options).unwrap();
            let mut reporter = Reporter {
                progress: &mut |_| {},
                batch: &mut |_| {},
                last_batch: None,
            };
            let scan = rank_tree(&request, &plan, None, false, &mut reporter).unwrap();
            let pruned = perform(&request, |_| {}).unwrap();
            assert!(!pruned.coverage.is_partial());
            assert_eq!(pruned.entries.len(), 1);
            assert_eq!(pruned.entries[0].path, program.join("Runner.exe"));
            assert_eq!(pruned.entries[0].path, scan.entries[0].path);
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn finished(events: &flume::Receiver<Event>) -> Finished {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match events
                .recv_deadline(deadline)
                .expect("the worker must return a result")
            {
                Event::Finished(result) => return result,
                Event::Progress { .. }
                | Event::Batch(_)
                | Event::DiskBatch(_)
                | Event::ScopeChanged(_) => continue,
            }
        }
    }

    #[test]
    fn listing_progress_counts_processed_entries_including_nonmatches() {
        let request = listing_request(
            "match",
            Arc::new([
                Entry::new("match.txt".into(), "match.txt".into(), EntryKind::File),
                Entry::new("other.txt".into(), "other.txt".into(), EntryKind::File),
            ]),
        );
        let mut processed = Vec::new();
        let matches = perform(&request, |count| processed.push(count)).unwrap();
        assert_eq!(processed, [1, 2]);
        assert_eq!(matches.entries.len(), 1);
    }

    #[test]
    fn cached_name_search_returns_current_metadata_with_reused_entries() {
        let path = PathBuf::from("report.txt");
        let mut entry = Entry::new(path.clone(), "report.txt".into(), EntryKind::File);
        entry.metadata.size = Some(1);
        let entries: Arc<[Entry]> = Arc::new([entry]);
        let request = listing_request("report", entries.clone());
        let plan = MatchPlan::new("report", request.options).unwrap();
        let metadata = EntryMetadata {
            size: Some(2),
            ..entries[0].metadata.clone()
        };
        let result = search_cached(
            &request,
            Prepared::Name(plan),
            "report",
            CachedRows {
                entries: Rows::Listing(entries.clone()),
                coverage: Coverage::default(),
                metadata: Some(Arc::new(HashMap::from([(path, metadata)]))),
                delta: None,
                restored: false,
            },
            false,
            &mut Reporter {
                progress: &mut |_| {},
                batch: &mut |_| {},
                last_batch: None,
            },
        )
        .unwrap();
        assert_eq!(entries[0].metadata.size, Some(1));
        assert_eq!(result.entries[0].metadata.size, Some(2));
    }

    #[test]
    fn indexed_delta_preserves_traversal_ties_and_existing_result_cap() {
        let entries: Arc<[Entry]> = (0..RESULT_LIMIT + 2)
            .map(|index| {
                Entry::new(
                    PathBuf::from(format!("base-{index}/hit")),
                    "hit".into(),
                    EntryKind::File,
                )
            })
            .collect::<Vec<_>>()
            .into();
        let delta = catalogue::RowDelta {
            removed: RoaringBitmap::from_iter([0]),
            added: vec![
                catalogue::AddedRow {
                    anchor: 1,
                    depth: 2,
                    order: 0,
                    entry: Entry::new("deeper/hit".into(), "hit".into(), EntryKind::File),
                },
                catalogue::AddedRow {
                    anchor: 1,
                    depth: 1,
                    order: 0,
                    entry: Entry::new("shallower/hit".into(), "hit".into(), EntryKind::File),
                },
            ],
        };
        let request = listing_request("hit", entries.clone());
        let plan = MatchPlan::new("hit", request.options).unwrap();
        let work = NameSearch {
            request: &request,
            plan: &plan,
            entries: RowView::Listing(&entries),
            delta: Some(&delta),
            pool: None,
        };
        let index = name_index::Index::for_test(entries.clone(), None);
        let result = rank_indexed(
            &work,
            "hit",
            Some(&index),
            &mut Reporter {
                progress: &mut |_| {},
                batch: &mut |_| {},
                last_batch: None,
            },
        )
        .unwrap();
        assert_eq!(result.entries.len(), RESULT_LIMIT);
        assert_eq!(result.entries[0].path, delta.added[0].entry.path);
        assert_eq!(result.entries[1].path, delta.added[1].entry.path);
        assert_eq!(result.entries[2].path, entries[1].path);
        assert_eq!(
            result.entries[RESULT_LIMIT - 1].path,
            entries[RESULT_LIMIT - 2].path
        );
    }

    fn listing_request(query: &str, entries: Arc<[Entry]>) -> Request {
        Request {
            key: RequestKey {
                view: 1,
                generation: 1,
            },
            query_generation: 1,
            query: query.to_owned(),
            options: Options::default(),
            spec: Spec::default(),
            listing_root: Some(PathBuf::from("root")),
            source: Source::Listing(entries),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn parallel_and_indexed_name_ranking_match_serial_with_terms_and_ties() {
        let entries: Arc<[Entry]> = (0..PARALLEL_THRESHOLD + 1)
            .map(|row| {
                let name = match row {
                    0..=4 => "prefix abc.txt",
                    1_025..=1_050 => "prefix_abc.txt",
                    PARALLEL_THRESHOLD => "ABC",
                    _ => "unrelated.txt",
                };
                Entry::new(
                    format!("root/{row}/{name}").into(),
                    name.into(),
                    EntryKind::File,
                )
            })
            .collect::<Vec<_>>()
            .into();
        let request = listing_request("abc", entries.clone());
        let plan = MatchPlan::new("abc", request.options).unwrap();
        let expected = NameSearch {
            request: &request,
            plan: &plan,
            entries: RowView::Listing(&entries),
            delta: None,
            pool: None,
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let parallel = NameSearch {
            pool: Some(&pool),
            ..expected
        };
        let index = name_index::Index::for_test(entries.clone(), None);
        let mut report = Reporter {
            progress: &mut |_| {},
            batch: &mut |_| {},
            last_batch: None,
        };
        let serial = rank_indexed(&expected, "abc", None, &mut report)
            .unwrap()
            .entries;
        let actual = rank_indexed(&parallel, "abc", Some(&index), &mut report)
            .unwrap()
            .entries;
        assert_eq!(actual, serial);
        assert_eq!(actual[0].name, "ABC");
        assert_eq!(actual.len(), 32);
        assert!(
            actual[1..6]
                .iter()
                .all(|entry| entry.name == "prefix abc.txt")
        );
        assert!(
            actual[6..]
                .iter()
                .all(|entry| entry.name == "prefix_abc.txt")
        );
    }

    #[test]
    fn path_and_filter_only_use_relative_path_and_match_all_filters() {
        let mut report = Entry::new(
            "root/team/Report.TXT".into(),
            "Report.TXT".into(),
            EntryKind::File,
        );
        report.metadata.attributes = 0x20;
        let mut other = Entry::new(
            "root/other/Report.TXT".into(),
            "Report.TXT".into(),
            EntryKind::File,
        );
        other.metadata.attributes = 0x1;
        let entries: Arc<[Entry]> = Arc::new([report, other]);
        let mut request = listing_request("team", entries);
        request.spec.target = Target::Path;
        assert_eq!(perform(&request, |_| {}).unwrap().entries.len(), 1);
        request.query = "team/report".into();
        assert_eq!(perform(&request, |_| {}).unwrap().entries.len(), 1);
        request.query = "report team".into();
        assert_eq!(perform(&request, |_| {}).unwrap().entries.len(), 1);
        request.query = "tea report".into();
        assert_eq!(perform(&request, |_| {}).unwrap().entries.len(), 1);
        request.query = "teem report".into();
        assert!(perform(&request, |_| {}).unwrap().entries.is_empty());

        request.query.clear();
        request.spec.filter = Filter {
            extension: Some("txt".into()),
            kind: Some(EntryKind::File),
            required_attributes: 0x20,
        };
        let result = perform(&request, |_| {}).unwrap();
        assert_eq!(result.entries.len(), 1);
        assert_eq!(
            result.entries[0].path,
            PathBuf::from("root/team/Report.TXT")
        );
    }

    #[test]
    fn indexed_literals_keep_late_exact_matches_and_first_hundred_eligible_rows() {
        let names = std::iter::repeat_n("ab partial", 125).chain(["AB", "ab"]);
        let entries: Arc<[Entry]> = names
            .enumerate()
            .map(|(row, name)| {
                let kind = if row % 4 == 0 {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                };
                Entry::new(
                    Path::new("root").join(row.to_string()).join(name),
                    name.into(),
                    kind,
                )
            })
            .collect::<Vec<_>>()
            .into();
        let index = name_index::Index::for_test(entries.clone(), None);
        for kind in [None, Some(EntryKind::File)] {
            let mut request = listing_request("ab", entries.clone());
            request.options.match_case = true;
            request.spec.filter.kind = kind;
            assert_index_matches_scan(&request, &entries, &index);
        }
    }

    #[test]
    fn indexed_exact_fingerprint_collisions_do_not_fill_literal_limit() {
        let names = std::iter::repeat_n("needle early", 125)
            .chain(["needle"])
            .chain(std::iter::repeat_n("needle late", 125));
        let entries: Arc<[Entry]> = names
            .enumerate()
            .map(|(row, name)| {
                Entry::new(
                    Path::new("root").join(row.to_string()).join(name),
                    name.into(),
                    EntryKind::File,
                )
            })
            .collect::<Vec<_>>()
            .into();
        let mut index = name_index::Index::serial_for_test(&entries, None);
        index.force_exact_candidates("needle", (125..251).collect());
        let request = listing_request("needle", entries.clone());
        assert_index_matches_scan(&request, &entries, &index);
    }

    #[test]
    fn indexed_terms_match_serial_for_unicode_case_whitespace_and_relative_paths() {
        let entries: Arc<[Entry]> = [
            ("reports", "café 2.txt"),
            ("reports", "cafe 2.txt"),
            ("reports", "É.txt"),
            ("reports", "CAFE.txt"),
            ("reports", "Cafe\u{301}.txt"),
            ("reports", "Kelvin.txt"),
            ("logs", "unrelated.txt"),
            ("資料", "data 設計Doc 文書.txt"),
            ("資料", "設-計-d-o-c.md"),
            ("logs", "文書 d oc.txt"),
            ("logs", "👩‍🔬d-o-c.md"),
            ("logs", "👩‍💻doc.txt"),
            ("logs", "hash#tag.txt"),
        ]
        .into_iter()
        .map(|(directory, name)| {
            Entry::new(
                Path::new("root").join(directory).join(name),
                name.into(),
                EntryKind::File,
            )
        })
        .collect::<Vec<_>>()
        .into();
        let index = name_index::Index::for_test(entries.clone(), None);
        for query in [
            "cafe 2",
            "2　café",
            "café",
            "é",
            "Cafe\u{301}",
            "Kelvin",
            "設計doc",
            "計do",
            "文書 d oc",
            "👩‍💻doc",
            "hash#tag",
        ] {
            let request = listing_request(query, entries.clone());
            assert_index_matches_scan(&request, &entries, &index);
        }
        let mut case_sensitive = listing_request("CAFE", entries.clone());
        case_sensitive.options.match_case = true;
        assert_index_matches_scan(&case_sensitive, &entries, &index);
        let path = name_index::Index::for_test(entries.clone(), Some(Path::new("root")));
        for query in ["reports", "資料", "文書 資料", "por café"] {
            let mut request = listing_request(query, entries.clone());
            request.spec.target = Target::Path;
            assert_index_matches_scan(&request, &entries, &path);
        }
    }

    #[test]
    fn indexed_shards_keep_duplicate_name_order_and_selected_metadata() {
        let entries: Arc<[Entry]> = (0..17_001)
            .map(|row| {
                let name = if row % 47 == 0 {
                    "dup.txt"
                } else {
                    "other.txt"
                };
                let mut entry = Entry::new(
                    Path::new("root").join(row.to_string()).join(name),
                    name.into(),
                    EntryKind::File,
                );
                if row % 2 == 0 {
                    entry.metadata.attributes = 0x20;
                }
                entry
            })
            .collect::<Vec<_>>()
            .into();
        let index = name_index::Index::for_test(entries.clone(), None);
        let mut request = listing_request("dup.txt", entries.clone());
        request.spec.filter.extension = Some("txt".into());
        request.spec.filter.required_attributes = 0x20;
        assert_index_matches_scan(&request, &entries, &index);
    }

    fn assert_index_matches_scan(request: &Request, entries: &[Entry], index: &name_index::Index) {
        let plan = MatchPlan::new(&request.query, request.options).unwrap();
        let work = NameSearch {
            request,
            plan: &plan,
            entries: RowView::Listing(entries),
            delta: None,
            pool: None,
        };
        let mut report = Reporter {
            progress: &mut |_| {},
            batch: &mut |_| {},
            last_batch: None,
        };
        let expected = rank_indexed(&work, &request.query, None, &mut report)
            .unwrap()
            .entries;
        let actual = rank_indexed(&work, &request.query, Some(index), &mut report)
            .unwrap()
            .entries;
        assert!(
            !expected.is_empty(),
            "fixture has no matches for {:?}",
            request.query
        );
        assert_eq!(actual, expected, "{}", request.query);
    }

    #[test]
    fn regex_name_candidates_keep_unicode_and_skip_only_proven_nonmatches() {
        let entries: Arc<[Entry]> = [
            "Search-report.json",
            "ſearch-report.json",
            "search-notes.txt",
            "logs.txt",
        ]
        .into_iter()
        .map(|name| Entry::new(name.into(), name.into(), EntryKind::File))
        .collect::<Vec<_>>()
        .into();
        let index = name_index::Index::for_test(entries.clone(), None);
        let mut request = listing_request(r"search-[a-z]+\.json$", entries.clone());
        request.options.regex = true;
        let plan = MatchPlan::new(&request.query, request.options).unwrap();
        let work = NameSearch {
            request: &request,
            plan: &plan,
            entries: RowView::Listing(&entries),
            delta: None,
            pool: None,
        };
        let mut report = Reporter {
            progress: &mut |_| {},
            batch: &mut |_| {},
            last_batch: None,
        };
        let rows = index
            .regex_candidates(&request.query, true, &request.cancelled)
            .unwrap();
        assert!(rows.len() < 4);
        let expected = rank_indexed(&work, &request.query, None, &mut report)
            .unwrap()
            .entries;
        let actual = rank_indexed(&work, &request.query, Some(&index), &mut report)
            .unwrap()
            .entries;
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 2);
        assert!(
            index
                .regex_candidates("s|l", true, &request.cancelled)
                .is_none()
        );
    }

    #[test]
    #[ignore = "opt-in search timing comparison"]
    fn name_search_worker_timing() {
        const COUNT: usize = 100_000;
        let entries: Arc<[Entry]> = (0..COUNT)
            .map(|i| {
                let name = if i % 1_001 == 0 {
                    format!("search-target-{i}.txt")
                } else {
                    format!("search-candidate-{i}.txt")
                };
                Entry::new(Path::new("root").join(&name), name.into(), EntryKind::File)
            })
            .collect::<Vec<_>>()
            .into();
        let request = listing_request("searchtarget", entries.clone());
        let plan = MatchPlan::new(&request.query, request.options).unwrap();
        let serial = NameSearch {
            request: &request,
            plan: &plan,
            entries: RowView::Listing(&entries),
            delta: None,
            pool: None,
        };
        let pool = SEARCH_CPU.as_ref().unwrap();
        let parallel = NameSearch {
            pool: Some(pool),
            ..serial
        };
        let mut report = Reporter {
            progress: &mut |_| {},
            batch: &mut |_| {},
            last_batch: None,
        };
        let mut samples = [(Duration::ZERO, Duration::ZERO); 7];
        for sample in &mut samples {
            let started = Instant::now();
            let first = rank_indexed(&serial, &request.query, None, &mut report).unwrap();
            let serial_elapsed = started.elapsed();
            let started = Instant::now();
            let second = rank_indexed(&parallel, &request.query, None, &mut report).unwrap();
            *sample = (serial_elapsed, started.elapsed());
            assert_eq!(first.entries, second.entries);
            assert_eq!(first.entries.len(), RESULT_LIMIT);
        }
        eprintln!(
            "name search {COUNT} entries, 1 vs {} workers; sample times {samples:?}",
            pool.current_num_threads()
        );
        for target in [Target::Name, Target::Path] {
            let path = (target == Target::Path).then(|| Path::new("root"));
            let started = Instant::now();
            let serial_index = name_index::Index::serial_for_test(&entries, path);
            let serial_build = started.elapsed();
            drop(serial_index);
            let started = Instant::now();
            let index = name_index::Index::for_test(entries.clone(), path);
            let build = started.elapsed();
            for query in ["search", "searchtarget", "missingzzz"] {
                let mut request = listing_request(query, entries.clone());
                request.spec.target = target;
                let plan = MatchPlan::new(&request.query, request.options).unwrap();
                let work = NameSearch {
                    request: &request,
                    plan: &plan,
                    ..parallel
                };
                let expected = rank_indexed(&work, query, None, &mut report).unwrap();
                let samples = std::array::from_fn::<_, 15, _>(|_| {
                    let started = Instant::now();
                    let actual = rank_indexed(&work, query, Some(&index), &mut report).unwrap();
                    let elapsed = started.elapsed();
                    assert_eq!(expected.entries, actual.entries);
                    elapsed
                });
                let mut sorted = samples;
                sorted.sort_unstable();
                eprintln!(
                    "{target:?} search {COUNT} rows, {query}: serial build {serial_build:?}, parallel build {build:?}, indexed median {:?}, max {:?}",
                    sorted[sorted.len() / 2],
                    sorted[sorted.len() - 1],
                );
            }
        }
    }
}

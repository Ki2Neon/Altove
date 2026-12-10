use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

#[cfg(all(windows, any(test, feature = "search-perf")))]
use crate::browser::REPARSE_POINT;
#[cfg(test)]
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
#[cfg(test)]
use roaring::RoaringBitmap;
#[cfg(all(windows, any(test, feature = "search-perf")))]
use std::os::windows::fs::MetadataExt;
#[cfg(any(test, feature = "search-perf"))]
use std::time::Instant;
#[cfg(any(test, feature = "search-perf", not(windows)))]
use std::{fs, io};

#[cfg(test)]
use crate::browser::EntryMetadata;
use crate::browser::{self, Entry, EntryKind, ListingOptions, RequestKey};
#[cfg(test)]
use rows::{RowRef, RowView, Rows};

#[cfg(all(test, windows))]
mod benchmark;
#[cfg(test)]
mod catalogue;
#[cfg(test)]
mod disk_index;
#[cfg(windows)]
mod filtered_watch;
mod journal;
#[cfg(test)]
mod live_tree;
mod local_directory;
#[cfg(test)]
mod merged_rows;
mod mft;
mod name_text;
#[cfg(not(test))]
mod posting_budget;
mod scope;
#[cfg(not(test))]
use posting_budget as disk_index;
#[cfg(not(test))]
use scope as catalogue;
#[cfg(test)]
mod name_index;
#[cfg(test)]
mod path_query;
mod preview_index;
mod resident_watch;
#[cfg(test)]
mod rows;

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

pub(crate) const DEFAULT_INDEX_MEMORY_MIB: u32 = 0;
const MIN_BOUNDED_INDEX_MEMORY_MIB: u32 = 180;
pub(crate) const INDEX_MEMORY_PRESETS_MIB: &[u32] = &[
    0,
    MIN_BOUNDED_INDEX_MEMORY_MIB,
    512,
    1_024,
    2_048,
    4_096,
    8_192,
    16_384,
    32_768,
];
pub(crate) const DEFAULT_DISK_INDEX_GIB: u32 = 4;
pub(crate) const MAX_DISK_INDEX_GIB: u32 = 32;
static RESIDENT_WATCH_PREFERENCE: AtomicBool = AtomicBool::new(false);
pub(crate) fn request_mft_access(owner: isize) -> bool {
    #[cfg(feature = "ui-test-visuals")]
    if deny_mft_uac_for_test() {
        eprintln!("altove_test mft_uac_requested");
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

#[cfg(test)]
fn parallel_catalogue_enabled() -> bool {
    #[cfg(any(test, feature = "search-perf"))]
    return matches!(parallel_search_mode(), "catalogue" | "both");
    #[cfg(not(any(test, feature = "search-perf")))]
    false
}

#[cfg(test)]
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

#[cfg(all(windows, not(feature = "search-perf")))]
fn search_performance_trace() -> bool {
    false
}

#[cfg(feature = "search-perf")]
pub(crate) fn perf_requested_query(query: &str) -> bool {
    static EXPECTED: LazyLock<Option<std::ffi::OsString>> =
        LazyLock::new(|| std::env::var_os("ALTOVE_TEST_RENDER_EXPECT_QUERY"));
    EXPECTED.as_ref().is_none_or(|expected| expected == query)
}

#[cfg(all(windows, test, feature = "search-perf"))]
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
    resident_watch::set_enabled(enabled && disk_index::budget() > 0);
}

pub(crate) fn close_disk_index() {
    mft::release_access();
}

pub(crate) fn clear_disk_index() -> Result<(), String> {
    mft::clear_index()
}

#[cfg(test)]
const MIB: usize = 1_024 * 1_024;
#[cfg(test)]
const MIN_MFT_RESIDENT_TOTAL_MIB: u32 = 512;
#[cfg(test)]
const MFT_POSTING_MIN_MIB: u32 = 16;
static INDEX_MEMORY_MIB: AtomicU32 = AtomicU32::new(DEFAULT_INDEX_MEMORY_MIB);

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IndexMemoryLimits {
    catalogue: usize,
    candidate_cache: usize,
    candidate_build: usize,
}

pub(crate) fn normalize_index_memory_mib(mib: u32) -> u32 {
    if mib == 0 {
        0
    } else {
        mib.clamp(
            MIN_BOUNDED_INDEX_MEMORY_MIB,
            INDEX_MEMORY_PRESETS_MIB[INDEX_MEMORY_PRESETS_MIB.len() - 1],
        )
    }
}

#[cfg(test)]
fn split_index_memory(mib: u32, mft_enabled: bool, unlimited: bool) -> (IndexMemoryLimits, u32) {
    if unlimited || mib == 0 {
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
    let mft_mib = if mft_enabled {
        if mib >= MIN_MFT_RESIDENT_TOTAL_MIB {
            (candidate_memory / (2 * MIB)) as u32
        } else {
            MFT_POSTING_MIN_MIB
        }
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

#[cfg(test)]
fn current_index_memory() -> (IndexMemoryLimits, u32) {
    split_index_memory(
        INDEX_MEMORY_MIB.load(Ordering::Relaxed),
        cfg!(windows),
        unlimited_index_memory(),
    )
}

#[cfg(test)]
fn index_memory_limits() -> IndexMemoryLimits {
    current_index_memory().0
}

pub(in crate::search) fn mft_posting_budget_mib() -> u32 {
    let mib = INDEX_MEMORY_MIB.load(Ordering::Relaxed);
    if mib == 0 || unlimited_index_memory() {
        u32::MAX
    } else {
        mib
    }
}

#[cfg(test)]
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
    let before = mft_posting_budget_mib();
    if INDEX_MEMORY_MIB.swap(mib, Ordering::Relaxed) != mib {
        if mft_posting_budget_mib() != before {
            mft::clear_resident();
        }
        #[cfg(test)]
        notify_index_memory_change();
    }
}

const RESULT_LIMIT: usize = 100;
const QUEUE_CAPACITY: usize = 16;
const DELIVERY_INTERVAL: Duration = Duration::from_millis(25);
#[cfg(test)]
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const PARALLEL_THRESHOLD: usize = 4_096;
#[cfg(test)]
const RANK_CHUNK: usize = 1_024;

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
    Finished(Finished),
    #[cfg(test)]
    ScopeChanged(PathBuf),
}

pub struct Finished {
    pub key: RequestKey,
    pub query_generation: u64,
    pub entries: Arc<[Entry]>,
    pub coverage: Coverage,
    pub invalid_pattern: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    pub denied: usize,
    pub warning: Option<String>,
}

#[cfg(any(test, feature = "search-perf"))]
impl Coverage {
    #[cfg(test)]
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
            (!extension.is_empty()).then(|| name_text::folded(extension))
        });
    }

    #[cfg(test)]
    fn matches<'a>(&self, entry: impl Into<RowRef<'a>>) -> bool {
        let entry = entry.into();
        self.matches_metadata(entry.kind(), entry.attributes(), entry.name())
    }

    #[cfg(not(test))]
    fn matches(&self, entry: &Entry) -> bool {
        self.matches_metadata(entry.kind, entry.metadata.attributes, &entry.name)
    }

    fn matches_metadata(&self, kind: EntryKind, attributes: u32, name: &std::ffi::OsStr) -> bool {
        self.kind.is_none_or(|required| required == kind)
            && attributes & self.required_attributes == self.required_attributes
            && self
                .extension
                .as_ref()
                .is_none_or(|ext| name_text::extension(kind, name).as_deref() == Some(ext.as_str()))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spec {
    pub target: Target,
    pub filter: Filter,
}

#[derive(Clone)]
struct Request {
    key: RequestKey,
    query_generation: u64,
    query: String,
    options: Options,
    spec: Spec,
    #[cfg(test)]
    listing_root: Option<PathBuf>,
    source: Source,
    cancelled: Arc<AtomicBool>,
}

impl Request {
    fn root(&self) -> Option<&Path> {
        match &self.source {
            Source::Indexed { root, .. } => Some(root),
            #[cfg(test)]
            Source::Listing(_) => self.listing_root.as_deref(),
            #[cfg(test)]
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

pub(crate) fn prepare_nested(root: PathBuf, options: ListingOptions) {
    if mft_access_available() {
        mft::prepare_indexed(root, options);
    }
}

pub(crate) fn prepare_saved_volume(root: &Path, options: ListingOptions) {
    if root.is_absolute() && root.parent().is_none() {
        prepare_nested(root.to_path_buf(), options);
    }
}

#[derive(Clone)]
enum Source {
    Indexed {
        root: PathBuf,
        options: ListingOptions,
        nested: bool,
    },
    #[cfg(test)]
    Listing(Arc<[Entry]>),
    #[cfg(test)]
    Tree {
        root: PathBuf,
        options: ListingOptions,
    },
}

#[derive(Clone, Copy)]
enum Lane {
    #[cfg(test)]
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
    #[cfg(test)]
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
            #[cfg(test)]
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
        for lane in [
            #[cfg(test)]
            Lane::Listing,
            Lane::Classify,
            Lane::Local,
            Lane::Remote,
        ] {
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
    #[cfg(test)]
    catalogue::subscribe(send.clone());
    for lane in [
        #[cfg(test)]
        Lane::Listing,
        Lane::Local,
        Lane::Remote,
    ] {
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
                #[cfg(test)]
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
        let lane = browser::route(&root, self.system_drive).into();
        self.enqueue(
            Request {
                key,
                query_generation,
                query,
                options: Options::default(),
                spec: Spec::default(),
                #[cfg(test)]
                listing_root: None,
                source: Source::Tree {
                    root,
                    options: ListingOptions::default(),
                },
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            lane,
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
        listing_options: ListingOptions,
    ) {
        let lane = browser::route(&root, self.system_drive).into();
        spec.filter.normalize();
        self.enqueue(
            Request {
                key,
                query_generation,
                query,
                options,
                spec,
                #[cfg(test)]
                listing_root: None,
                source: Source::Indexed {
                    root,
                    options: listing_options,
                    nested: recursive,
                },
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
        #[cfg(test)]
        let outcome = if !matches!(request.source, Source::Indexed { .. }) {
            let mut report = Reporter {
                progress: &mut |processed| {
                    let _ = sender.try_send(Event::Progress {
                        key: request.key,
                        query_generation: request.query_generation,
                        processed,
                    });
                },
                batch: &mut |_| {},
                last_batch: None,
            };
            execute_legacy(&request, matches!(lane, Lane::Remote), false, &mut report)
        } else {
            execute_indexed(&request)
        };
        #[cfg(not(test))]
        let outcome = {
            if !request.cancelled.load(Ordering::Relaxed) {
                let _ = sender.try_send(Event::Progress {
                    key: request.key,
                    query_generation: request.query_generation,
                    processed: 0,
                });
            }
            #[cfg(feature = "ui-test-visuals")]
            if crate::loading_test::pause_search(&request.query) {
                thread::sleep(crate::loading_test::DELAY);
            }
            execute_indexed(&request)
        };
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
}

fn completion(request: &Request, outcome: Outcome) -> Finished {
    Finished {
        key: request.key,
        query_generation: request.query_generation,
        entries: outcome.entries.into(),
        coverage: outcome.coverage,
        invalid_pattern: outcome.invalid_pattern,
    }
}

#[cfg(test)]
struct Reporter<'a> {
    progress: &'a mut dyn FnMut(usize),
    batch: &'a mut dyn FnMut(Outcome),
    last_batch: Option<Instant>,
}

#[cfg(test)]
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

fn blocked_search(message: &str) -> Outcome {
    Outcome {
        coverage: Coverage {
            warning: Some(message.into()),
            ..Coverage::default()
        },
        ..Outcome::default()
    }
}

fn execute_indexed(request: &Request) -> Option<Outcome> {
    let cancelled = || request.cancelled.load(Ordering::Relaxed);
    if cancelled() {
        return None;
    }
    let query = request.normalized_query();
    if query.is_empty() && request.spec.filter.is_empty() {
        return Some(Outcome::default());
    }
    if let Err(error) = MatchPlan::new(&query, request.options) {
        let message = error.to_string();
        return Some(Outcome {
            invalid_pattern: Some(
                message
                    .lines()
                    .last()
                    .unwrap_or(&message)
                    .trim_start_matches("error: ")
                    .into(),
            ),
            ..Outcome::default()
        });
    }
    let (root, options, nested) = match &request.source {
        Source::Indexed {
            root,
            options,
            nested,
        } => (root, options, nested),
        #[cfg(test)]
        _ => return None,
    };
    if !mft::supports_scope(root) {
        return Some(blocked_search(
            "名前・パス検索はローカルの固定 NTFS ドライブで利用できます。",
        ));
    }
    if !mft_access_available() {
        return Some(blocked_search(
            "名前・パス検索には管理者権限が必要です。検索設定で許可してください。",
        ));
    }

    #[cfg(feature = "search-perf")]
    let started = Instant::now();
    let outcome = mft::indexed_search(
        root,
        *options,
        mft::SearchRequest {
            text: &query,
            options: request.options,
            spec: &request.spec,
            nested: *nested,
        },
        &cancelled,
    );
    if cancelled() {
        return None;
    }
    let results = match outcome {
        Ok(results) => results,
        Err(error) => return Some(blocked_search(mft_failure_message(error))),
    };
    #[cfg(feature = "search-perf")]
    if search_performance_trace() && perf_requested_query(&request.query) {
        let elapsed = started.elapsed().as_secs_f64() * 1_000.0;
        let count = results.entries.len();
        eprintln!("altove_perf search_mft_posting_final {elapsed:.3} {count}");
        eprintln!("altove_perf search_pipeline {elapsed:.3} 0.000 0.000 0.000 {count}");
    }
    Some(Outcome {
        entries: results.entries,
        coverage: mft_coverage(results.unverified, results.changed),
        ..Outcome::default()
    })
}

fn mft_failure_message(error: mft::SearchFailure) -> &'static str {
    if !mft_access_available() {
        return "MFT 検索との接続が切れました。検索設定で管理者権限を許可し直してください。";
    }
    match error {
        mft::SearchFailure::Scope => {
            "検索フォルダーへのアクセス、または実際の場所を確認できませんでした。"
        }
        mft::SearchFailure::Prepare(error) => match error {
            mft::PrepareError::Interrupted => "MFT 索引の準備が中断されました。",
            mft::PrepareError::Busy => "MFT 索引は別の処理で使用中です。",
            mft::PrepareError::Scope => "通常権限で検索ドライブのルートを開けませんでした。",
            mft::PrepareError::Volume => "MFT の読み取り用に NTFS ボリュームを開けませんでした。",
            mft::PrepareError::Watch => "検索ドライブの名前変更の監視を開始できませんでした。",
            mft::PrepareError::Journal => "検索ドライブの USN ジャーナルを読み取れませんでした。",
            mft::PrepareError::Layout => "NTFS の MFT からファイル名の一覧を取得できませんでした。",
            mft::PrepareError::Storage => {
                "MFT 索引をディスクに保存できませんでした。検索索引の保存上限と空き容量を確認してください。"
            }
            mft::PrepareError::Memory => {
                "MFT 索引を構築するためのメモリが不足しています。検索設定のメモリ上限を確認してください。"
            }
            mft::PrepareError::Transport => "MFT 索引の準備を検索ヘルパーに依頼できませんでした。",
        },
        mft::SearchFailure::Query => {
            "MFT 索引で検索しましたが、ファイルの変更などにより結果を照合できませんでした。時間をおいてもう一度検索してください。"
        }
    }
}

fn mft_coverage(unverified: usize, changed: bool) -> Coverage {
    let warning = match (unverified, changed) {
        (0, false) => None,
        (0, true) => {
            Some("索引の最新状態を確認できなかったため、照合できた結果を表示しています。".into())
        }
        (count, false) => Some(format!("検索候補のうち {count} 件を照合できませんでした。")),
        (count, true) => Some(format!(
            "索引の最新状態と検索候補のうち {count} 件を確認できませんでした。"
        )),
    };
    Coverage {
        warning,
        ..Coverage::default()
    }
}

// Keep the previous directory matcher as an oracle for rank comparisons.
#[cfg(test)]
fn execute_legacy(
    request: &Request,
    remote: bool,
    allow_live_preview: bool,
    report: &mut Reporter<'_>,
) -> Option<Outcome> {
    if request.cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let query = request.normalized_query();
    if query.is_empty() && request.spec.filter.is_empty() {
        return Some(Outcome::default());
    }
    let plan = match MatchPlan::new(&query, request.options) {
        Ok(plan) => plan,
        Err(error) => {
            return Some(Outcome {
                invalid_pattern: Some(error.to_string()),
                ..Outcome::default()
            });
        }
    };
    if !remote
        && request.options.regex
        && request.spec.target == Target::Path
        && matches!(request.source, Source::Tree { .. })
        && let Some(path) = path_query::AnchoredPath::parse(&query, !request.options.match_case)
    {
        return rank_tree(request, &plan, Some(&path), false, false, report);
    }
    match &request.source {
        Source::Listing(entries) => search_cached(
            request,
            plan,
            &query,
            CachedRows {
                entries: Rows::Listing(entries.clone()),
                coverage: Coverage::default(),
                metadata: None,
                delta: None,
                restored: false,
            },
            report,
        ),
        Source::Tree { .. } => rank_tree(request, &plan, None, !remote, allow_live_preview, report),
        Source::Indexed { .. } => execute_indexed(request),
    }
}

#[cfg(test)]
struct LiveSearchPreview {
    plan: MatchPlan,
    root: PathBuf,
    target: Target,
    filter: Filter,
    cancelled: Arc<AtomicBool>,
    found: AtomicBool,
    first: Mutex<Option<Entry>>,
}

#[cfg(test)]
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

#[cfg(test)]
struct CachedRows {
    entries: Rows,
    coverage: Coverage,
    metadata: Option<Arc<HashMap<PathBuf, EntryMetadata>>>,
    delta: Option<Arc<catalogue::RowDelta>>,
    restored: bool,
}

#[cfg(test)]
fn search_cached(
    request: &Request,
    plan: MatchPlan,
    query: &str,
    cached: CachedRows,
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
    let mut outcome = rank_names(
        request,
        &plan,
        query,
        &cached.entries,
        cached.delta.as_deref(),
        &mut report,
    )?;
    refresh(&mut outcome);
    outcome.coverage = cached.coverage;
    Some(outcome)
}

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(any(test, feature = "search-perf"))]
fn scan_tree(
    root: &Path,
    options: ListingOptions,
    cancelled: &AtomicBool,
    visit: impl FnMut(usize, Entry),
) -> Option<Coverage> {
    walk_tree(
        root,
        options,
        cancelled,
        #[cfg(test)]
        None,
        visit,
    )
}

#[cfg(any(test, feature = "search-perf"))]
fn walk_tree(
    root: &Path,
    options: ListingOptions,
    cancelled: &AtomicBool,
    #[cfg(test)] path: Option<&path_query::AnchoredPath>,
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
        #[cfg(test)]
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
        #[cfg(test)]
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
        #[cfg(test)]
        let (descend, visit_entry) = (
            path.is_none_or(|path| path.descend(depth)),
            path.is_none_or(|path| path.visit(depth)),
        );
        #[cfg(not(test))]
        let (descend, visit_entry) = (true, true);
        if descend && tree_folder(&entry) {
            match fs::read_dir(&entry.path) {
                Ok(directory) => directories.push(directory),
                Err(error) => issues.record(&error),
            }
        }
        if visit_entry {
            visit(order, entry);
            order += 1;
        }
    }
    Some(issues.finish())
}

#[cfg(any(test, feature = "search-perf", not(windows)))]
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

#[derive(Default)]
#[cfg(any(test, feature = "search-perf"))]
struct TreeReadIssues {
    denied: usize,
    failures: usize,
    first_failure: Option<String>,
}

#[cfg(any(test, feature = "search-perf"))]
impl TreeReadIssues {
    #[cfg(test)]
    fn merge(&mut self, other: Self) {
        self.denied += other.denied;
        self.failures += other.failures;
        if self.first_failure.is_none() {
            self.first_failure = other.first_failure;
        }
    }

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

#[cfg(any(test, feature = "search-perf"))]
fn read_error_label(error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::PermissionDenied {
        "アクセス権がありません".into()
    } else {
        error.to_string()
    }
}

#[cfg(test)]
fn rank_tree(
    request: &Request,
    plan: &MatchPlan,
    path: Option<&path_query::AnchoredPath>,
    local: bool,
    allow_preview: bool,
    report: &mut Reporter<'_>,
) -> Option<Outcome> {
    let Source::Tree { root, options } = &request.source else {
        return None;
    };
    if local
        && path.is_none()
        && catalogue::fixed_drive(root)
        && let Some(pool) = catalogue::directory_pool()
    {
        return live_tree::rank(request, plan, root, *options, pool, allow_preview, report);
    }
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
    let visit = |index, entry| {
        if wave.is_empty() {
            start = index;
        }
        wave.push(entry);
        if wave.len() == wave_size {
            let _ = flush(&wave, start, &mut top);
            wave.clear();
            wave_size = PARALLEL_THRESHOLD;
            if !top.is_empty() {
                report.batch(|| Outcome {
                    entries: top.ordered().into_iter().cloned().collect(),
                    ..Outcome::default()
                });
            }
        }
        (report.progress)(index + 1);
    };
    let coverage = walk_tree(root, *options, &request.cancelled, path, visit)?;
    if !wave.is_empty() {
        flush(&wave, start, &mut top)?;
    }
    Some(Outcome {
        entries: top.finish().collect(),
        coverage,
        ..Outcome::default()
    })
}

#[cfg(test)]
struct NameSearch<'a> {
    request: &'a Request,
    plan: &'a MatchPlan,
    entries: RowView<'a>,
    delta: Option<&'a catalogue::RowDelta>,
    pool: Option<&'a rayon::ThreadPool>,
}

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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
            Cow::Owned(name_text::folded(query))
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
                Cow::Owned(name_text::folded(term))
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

struct Ranked<T, Priority = Rank> {
    rank: Priority,
    value: T,
}

impl<T, Priority: Ord> PartialEq for Ranked<T, Priority> {
    fn eq(&self, other: &Self) -> bool {
        self.rank == other.rank
    }
}

impl<T, Priority: Ord> Eq for Ranked<T, Priority> {}

impl<T, Priority: Ord> PartialOrd for Ranked<T, Priority> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T, Priority: Ord> Ord for Ranked<T, Priority> {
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
            name_text::folded(query)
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

struct Top<T, Priority = Rank> {
    best: BinaryHeap<Reverse<Ranked<T, Priority>>>,
}

impl<T, Priority: Ord> Top<T, Priority> {
    fn new() -> Self {
        Self {
            best: BinaryHeap::with_capacity(RESULT_LIMIT + 1),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.best.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.best.is_empty()
    }

    fn insert(&mut self, rank: Priority, value: T) {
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

    #[cfg(test)]
    fn ordered(&self) -> Vec<&T> {
        let mut ranked: Vec<_> = self.best.iter().map(|Reverse(item)| item).collect();
        ranked.sort_unstable_by(|left, right| right.rank.cmp(&left.rank));
        ranked.into_iter().map(|item| &item.value).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_requests_report_unavailable_scope_for_direct_and_nested_search() {
        let (search, events) = start();
        let key = RequestKey {
            view: 6,
            generation: 1,
        };
        for (generation, target, nested) in [(1, Target::Name, false), (2, Target::Path, true)] {
            search.request_with_spec(
                key,
                generation,
                "Cargo.toml".into(),
                Options::default(),
                Spec {
                    target,
                    ..Spec::default()
                },
                PathBuf::from("."),
                nested,
                ListingOptions::default(),
            );
            let result = finished(&events);
            assert_eq!(result.query_generation, generation);
            assert!(result.entries.is_empty());
            assert!(result.coverage.warning.unwrap().contains("NTFS"));
        }
    }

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
    fn mft_posting_memory_has_a_minimum_and_perf_override() {
        for mib in [MIN_BOUNDED_INDEX_MEMORY_MIB, MIN_MFT_RESIDENT_TOTAL_MIB - 1] {
            assert_eq!(split_index_memory(mib, true, false).1, MFT_POSTING_MIN_MIB);
        }
        assert_eq!(
            split_index_memory(MIN_MFT_RESIDENT_TOTAL_MIB, true, false).1,
            113
        );
        let (directory, no_reservation) =
            split_index_memory(DEFAULT_INDEX_MEMORY_MIB, false, false);
        let (mft, unlimited) = split_index_memory(DEFAULT_INDEX_MEMORY_MIB, true, false);
        assert_eq!(no_reservation, 0);
        assert_eq!(unlimited, u32::MAX);
        assert_eq!(mft, directory);
        assert_eq!(mft.candidate_cache, usize::MAX);
        assert_eq!(mft.candidate_build, usize::MAX);
        assert_eq!(
            split_index_memory(MIN_BOUNDED_INDEX_MEMORY_MIB, true, true),
            (mft, unlimited)
        );
    }

    fn add(ranking: &mut Top<usize>, mode: &mut MatchMode<'_>, index: usize, name: &str) {
        let rank = mode.rank_in_order(RowOrder::base(index), name).unwrap();
        ranking.insert(rank, index);
    }

    fn perform(request: &Request, mut progress: impl FnMut(usize)) -> Option<Outcome> {
        execute_legacy(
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
        let root = std::env::temp_dir().join(format!("altove-local-tree-{}", std::process::id()));
        for branch in ["first", "second", "third", "fourth"] {
            let folder = root.join(branch).join("nested");
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("equal.txt"), b"fixture").unwrap();
        }
        for row in 0..=128 {
            fs::write(
                root.join("first").join(format!("equal-{row:03}.txt")),
                b"fixture",
            )
            .unwrap();
        }
        let options = ListingOptions::default();
        let mut request = Request {
            key: RequestKey {
                view: 0,
                generation: 0,
            },
            query_generation: 0,
            query: "equal".into(),
            options: Options::default(),
            spec: Spec::default(),
            listing_root: None,
            source: Source::Tree {
                root: root.clone(),
                options,
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let mut report = Reporter {
            progress: &mut |_| {},
            batch: &mut |_| {},
            last_batch: None,
        };
        for (target, query) in [(Target::Name, "equal"), (Target::Path, "nested equal")] {
            request.spec.target = target;
            request.query = query.into();
            let plan = MatchPlan::new(query, request.options).unwrap();
            let expected = rank_tree(&request, &plan, None, false, false, &mut report).unwrap();
            let actual =
                live_tree::rank(&request, &plan, &root, options, &pool, true, &mut report).unwrap();
            assert_eq!(actual.coverage, expected.coverage);
            assert_eq!(actual.entries, expected.entries);
        }

        let plan = MatchPlan::new("equal", request.options).unwrap();
        let mut report = Reporter {
            progress: &mut |_| request.cancelled.store(true, Ordering::Relaxed),
            batch: &mut |_| {},
            last_batch: None,
        };
        assert!(
            live_tree::rank(&request, &plan, &root, options, &pool, true, &mut report).is_none()
        );
        fs::remove_dir_all(root).unwrap();
    }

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
            let scan = rank_tree(&request, &plan, None, false, false, &mut reporter).unwrap();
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
                Event::Progress { .. } | Event::ScopeChanged(_) => continue,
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
            plan,
            "report",
            CachedRows {
                entries: Rows::Listing(entries.clone()),
                coverage: Coverage::default(),
                metadata: Some(Arc::new(HashMap::from([(path, metadata)]))),
                delta: None,
                restored: false,
            },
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

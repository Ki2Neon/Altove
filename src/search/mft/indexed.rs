//! The local NTFS posting service. A complete result requires an
//! ordinary-token namespace watch and a continuous volume journal.

use std::{
    cmp::Reverse,
    collections::BTreeMap,
    io,
    os::windows::{ffi::OsStrExt, io::OwnedHandle},
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::search::{
    Entry, Filter, ListingOptions, MatchPlan, Options, Rank, RowOrder, Target, Top, disk_index,
    journal,
    local_directory::{self, MftScope},
    preview_index, resident_watch,
};

use super::{
    PrepareError, SearchFailure, SearchRequest, SearchResults, broker,
    fence::{LeafFence, MAX_INDEX_DIRTY_FILES},
    indexed_path::{Branches, MAX_BRANCHES},
    indexed_query,
    layout::{LAYOUT_RANGES, LayoutName, RANGE_BUFFER_BYTES},
    native::{self, IndexedVolume},
    posting_runs::Runs,
    posting_store::{DeltaGeneration, Generation, Store},
    postings::{
        self, BUCKETS, DEFAULT_BLOCK_ROWS, EncodedBlock, Hashes, MAX_RECORD, PostingBuilder,
        PostingIndex, PostingRead,
    },
    protected,
    verification::{ExactMatch, RankedVerification, VerifiedName, verify_ranked_name},
};

const MIB: usize = 1 << 20;
const RECHECK_INTERVAL: Duration = Duration::from_secs(2);
const BUILD_POLL: Duration = Duration::from_millis(50);
const SEARCH_TIME: Duration = Duration::from_secs(60);
const NEARBY_RECORDS: u64 = 32;
const MAX_RANGE_WIDTH: u64 = 4095;
const MIN_PARALLEL_CANDIDATES: usize = 128;
const MAX_VERIFY_WORKERS: usize = 4;
const VERIFY_WORKER_BYTES: usize = RANGE_BUFFER_BYTES + 2 * MIB;
const VERIFY_CANCEL_POLL: Duration = Duration::from_millis(2);

static EPOCH: AtomicU64 = AtomicU64::new(0);
static PREPARATION: Mutex<Preparation> = Mutex::new(Preparation {
    running: false,
    last: None,
});
static STATE: Mutex<Option<Snapshot>> = Mutex::new(None);
static USER_TOKEN: LazyLock<Option<OwnedHandle>> = LazyLock::new(|| broker::audit_token().ok());

struct Preparation {
    running: bool,
    last: Option<(PathBuf, Instant, Result<(), PrepareError>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrepareStatus {
    Pending,
    Ready,
    Failed(PrepareError),
}

impl Preparation {
    fn status(&self, root: &Path) -> Option<PrepareStatus> {
        if self.running {
            return Some(PrepareStatus::Pending);
        }
        let (volume, finished, outcome) = self.last.as_ref()?;
        if volume != root || finished.elapsed() >= RECHECK_INTERVAL {
            return None;
        }
        match *outcome {
            Ok(()) => Some(PrepareStatus::Ready),
            Err(PrepareError::Busy) => None,
            Err(error) => Some(PrepareStatus::Failed(error)),
        }
    }
}

pub(super) fn memory_mib() -> u32 {
    crate::search::mft_posting_budget_mib()
}

pub(super) fn clear() {
    EPOCH.fetch_add(1, Ordering::AcqRel);
    if let Ok(mut state) = STATE.try_lock() {
        *state = None;
    }
    if let Ok(mut preparation) = PREPARATION.lock() {
        preparation.last = None;
    }
}

pub(in crate::search) fn clear_index() -> Result<(), String> {
    clear();
    if native::is_elevated() {
        return clear_storage().map_err(|error| error.to_string());
    }
    if !broker::available() {
        return Err("MFT 索引を消去するにはアクセス許可が必要".into());
    }
    broker::clear_index().map_err(|error| error.to_string())
}

pub(super) fn clear_storage() -> io::Result<()> {
    let mut state = STATE.try_lock().map_err(|_| io::ErrorKind::WouldBlock)?;
    let disk = state.take().and_then(Snapshot::detach_disk);
    let (store, _protected_directory) = if let Some(disk) = disk {
        disk
    } else {
        let directory = protected::Directory::open().ok_or(io::ErrorKind::PermissionDenied)?;
        let store = Store::open(
            directory.path(),
            u64::from(crate::search::MAX_DISK_INDEX_GIB) << 30,
        )?;
        (store, directory)
    };
    store.clear()
}

pub(in crate::search) fn prepare_indexed(root: PathBuf, options: ListingOptions) {
    if let Some(root) = volume_root(&root) {
        start_prepare(&root, options);
    }
}

fn start_prepare(root: &Path, options: ListingOptions) -> PrepareStatus {
    let Ok(mut preparation) = PREPARATION.lock() else {
        return PrepareStatus::Failed(PrepareError::Busy);
    };
    if let Some(status) = preparation.status(root) {
        return status;
    }
    if !super::available() {
        return PrepareStatus::Failed(PrepareError::Transport);
    }
    if !native::supports_scope(root) {
        return PrepareStatus::Failed(PrepareError::Volume);
    }
    preparation.running = true;
    let epoch = EPOCH.load(Ordering::Acquire);
    let root = root.to_owned();
    let spawn = std::thread::Builder::new()
        .name("altove-mft-posting-build".into())
        .spawn(move || {
            struct Running {
                root: PathBuf,
                epoch: u64,
                outcome: Result<(), PrepareError>,
            }
            impl Drop for Running {
                fn drop(&mut self) {
                    if let Ok(mut preparation) = PREPARATION.lock() {
                        preparation.running = false;
                        if EPOCH.load(Ordering::Acquire) == self.epoch {
                            preparation.last = Some((
                                std::mem::take(&mut self.root),
                                Instant::now(),
                                self.outcome,
                            ));
                        }
                    }
                }
            }
            let mut running = Running {
                root,
                epoch,
                outcome: Err(PrepareError::Interrupted),
            };
            let root = &running.root;
            let started = Instant::now();
            let stop = || {
                started.elapsed() >= broker::INDEX_BUILD_TIME
                    || EPOCH.load(Ordering::Acquire) != epoch
            };
            running.outcome = if native::is_elevated() {
                USER_TOKEN
                    .as_ref()
                    .ok_or(PrepareError::Scope)
                    .and_then(|token| {
                        let memory = broker::resident_budget_bytes(memory_mib()).unwrap_or(0);
                        prepare(
                            root,
                            Budget {
                                memory,
                                disk: disk_index::budget(),
                            },
                            &[],
                            &stop,
                            token,
                        )
                    })
            } else {
                let stamp = resident_watch::register(root)
                    .and_then(|checkpoint| serde_json::to_vec(&checkpoint).ok())
                    .unwrap_or_default();
                broker::prepare_indexed(root, options, &stamp, &stop)
            };
            if crate::search::search_performance_trace() {
                eprintln!(
                    "altove_perf search_mft_postings_prepare {} {:.3}",
                    if running.outcome.is_ok() {
                        "ready"
                    } else {
                        "unavailable"
                    },
                    started.elapsed().as_secs_f64() * 1_000.0
                );
            }
        });
    if spawn.is_err() {
        preparation.running = false;
        PrepareStatus::Failed(PrepareError::Busy)
    } else {
        PrepareStatus::Pending
    }
}

pub(in crate::search) fn indexed_search(
    root: &Path,
    listing: ListingOptions,
    request: SearchRequest<'_>,
    stop: &dyn Fn() -> bool,
) -> Result<SearchResults, SearchFailure> {
    let root = if native::is_elevated() {
        let token = USER_TOKEN.as_ref().ok_or(SearchFailure::Scope)?;
        broker::with_impersonation(token, || local_directory::mft_search_scope_path(root))
            .ok()
            .flatten()
    } else {
        local_directory::mft_search_scope_path(root)
    }
    .ok_or(SearchFailure::Scope)?;
    let volume = volume_root(&root).ok_or(SearchFailure::Scope)?;
    let query = Query {
        text: request.text,
        options: request.options,
        filter: &request.spec.filter,
        path: request.spec.target == Target::Path,
        nested: request.nested,
    };
    let attempt = || {
        let result = indexed(&root, listing, query, Instant::now() + SEARCH_TIME, stop)?;
        if result.changed && !stop() {
            start_prepare(&volume, listing);
        }
        Some(result)
    };
    if let Some(entries) = attempt() {
        return Ok(entries);
    }
    // Constructing a cold volume has a separate budget. A newer keystroke
    // cancels this wait but leaves the reusable build running.
    let build_wait = Instant::now() + 2 * broker::INDEX_BUILD_TIME;
    loop {
        if stop() || Instant::now() >= build_wait {
            return Err(SearchFailure::Prepare(PrepareError::Interrupted));
        }
        match start_prepare(&volume, listing) {
            PrepareStatus::Ready => break,
            PrepareStatus::Failed(error) => return Err(SearchFailure::Prepare(error)),
            PrepareStatus::Pending => std::thread::sleep(BUILD_POLL),
        }
    }
    attempt().ok_or(SearchFailure::Query)
}

#[derive(Clone, Copy)]
pub(super) struct Query<'a> {
    pub(super) text: &'a str,
    pub(super) options: Options,
    pub(super) filter: &'a Filter,
    pub(super) path: bool,
    pub(super) nested: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Budget {
    pub(super) memory: usize,
    pub(super) disk: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct CandidateResults {
    pub(super) hits: Vec<ExactMatch>,
    pub(super) unverified: usize,
    pub(super) changed: bool,
}

impl CandidateResults {
    fn hydrate(self, mut read_entry: impl FnMut(&ExactMatch) -> Option<Entry>) -> SearchResults {
        let mut unverified = self.unverified;
        let entries = self
            .hits
            .iter()
            .filter_map(|hit| {
                let entry = read_entry(hit);
                if entry.is_none() {
                    unverified = unverified.saturating_add(1);
                }
                entry
            })
            .collect();
        SearchResults {
            entries,
            unverified,
            changed: self.changed,
        }
    }
}

fn indexed(
    root: &Path,
    options: ListingOptions,
    spec: Query<'_>,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
) -> Option<SearchResults> {
    let stop = || stop() || Instant::now() >= deadline;
    if stop() {
        return None;
    }
    let read_entries = |hits: CandidateResults, identity: MftScope| {
        if stop() || local_directory::mft_scope_binding(root)? != identity {
            return None;
        }
        let result = hits.hydrate(|hit| {
            preview_index::verify_mft_identified(
                root,
                &hit.relative,
                options,
                &stop,
                Some((hit.parent_ref, hit.file_ref)),
            )
        });
        (!stop() && local_directory::mft_scope_binding(root) == Some(identity)).then_some(result)
    };
    if native::is_elevated() {
        let token = USER_TOKEN.as_ref()?;
        let scope = broker::with_impersonation(token, || local_directory::mft_scope_binding(root))
            .ok()??;
        query(
            root,
            options,
            spec,
            Budget {
                memory: broker::resident_budget_bytes(memory_mib())?,
                disk: disk_index::budget(),
            },
            &stop,
            token,
        )
        .and_then(|hits| {
            broker::with_impersonation(token, || read_entries(hits, scope))
                .ok()
                .flatten()
        })
    } else {
        let scope = local_directory::mft_scope_binding(root)?;
        broker::indexed_candidate(root, options, spec, deadline, &stop)
            .and_then(|hits| read_entries(hits, scope))
    }
}

struct DiskIndex {
    generation: Generation,
    delta: Option<DeltaGeneration>,
    store: Store,
    directory: protected::Directory,
}

enum BaseIndex {
    Memory(PostingIndex),
    Disk(Box<DiskIndex>),
}

impl BaseIndex {
    fn count(&self, bucket: u8) -> u64 {
        match self {
            Self::Memory(index) => index.count(bucket),
            Self::Disk(index) => index.generation.count(bucket).saturating_add(
                index
                    .delta
                    .as_ref()
                    .map_or(0, |delta| delta.generation().count(bucket)),
            ),
        }
    }

    fn visit(
        &self,
        hashes: Hashes,
        allowed: Option<&[(u64, u8)]>,
        stop: &dyn Fn() -> bool,
        mut visit: impl FnMut(&[u64]) -> io::Result<bool>,
    ) -> io::Result<bool> {
        match self {
            Self::Memory(index) => visit_postings(index, hashes, allowed, stop, visit),
            Self::Disk(index) => {
                let Some(delta) = &index.delta else {
                    return visit_postings(&index.generation, hashes, allowed, stop, visit);
                };
                let masks = delta.masked_records();
                let mut filtered = Vec::new();
                let complete = visit_postings(&index.generation, hashes, allowed, stop, |slots| {
                    filtered.clear();
                    filtered.extend(
                        slots
                            .iter()
                            .copied()
                            .filter(|slot| masks.binary_search(slot).is_err()),
                    );
                    if filtered.is_empty() {
                        Ok(true)
                    } else {
                        visit(&filtered)
                    }
                })?;
                if !complete {
                    return Ok(false);
                }
                visit_postings(delta.generation(), hashes, allowed, stop, visit)
            }
        }
    }
}

fn visit_postings(
    source: &impl PostingRead,
    hashes: Hashes,
    allowed: Option<&[(u64, u8)]>,
    stop: &dyn Fn() -> bool,
    visit: impl FnMut(&[u64]) -> io::Result<bool>,
) -> io::Result<bool> {
    if let Some(allowed) = allowed {
        postings::visit_allowed(source, hashes, allowed, stop, visit)
    } else if hashes.iter().next().is_some() {
        postings::visit_candidates(source, hashes, stop, visit)
    } else {
        postings::visit_all(source, stop, visit)
    }
}

struct Snapshot {
    root: PathBuf,
    scope: MftScope,
    watch: LeafFence,
    cursor: journal::Position,
    ignored_parent: Option<u64>,
    base: BaseIndex,
    memory: usize,
    disk_quota: u64,
}

type ActiveDisk = (Store, protected::Directory);

impl Snapshot {
    fn stable(&self, stop: &dyn Fn() -> bool) -> Option<journal::Position> {
        quiet_cursor(
            &self.root,
            &self.watch,
            self.cursor,
            self.ignored_parent,
            stop,
        )
    }

    fn detach_disk(self) -> Option<ActiveDisk> {
        match self.base {
            BaseIndex::Memory(_) => None,
            BaseIndex::Disk(index) => {
                let DiskIndex {
                    store, directory, ..
                } = *index;
                Some((store, directory))
            }
        }
    }

    fn replay(&mut self, stamp: &[u8], stop: &dyn Fn() -> bool, token: &OwnedHandle) -> Option<()> {
        // Arm the replacement first. The old watch accounts for every ordinary
        // name change through the new cursor, while the new one catches races
        // during the repair and provides an independent publication barrier.
        let replacement = watch(&self.root, self.scope, self.ignored_parent, token)?;
        let at = journal::position(&self.root)?;
        let observed = self.watch.parents()?;
        let changes = index_changes(&self.root, self.cursor, at, self.ignored_parent, stop)?;
        let masked = match &self.base {
            BaseIndex::Disk(index) => index.delta.as_ref().map(|delta| delta.masked_records()),
            BaseIndex::Memory(_) => None,
        };
        let slots = dirty_slots(
            changes.iter().map(|change| change.file),
            &observed.files,
            masked.unwrap_or_default(),
        )?;
        let volume = IndexedVolume::open(&self.root, &self.scope)?;
        let refreshed = current_hashes(&volume, &slots, stop)?;
        let at = quiet_cursor(&self.root, &replacement, at, self.ignored_parent, stop)?;
        match &mut self.base {
            BaseIndex::Memory(index) => {
                let changes = refreshed.into_iter().collect::<Vec<_>>();
                *index = index.replace_records(&changes, self.memory).ok()?;
            }
            BaseIndex::Disk(index) => {
                let key = scope_key(self.scope);
                if !refreshed.is_empty() {
                    index
                        .save_edits(&key, &refreshed, self.memory / 4, at, stamp)
                        .ok()?;
                }
            }
        }
        self.cursor = at;
        self.watch = replacement;
        Some(())
    }

    fn refresh(&mut self, stamp: &[u8], stop: &dyn Fn() -> bool, token: &OwnedHandle) -> bool {
        for _ in 0..3 {
            if let Some(cursor) = self.stable(stop) {
                self.cursor = cursor;
                return true;
            }
            if stop() || self.watch.observed_change() {
                break;
            }
            if self.replay(stamp, stop, token).is_some() {
                return true;
            }
        }
        false
    }
}

fn dirty_slots(
    journal_files: impl Iterator<Item = u64>,
    watched_files: &[u64],
    existing_masks: &[u64],
) -> Option<Vec<u64>> {
    // NTFS can combine journal reasons for an open file. The independently
    // observed IDs still need to be refreshed when a journal reason is absent.
    let mut slots = journal_files
        .chain(watched_files.iter().copied())
        .map(|file| file & MAX_RECORD)
        .chain(existing_masks.iter().copied())
        .collect::<Vec<_>>();
    slots.sort_unstable();
    slots.dedup();
    (slots.len() <= MAX_INDEX_DIRTY_FILES).then_some(slots)
}

impl DiskIndex {
    fn save_edits(
        &mut self,
        key: &[u8],
        edits: &BTreeMap<u64, Hashes>,
        budget: usize,
        at: journal::Position,
        stamp: &[u8],
    ) -> io::Result<()> {
        let changed = edits.keys().copied().collect::<Vec<_>>();
        let base = self.generation.id();
        let head = self
            .delta
            .as_ref()
            .map_or(base, |delta| delta.generation().id());
        let mut writer = self.store.begin_delta(key, base, head, &changed, budget)?;
        let mut records = Vec::with_capacity(DEFAULT_BLOCK_ROWS);
        for bucket in 0..BUCKETS {
            let bucket = bucket as u8;
            for (&record, &present) in edits {
                if present.contains(bucket) {
                    records.push(record);
                    if records.len() == DEFAULT_BLOCK_ROWS {
                        writer.append(bucket, &EncodedBlock::encode(&records)?)?;
                        records.clear();
                    }
                }
            }
            if !records.is_empty() {
                writer.append(bucket, &EncodedBlock::encode(&records)?)?;
                records.clear();
            }
        }
        let (id, usn) = at.parts();
        writer.commit(id, usn, stamp)?;
        self.delta = Some(
            self.store
                .open_delta(key, base, budget)?
                .ok_or(io::ErrorKind::InvalidData)?,
        );
        Ok(())
    }
}

pub(super) fn prepare(
    root: &Path,
    budget: Budget,
    stamp: &[u8],
    stop: &dyn Fn() -> bool,
    token: &OwnedHandle,
) -> Result<(), super::PrepareError> {
    use super::PrepareError;

    let Budget {
        memory,
        disk: disk_quota,
    } = budget;
    if stop() {
        return Err(PrepareError::Interrupted);
    }
    if memory < 8 * MIB {
        return Err(PrepareError::Memory);
    }
    let root = volume_root(root).ok_or(PrepareError::Scope)?;
    let scope = broker::with_impersonation(token, || local_directory::mft_scope_binding(&root))
        .ok()
        .flatten()
        .ok_or(PrepareError::Scope)?;
    let mut state = STATE.try_lock().map_err(|_| PrepareError::Busy)?;
    if let Some(active) = state.as_mut()
        && active.root == root
        && active.scope == scope
        && active.disk_quota == disk_quota
        && active.memory == memory
    {
        if active.refresh(stamp, stop, token) || !active.watch.observed_change() {
            return if stop() {
                Err(PrepareError::Interrupted)
            } else {
                Ok(())
            };
        }
    }
    if stop() {
        return Err(PrepareError::Interrupted);
    }
    let disk = state
        .take()
        .filter(|previous| previous.disk_quota == disk_quota)
        .and_then(Snapshot::detach_disk);
    *state = Some(build(root, scope, disk, budget, stamp, stop, token)?);
    Ok(())
}

fn prepare_io_error(error: io::Error) -> super::PrepareError {
    use super::PrepareError;

    match error.kind() {
        io::ErrorKind::Interrupted => PrepareError::Interrupted,
        io::ErrorKind::OutOfMemory => PrepareError::Memory,
        _ => PrepareError::Storage,
    }
}

fn build(
    root: PathBuf,
    scope: MftScope,
    open_disk: Option<ActiveDisk>,
    budget: Budget,
    stamp: &[u8],
    stop: &dyn Fn() -> bool,
    token: &OwnedHandle,
) -> Result<Snapshot, super::PrepareError> {
    use super::PrepareError;

    let Budget {
        memory,
        disk: disk_quota,
    } = budget;
    let disk = open_disk.or_else(|| {
        if disk_quota == 0 {
            return None;
        }
        let directory = protected::Directory::open()?;
        let store = Store::open(directory.path(), disk_quota).ok()?;
        Some((store, directory))
    });
    let ignored_parent = disk.as_ref().and_then(|(_, directory)| {
        let (volume, id) = local_directory::mft_scope_identity(directory.path())?;
        (volume == scope.identity.0).then_some(id)
    });
    let volume = IndexedVolume::open(&root, &scope).ok_or(PrepareError::Volume)?;
    let watcher = watch(&root, scope, ignored_parent, token).ok_or(PrepareError::Watch)?;
    let at = journal::position(&root).ok_or(PrepareError::Journal)?;
    let key = scope_key(scope);
    let scan = |push: &mut dyn FnMut(u64, Hashes) -> io::Result<()>| {
        let mut push_error = None;
        let complete = volume.scan(&[], stop, |row| {
            match push(
                row.file_ref & MAX_RECORD,
                Hashes::from_utf16le(row.name_bytes()),
            ) {
                Ok(()) => true,
                Err(error) => {
                    push_error = Some(prepare_io_error(error));
                    false
                }
            }
        });
        if stop() {
            Err(PrepareError::Interrupted)
        } else if complete {
            Ok(())
        } else {
            Err(push_error.unwrap_or(PrepareError::Layout))
        }
    };
    let (base, cursor) = if let Some((store, directory)) = disk {
        if let Some((generation, delta, saved)) = restore(&store, &key, memory / 4, stamp)
            && let Some(cursor) = quiet_cursor(&root, &watcher, saved, ignored_parent, stop)
        {
            if crate::search::search_performance_trace() {
                eprintln!("altove_perf search_mft_postings_reopen");
            }
            return Ok(Snapshot {
                root,
                scope,
                watch: watcher,
                cursor,
                ignored_parent,
                base: BaseIndex::Disk(Box::new(DiskIndex {
                    generation,
                    delta,
                    store,
                    directory,
                })),
                memory,
                disk_quota,
            });
        }
        let mut writer = store.begin(&key, memory / 4).map_err(prepare_io_error)?;
        let mut runs = Runs::new(directory.path(), memory / 2, writer.remaining_bytes())
            .map_err(prepare_io_error)?;
        scan(&mut |record, hashes| runs.push(record, hashes))?;
        if !runs
            .finish(DEFAULT_BLOCK_ROWS, stop, |bucket, block| {
                writer.append(bucket, block)
            })
            .map_err(prepare_io_error)?
        {
            return Err(PrepareError::Interrupted);
        }
        let stable = quiet_cursor(&root, &watcher, at, ignored_parent, stop);
        // A busy capture can serve individually verified rows for this run.
        // Only a quiet capture gets a stamp that permits a future restore.
        let (cursor, stamp) = capture_checkpoint(stable, at, stamp);
        if stop() {
            return Err(PrepareError::Interrupted);
        }
        let (id, next) = cursor.parts();
        writer.commit(id, next, stamp).map_err(prepare_io_error)?;
        let generation = store
            .open_generation(&key, memory / 4)
            .map_err(prepare_io_error)?
            .ok_or(PrepareError::Storage)?;
        if generation.usn() != (id, next) {
            return Err(PrepareError::Storage);
        }
        (
            BaseIndex::Disk(Box::new(DiskIndex {
                generation,
                delta: None,
                store,
                directory,
            })),
            cursor,
        )
    } else {
        let mut builder = PostingBuilder::new(memory / 2);
        scan(&mut |record, hashes| builder.push(record, hashes))?;
        let index = builder
            .finish_with_budget(DEFAULT_BLOCK_ROWS, memory)
            .map_err(prepare_io_error)?;
        let cursor = quiet_cursor(&root, &watcher, at, ignored_parent, stop).unwrap_or(at);
        (BaseIndex::Memory(index), cursor)
    };
    let mut prepared = Snapshot {
        root,
        scope,
        watch: watcher,
        cursor,
        ignored_parent,
        base,
        memory,
        disk_quota,
    };
    prepared.refresh(stamp, stop, token);
    if stop() {
        Err(PrepareError::Interrupted)
    } else {
        Ok(prepared)
    }
}

fn capture_checkpoint(
    stable: Option<journal::Position>,
    opening: journal::Position,
    stamp: &[u8],
) -> (journal::Position, &[u8]) {
    match stable {
        Some(checked) => (checked, stamp),
        None => (opening, &[]),
    }
}

fn restore(
    store: &Store,
    key: &[u8],
    budget: usize,
    stamp: &[u8],
) -> Option<(Generation, Option<DeltaGeneration>, journal::Position)> {
    // A journal cursor alone cannot prove namespace continuity when the app
    // was closed. Require the same ordinary watch's unchanged checkpoint.
    if stamp.is_empty() || serde_json::from_slice::<resident_watch::Checkpoint>(stamp).is_err() {
        return None;
    }
    let base = store.open_generation(key, budget).ok()??;
    let delta = store.open_delta(key, base.id(), budget).ok()?;
    let head = delta.as_ref().map_or(&base, |delta| delta.generation());
    if head.stamp() != stamp {
        return None;
    }
    let (journal, next) = head.usn();
    Some((base, delta, journal::Position::from_parts(journal, next)))
}

fn current_hashes(
    volume: &IndexedVolume,
    slots: &[u64],
    stop: &dyn Fn() -> bool,
) -> Option<BTreeMap<u64, Hashes>> {
    let mut refreshed = slots
        .iter()
        .copied()
        .map(|id| (id, Hashes::default()))
        .collect::<BTreeMap<_, _>>();
    let ranges = layout_ranges(slots);
    for group in ranges.chunks(LAYOUT_RANGES) {
        if !volume.scan(group, stop, |row| {
            if let Some(hashes) = refreshed.get_mut(&(row.file_ref & MAX_RECORD)) {
                hashes.extend(Hashes::from_utf16le(row.name_bytes()));
            }
            !stop()
        }) {
            return None;
        }
    }
    Some(refreshed)
}

pub(super) fn query(
    root: &Path,
    options: ListingOptions,
    spec: Query<'_>,
    budget: Budget,
    stop: &dyn Fn() -> bool,
    token: &OwnedHandle,
) -> Option<CandidateResults> {
    let started = Instant::now();
    let mut state = STATE.try_lock().ok()?;
    let active = state.as_mut()?;
    if stop()
        || volume_root(root).as_ref() != Some(&active.root)
        || budget.disk != active.disk_quota
        || budget.memory != active.memory
    {
        return None;
    }
    let scope =
        broker::with_impersonation(token, || local_directory::mft_scope_binding(root)).ok()??;
    if scope.identity.0 != active.scope.identity.0
        || scope.volume_device != active.scope.volume_device
    {
        return None;
    }
    let before = active.stable(stop);
    if let Some(before) = before {
        active.cursor = before;
    }
    if stop() {
        return None;
    }
    let volume = IndexedVolume::open(root, &scope)?;
    let plan = MatchPlan::new(spec.text, spec.options).ok()?;
    let mut hashes = indexed_query::required(spec.text, spec.options, spec.path);
    let extension = spec
        .filter
        .extension
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(Hashes::from_text);
    let mut path_seed = None;
    if spec.path && spec.nested {
        if let Some(extension) = extension {
            // A required extension occurs in the item's own name, even if
            // the query text occurs in an ancestor component.
            hashes = extension;
        } else if let Some(bucket) = hashes
            .iter()
            .min_by_key(|&bucket| active.base.count(bucket))
        {
            if active.base.count(bucket) <= MAX_BRANCHES as u64 {
                hashes = Hashes::single(bucket);
                path_seed = Some(bucket);
            } else {
                hashes = Hashes::default();
            }
        }
    } else if let Some(extension) = extension {
        hashes.extend(extension);
    }
    let mode = VerificationMode {
        query: spec,
        path_seed,
    };
    let mut ranking = Ranking::new(root, options, scope.identity, &plan, stop, token, mode);
    let allowed = if spec.nested {
        None
    } else {
        Some(
            broker::with_impersonation(token, || {
                direct_slots(root, scope, budget.memory / 4, stop)
            })
            .ok()??,
        )
    };
    let mut visited = 0;
    let mut candidate_read = Duration::ZERO;
    let query_ok = active
        .base
        .visit(hashes, allowed.as_deref(), stop, |candidates| {
            visited += candidates.len();
            let begin = Instant::now();
            let complete = ranking
                .verify_candidates(&volume, scope, candidates, &plan, budget.memory)
                .is_some();
            candidate_read += begin.elapsed();
            Ok(complete)
        })
        .ok()?;
    if !query_ok {
        return None;
    }
    ranking.add_branches()?;
    let hits = ranking.top.finish().collect::<Vec<_>>();
    let after = active.stable(stop);
    if let Some(after) = after {
        active.cursor = after;
    }
    let final_scope =
        broker::with_impersonation(token, || local_directory::mft_scope_binding(root)).ok()??;
    if final_scope != scope || stop() {
        return None;
    }
    if crate::search::search_performance_trace() {
        eprintln!(
            "altove_perf search_mft_postings_complete {} {visited} {:.3} {:.3}",
            hits.len(),
            candidate_read.as_secs_f64() * 1_000.0,
            started.elapsed().as_secs_f64() * 1_000.0
        );
    }
    Some(CandidateResults {
        hits,
        unverified: ranking.unverified,
        changed: before.is_none() || after.is_none(),
    })
}

fn direct_slots(
    root: &Path,
    scope: MftScope,
    memory: usize,
    stop: &dyn Fn() -> bool,
) -> Option<Vec<(u64, u8)>> {
    type Slot = (u64, u8);
    let mut listing = local_directory::read_mft_candidate_identified(root).ok()?;
    if listing.mft_candidate_directory_identity() != Some(scope.identity) {
        return None;
    }
    let mut records = Vec::<Slot>::new();
    for item in std::iter::from_fn(|| listing.next_identified()) {
        if stop() || records.len() >= memory / size_of::<Slot>() {
            return None;
        }
        let (entry, id) = item.ok()?;
        let hash = Hashes::from_units(entry.name.encode_wide()).iter().next()?;
        records.try_reserve(1).ok()?;
        records.push((id? & MAX_RECORD, hash));
    }
    records.sort_unstable();
    records.dedup_by_key(|(id, _)| *id);
    Some(records)
}

type MftTop = Top<ExactMatch, (Rank, Reverse<Vec<usize>>)>;

struct VerifiedShard {
    top: MftTop,
    branches: Branches,
    unverified: usize,
}

#[derive(Clone, Copy)]
struct VerificationMode<'a> {
    query: Query<'a>,
    path_seed: Option<u8>,
}

struct Ranking<'a> {
    root: &'a Path,
    options: ListingOptions,
    identity: (u64, u64),
    matcher: crate::search::MatchMode<'a>,
    stop: &'a dyn Fn() -> bool,
    token: &'a OwnedHandle,
    mode: VerificationMode<'a>,
    branches: Branches,
    top: MftTop,
    unverified: usize,
}

impl<'a> Ranking<'a> {
    fn new(
        root: &'a Path,
        options: ListingOptions,
        identity: (u64, u64),
        plan: &'a MatchPlan,
        stop: &'a dyn Fn() -> bool,
        token: &'a OwnedHandle,
        mode: VerificationMode<'a>,
    ) -> Self {
        Self {
            root,
            options,
            identity,
            matcher: plan.matcher(),
            stop,
            token,
            mode,
            branches: Branches::default(),
            top: Top::new(),
            unverified: 0,
        }
    }

    fn verify_candidates(
        &mut self,
        volume: &IndexedVolume,
        scope: MftScope,
        candidates: &[u64],
        plan: &MatchPlan,
        memory: usize,
    ) -> Option<()> {
        let lanes = verification_width(candidates.len(), memory);
        let pool = if lanes > 1 {
            crate::search::search_pool(crate::search::PARALLEL_THRESHOLD)
        } else {
            None
        };
        let Some(pool) = pool else {
            return self.verify(volume, candidates);
        };
        let width = lanes.min(pool.current_num_threads());
        let chunks = candidates.chunks(candidates.len().div_ceil(width));
        let jobs = chunks.len();
        let (send, receive) = flume::bounded(jobs);
        let cancelled = AtomicBool::new(false);
        let root = self.root;
        let options = self.options;
        let token = self.token;
        let mode = self.mode;
        pool.in_place_scope(|workers| {
            for candidates in chunks {
                let send = send.clone();
                let cancelled = &cancelled;
                workers.spawn(move |_| {
                    let stop = || cancelled.load(Ordering::Relaxed);
                    let shard = (|| {
                        if stop() {
                            return None;
                        }
                        // NTFS stores the range cursor on the file object. Each
                        // shard opens independently and impersonates only for
                        // ordinary-token checks on this same thread.
                        let volume = IndexedVolume::open(root, &scope)?;
                        let mut ranking =
                            Ranking::new(root, options, scope.identity, plan, &stop, token, mode);
                        ranking.verify(&volume, candidates)?;
                        Some(VerifiedShard {
                            top: ranking.top,
                            branches: ranking.branches,
                            unverified: ranking.unverified,
                        })
                    })();
                    let _ = send.send(shard);
                });
            }
            drop(send);
            let result = (|| {
                for _ in 0..jobs {
                    let shard = wait_shard(&receive, self.stop)?;
                    self.mark_unverified(shard.unverified);
                    let unverified = self.branches.merge(shard.branches);
                    self.mark_unverified(unverified);
                    for Reverse(row) in shard.top.best {
                        self.retain(row.rank, row.value);
                    }
                }
                Some(())
            })();
            if result.is_none() {
                cancelled.store(true, Ordering::Relaxed);
            }
            result
        })
    }

    fn verify(&mut self, volume: &IndexedVolume, candidates: &[u64]) -> Option<()> {
        let mut scratch = Vec::with_capacity(512);
        let mut names = Vec::with_capacity(256);
        let mut seen = vec![false; candidates.len()];
        let ranges = layout_ranges(candidates);
        for group in ranges.chunks(LAYOUT_RANGES) {
            let complete = volume.scan(group, self.stop, |row| {
                let Ok(position) = candidates.binary_search(&(row.file_ref & MAX_RECORD)) else {
                    return true;
                };
                seen[position] = true;
                self.verify_name(volume, row, &mut scratch, &mut names)
                    .is_some()
            });
            if !complete {
                return None;
            }
        }
        self.mark_unverified(seen.iter().filter(|&&present| !present).count());
        Some(())
    }

    fn verify_name(
        &mut self,
        volume: &IndexedVolume,
        row: LayoutName<'_>,
        scratch: &mut Vec<u16>,
        names: &mut Vec<u16>,
    ) -> Option<()> {
        if !self.mode.query.nested && row.parent_ref != self.identity.1 {
            return Some(());
        }
        if let Some(seed) = self.mode.path_seed {
            if !Hashes::from_utf16le(row.name_bytes()).contains(seed) {
                return Some(());
            }
        } else if !self.mode.query.path {
            names.clear();
            names.extend(
                row.name_bytes()
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
            );
            if self
                .matcher
                .score(&String::from_utf16_lossy(names))
                .is_none()
            {
                return Some(());
            }
        }
        let relative = match volume.relative_name(&row, scratch) {
            Some(Some(relative)) => relative,
            Some(None) => return Some(()),
            None => {
                self.mark_unverified(1);
                return Some(());
            }
        };
        let candidate = VerifiedName {
            relative,
            file_ref: row.file_ref,
            parent_ref: row.parent_ref,
            #[cfg(any(test, feature = "search-perf"))]
            attributes: row.attributes,
        };
        let verified = broker::with_impersonation(self.token, || {
            verify_ranked_name(
                self.root,
                self.identity.0,
                self.options,
                &candidate,
                self.stop,
            )
        })
        .ok()?;
        match verified {
            RankedVerification::Listed(entry, order) => {
                if self.mode.path_seed.is_some()
                    && crate::search::tree_folder(&entry)
                    && self
                        .branches
                        .add(&entry, candidate.file_ref, order.clone())
                        .is_none()
                {
                    self.mark_unverified(1);
                }
                self.record(entry, candidate.file_ref, candidate.parent_ref, &order);
            }
            RankedVerification::Excluded => {}
            RankedVerification::Unresolved => self.mark_unverified(1),
        }
        Some(())
    }

    fn add_branches(&mut self) -> Option<()> {
        let branches = std::mem::take(&mut self.branches);
        let unverified = broker::with_impersonation(self.token, || {
            branches.walk(
                self.identity.0,
                self.options,
                self.stop,
                |entry, file, parent, order| {
                    self.record(entry, file, parent, order);
                    Some(())
                },
            )
        })
        .ok()??;
        self.mark_unverified(unverified);
        Some(())
    }

    fn record(&mut self, entry: Entry, file_ref: u64, parent_ref: u64, order: &[usize]) {
        if !self.mode.query.filter.matches(&entry) {
            return;
        }
        let Ok(relative) = entry.path.strip_prefix(self.root) else {
            self.mark_unverified(1);
            return;
        };
        let target = if self.mode.query.path {
            crate::search::path_text(&entry.path, Some(self.root))
        } else {
            entry.name.to_string_lossy()
        };
        let Some(rank) = self.matcher.rank_in_order(RowOrder::base(0), &target) else {
            return;
        };
        self.retain(
            (rank, Reverse(order.to_vec())),
            ExactMatch {
                relative: relative.to_owned(),
                file_ref,
                parent_ref,
            },
        );
    }

    fn retain(&mut self, priority: (Rank, Reverse<Vec<usize>>), entry: ExactMatch) {
        if let Some(previous) = self
            .top
            .best
            .iter()
            .find(|row| row.0.value.relative == entry.relative)
        {
            let previous = &previous.0;
            if previous.rank != priority || previous.value != entry {
                self.mark_unverified(1);
            }
            return;
        }
        self.top.insert(priority, entry);
    }

    fn mark_unverified(&mut self, count: usize) {
        self.unverified = self.unverified.saturating_add(count);
    }
}

fn verification_width(rows: usize, memory: usize) -> usize {
    (rows / MIN_PARALLEL_CANDIDATES)
        .min(memory.saturating_sub(4 * MIB) / VERIFY_WORKER_BYTES)
        .min(MAX_VERIFY_WORKERS)
}

fn wait_shard(
    receive: &flume::Receiver<Option<VerifiedShard>>,
    stop: &dyn Fn() -> bool,
) -> Option<VerifiedShard> {
    while !stop() {
        match receive.recv_timeout(VERIFY_CANCEL_POLL) {
            Ok(shard) => return shard,
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => return None,
        }
    }
    None
}

fn watch(
    root: &Path,
    scope: MftScope,
    ignored_parent: Option<u64>,
    token: &OwnedHandle,
) -> Option<LeafFence> {
    let watcher =
        broker::with_impersonation(token, || LeafFence::start_ignoring(root, ignored_parent))
            .ok()??;
    (watcher.scope_identity() == scope.identity).then_some(watcher)
}

fn quiet_cursor(
    root: &Path,
    watcher: &LeafFence,
    from: journal::Position,
    ignored_parent: Option<u64>,
    stop: &dyn Fn() -> bool,
) -> Option<journal::Position> {
    if stop() || watcher.observed_change() {
        return None;
    }
    let at = journal::position(root)?;
    let changes = index_changes(root, from, at, ignored_parent, stop)?;
    let observed = watcher.parents()?;
    (changes.is_empty() && observed.generation == 0 && !stop()).then_some(at)
}

fn index_changes(
    root: &Path,
    from: journal::Position,
    at: journal::Position,
    ignored_parent: Option<u64>,
    stop: &dyn Fn() -> bool,
) -> Option<Vec<journal::NameChange>> {
    let mut changes = journal::index_name_changes(root, from, at, stop)?;
    changes.retain(|change| Some(change.parent) != ignored_parent);
    Some(changes)
}

fn slot_ranges(mut slots: &[u64]) -> impl Iterator<Item = &[u64]> {
    std::iter::from_fn(move || {
        let &first = slots.first()?;
        let mut end = 1;
        while end < slots.len()
            && slots[end] - slots[end - 1] <= NEARBY_RECORDS
            && slots[end] - first <= MAX_RANGE_WIDTH
        {
            end += 1;
        }
        let (group, rest) = slots.split_at(end);
        slots = rest;
        Some(group)
    })
}

fn layout_ranges(slots: &[u64]) -> Vec<(u64, u64)> {
    slot_ranges(slots)
        .filter_map(|group| Some((*group.first()?, *group.last()?)))
        .collect()
}

fn scope_key(scope: MftScope) -> Vec<u8> {
    scope
        .identity
        .0
        .to_le_bytes()
        .into_iter()
        .chain(scope.volume_device.into_iter().flat_map(u16::to_le_bytes))
        .collect()
}

fn volume_root(path: &Path) -> Option<PathBuf> {
    let drive = crate::browser::drive_letter(path)?;
    Some(PathBuf::from(format!("{}:\\", char::from(drive))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_build_keeps_opening_cursor_without_a_restore_stamp() {
        let opening = journal::Position::from_parts(7, 10);
        let settled = journal::Position::from_parts(7, 20);
        let (cursor, stamp) = capture_checkpoint(None, opening, b"stamp");
        assert_eq!(cursor.parts(), opening.parts());
        assert!(stamp.is_empty());
        let (cursor, stamp) = capture_checkpoint(Some(settled), opening, b"stamp");
        assert_eq!(cursor.parts(), settled.parts());
        assert_eq!(stamp, b"stamp");
    }

    #[test]
    fn indexed_hydration_keeps_verified_hits_when_one_moves() {
        use std::{
            fs,
            time::{SystemTime, UNIX_EPOCH},
        };

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                for name in ["moved.txt", "before.txt", "kept.txt"] {
                    let _ = fs::remove_file(self.0.join(name));
                }
                let _ = fs::remove_dir(&self.0);
            }
        }

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("altove-mft-hydrate-{}-{nonce}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        let root = fixture.0.canonicalize().unwrap();
        let parent_ref = local_directory::mft_scope_identity(&root).unwrap().1;
        let hit = |name: &str| {
            let path = root.join(name);
            fs::write(&path, b"content").unwrap();
            ExactMatch {
                relative: PathBuf::from(name),
                parent_ref,
                file_ref: local_directory::file_id(&path).unwrap(),
            }
        };
        let hits = vec![hit("before.txt"), hit("kept.txt")];
        fs::rename(root.join("before.txt"), root.join("moved.txt")).unwrap();
        let result = CandidateResults {
            hits,
            unverified: 3,
            changed: true,
        }
        .hydrate(|hit| {
            preview_index::verify_mft_identified(
                &root,
                &hit.relative,
                ListingOptions::default(),
                &|| false,
                Some((hit.parent_ref, hit.file_ref)),
            )
        });
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].path, root.join("kept.txt"));
        assert_eq!(result.unverified, 4);
        assert!(result.changed);
    }

    #[test]
    fn preparation_waits_for_the_requested_volume_and_expires_recent_failures() {
        let c = PathBuf::from(r"C:\");
        let d = Path::new(r"D:\");
        let mut state = Preparation {
            running: true,
            last: None,
        };
        assert_eq!(state.status(&c), Some(PrepareStatus::Pending));
        assert_eq!(state.status(d), Some(PrepareStatus::Pending));

        state.running = false;
        state.last = Some((c.clone(), Instant::now(), Ok(())));
        assert_eq!(state.status(&c), Some(PrepareStatus::Ready));
        assert_eq!(state.status(d), None);

        state.last = Some((c.clone(), Instant::now(), Err(PrepareError::Busy)));
        assert_eq!(state.status(&c), None);
        state.last = Some((c.clone(), Instant::now(), Err(PrepareError::Journal)));
        assert_eq!(
            state.status(&c),
            Some(PrepareStatus::Failed(PrepareError::Journal))
        );
        state.last = Some((
            c.clone(),
            Instant::now() - RECHECK_INTERVAL,
            Err(PrepareError::Journal),
        ));
        assert_eq!(state.status(&c), None);
    }

    #[test]
    fn indexed_replay_keeps_watch_only_slots_and_deduplicates_reused_ids() {
        let sequence = 1_u64 << 48;
        let slots = dirty_slots([1, sequence | 3].into_iter(), &[sequence | 1, 2], &[4]);
        assert_eq!(slots.as_deref(), Some([1, 2, 3, 4].as_slice()));
        let limit = MAX_INDEX_DIRTY_FILES as u64;
        assert!(dirty_slots(1..=limit, &[1], &[]).is_some());
        assert!(dirty_slots(1..=limit, &[limit + 1], &[]).is_none());
    }

    #[test]
    fn indexed_verifiers_respect_candidate_memory_and_worker_boundaries() {
        let workers = 2 * MIN_PARALLEL_CANDIDATES;
        let budget = 4 * MIB + 2 * VERIFY_WORKER_BYTES;
        assert_eq!(verification_width(workers - 1, budget), 1);
        assert_eq!(verification_width(workers, budget - 1), 1);
        assert_eq!(verification_width(workers, budget), 2);
        assert_eq!(
            verification_width(usize::MAX, usize::MAX),
            MAX_VERIFY_WORKERS
        );
    }

    #[test]
    fn indexed_ranges_skip_sparse_slots_and_preserve_u48_endpoints() {
        let ids = [1, 33, 40, 73, MAX_RECORD - 1, MAX_RECORD];
        assert_eq!(
            slot_ranges(&ids).collect::<Vec<_>>(),
            [&ids[..3], &ids[3..4], &ids[4..]]
        );
        assert_eq!(slot_ranges(&[]).count(), 0);
    }
}

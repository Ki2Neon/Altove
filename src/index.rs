mod storage;

use std::{
    collections::{BTreeMap, HashMap},
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};

use crate::browser::{Entry, EntryKind};
use storage::Store;

const SHARDS: usize = 64;
const DEBOUNCE: Duration = Duration::from_millis(200);
const CHECKPOINT_INTERVAL: Duration = Duration::from_millis(400);
const CHECKPOINT_ROWS: usize = 128;
const CHECKPOINT_CHANGES: usize = 16_384;
const COMMAND_CAPACITY: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanLane {
    Local = 0,
    Remote = 1,
}

impl ScanLane {
    const ALL: [Self; 2] = [Self::Local, Self::Remote];
}

#[cfg(windows)]
fn known_lane(path: &Path) -> Option<ScanLane> {
    use std::path::{Component, Prefix};

    match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                let system_drive = std::env::var_os("SystemDrive");
                (system_drive
                    .as_deref()
                    .and_then(|drive| crate::browser::drive_letter(Path::new(drive)))
                    == Some(drive))
                .then_some(ScanLane::Local)
            }
            _ => Some(ScanLane::Remote),
        },
        _ => Some(ScanLane::Remote),
    }
}

#[cfg(not(windows))]
fn known_lane(_: &Path) -> Option<ScanLane> {
    Some(ScanLane::Local)
}

fn classify(path: &Path) -> ScanLane {
    if crate::browser::drive_letter(path).is_some_and(crate::browser::requires_isolation) {
        ScanLane::Remote
    } else {
        ScanLane::Local
    }
}

pub enum Command {
    Add(PathBuf),
    Remove(PathBuf),
    Rescan(PathBuf),
    Changed(Vec<PathBuf>),
}

pub enum Event {
    Roots(Vec<RootView>),
    Error(String),
}

#[derive(Clone)]
pub struct RootView {
    pub path: PathBuf,
    pub state: RootState,
    pub snapshot: Arc<Snapshot>,
}

#[derive(Clone, Debug)]
pub enum RootState {
    Indexing,
    Ready,
    Incomplete(String),
    Unavailable(String),
}

#[derive(Clone)]
pub struct IndexService {
    commands: flume::Sender<Command>,
}

impl IndexService {
    pub fn try_send(&self, cmd: Command) -> Result<(), String> {
        self.commands.try_send(cmd).map_err(|error| match error {
            flume::TrySendError::Full(_) => "The index command queue is full. Try again.".into(),
            flume::TrySendError::Disconnected(_) => "The index worker has stopped.".into(),
        })
    }
}

pub fn start() -> (IndexService, flume::Receiver<Event>) {
    let directory = std::env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join("Altove"));
    start_in(directory)
}

fn start_in(directory: Option<PathBuf>) -> (IndexService, flume::Receiver<Event>) {
    let (commands, requests) = flume::bounded(COMMAND_CAPACITY);
    let (events, updates) = flume::bounded(8);
    let start_failure = events.clone();
    if let Err(error) = thread::Builder::new()
        .name("altove-index".into())
        .spawn(move || run(directory, requests, events))
    {
        let _ = start_failure.try_send(Event::Error(format!("Could not start the index: {error}")));
    }
    (IndexService { commands }, updates)
}

#[derive(Clone)]
pub struct Snapshot {
    root: PathBuf,
    shards: [Arc<HashMap<u64, Arc<Record>>>; SHARDS],
    count: usize,
    next_id: u64,
}

struct Record {
    parent: u64,
    name: OsString,
    lossy_name: Option<Box<str>>,
    kind: EntryKind,
}

impl Record {
    fn new(parent: u64, name: OsString, kind: EntryKind) -> Self {
        let lossy_name = name
            .to_str()
            .is_none()
            .then(|| name.to_string_lossy().into_owned().into_boxed_str());
        Self {
            parent,
            name,
            lossy_name,
            kind,
        }
    }

    fn search_name(&self) -> &str {
        self.lossy_name
            .as_deref()
            .or_else(|| self.name.to_str())
            .expect("non-Unicode names have a display representation")
    }
}

impl Snapshot {
    fn empty(root: PathBuf) -> Self {
        let empty = Arc::new(HashMap::new());
        Self {
            root,
            shards: std::array::from_fn(|_| empty.clone()),
            count: 0,
            next_id: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn candidates(&self) -> impl Iterator<Item = (u64, &str)> {
        self.records()
            .map(|(id, record)| (id, record.search_name()))
    }

    pub fn entry(&self, id: u64) -> Option<Entry> {
        let record = self.record(id)?;
        let mut names = vec![record.name.as_os_str()];
        let mut parent = record.parent;
        while parent != 0 {
            if names.len() >= self.count {
                return None;
            }
            let ancestor = self.record(parent)?;
            names.push(ancestor.name.as_os_str());
            parent = ancestor.parent;
        }
        let mut path = self.root.clone();
        path.extend(names.into_iter().rev());
        Some(Entry {
            path,
            name: record.name.clone(),
            kind: record.kind,
        })
    }

    fn records(&self) -> impl Iterator<Item = (u64, &Record)> {
        self.shards
            .iter()
            .flat_map(|shard| shard.iter().map(|(&id, record)| (id, record.as_ref())))
    }

    fn record(&self, id: u64) -> Option<&Record> {
        self.shared_record(id).map(Arc::as_ref)
    }

    fn shared_record(&self, id: u64) -> Option<&Arc<Record>> {
        self.shards[id as usize % SHARDS].get(&id)
    }

    fn insert(&mut self, id: u64, record: Record) {
        self.insert_shared(id, Arc::new(record));
    }

    fn insert_shared(&mut self, id: u64, record: Arc<Record>) {
        self.next_id = self.next_id.max(id.saturating_add(1));
        let shard = Arc::make_mut(&mut self.shards[id as usize % SHARDS]);
        if shard.insert(id, record).is_none() {
            self.count += 1;
        }
    }

    fn remove(&mut self, id: u64) {
        let shard = Arc::make_mut(&mut self.shards[id as usize % SHARDS]);
        if shard.remove(&id).is_some() {
            self.count -= 1;
        }
    }
}

struct Root {
    path: PathBuf,
    lane: Option<ScanLane>,
    revision: u64,
    baseline: Arc<Snapshot>,
    view: RootView,
    pending: Option<Instant>,
}

impl Root {
    fn new(path: PathBuf, revision: u64, baseline: Arc<Snapshot>) -> Self {
        Self {
            lane: known_lane(&path),
            view: RootView {
                path: path.clone(),
                state: RootState::Indexing,
                snapshot: Arc::new(Snapshot::empty(path.clone())),
            },
            path,
            revision,
            baseline,
            pending: Some(Instant::now()),
        }
    }

    fn schedule(&mut self, at: Instant) {
        self.pending = Some(self.pending.map_or(at, |pending| pending.min(at)));
    }
}

struct ScanJob {
    root: u64,
    previous: Arc<Snapshot>,
    published: Arc<Snapshot>,
    canceled: Arc<AtomicBool>,
}

struct Scanned {
    root: u64,
    lane: ScanLane,
    complete: bool,
    result: Option<Result<Changes, String>>,
}

struct Changes {
    snapshot: Snapshot,
    baseline: Option<Snapshot>,
    upserts: Vec<u64>,
    deletes: Vec<u64>,
    skipped_directories: usize,
}

fn scan(
    job: &ScanJob,
    interval: Duration,
    mut publish: impl FnMut(Changes) -> bool,
) -> Option<Result<Changes, String>> {
    let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
    for (id, record) in job.previous.records() {
        if job.canceled.load(Ordering::Relaxed) {
            return None;
        }
        children.entry(record.parent).or_default().push(id);
    }

    let mut changes = Changes {
        snapshot: job.published.as_ref().clone(),
        baseline: None,
        upserts: Vec::new(),
        deletes: Vec::new(),
        skipped_directories: 0,
    };
    changes.snapshot.next_id = job.previous.next_id;
    let mut unverified = Vec::new();
    let mut verified_since_checkpoint = 0;
    let mut last_checkpoint = Instant::now();
    let mut pending = vec![(0, job.previous.root.clone())];
    while let Some((parent, directory)) = pending.pop() {
        if job.canceled.load(Ordering::Relaxed) {
            return None;
        }
        let mut old_names: HashMap<&OsStr, u64> = children
            .get(&parent)
            .into_iter()
            .flatten()
            .filter_map(|&id| {
                job.previous
                    .record(id)
                    .map(|record| (record.name.as_os_str(), id))
            })
            .collect();

        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if parent == 0 => return Some(Err(error.to_string())),
            Err(_) => {
                changes.skipped_directories += 1;
                for id in old_names.into_values() {
                    for unconfirmed in subtree(id, &children) {
                        changes.snapshot.remove(unconfirmed);
                        unverified.push(unconfirmed);
                    }
                }
                continue;
            }
        };
        let mut complete = true;
        for entry in entries {
            if job.canceled.load(Ordering::Relaxed) {
                return None;
            }
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let Ok((kind, descend)) = entry_kind(&entry) else {
                complete = false;
                continue;
            };
            let name = entry.file_name();
            let id = old_names
                .remove(name.as_os_str())
                .unwrap_or(changes.snapshot.next_id);
            if let Some(record) = job
                .previous
                .shared_record(id)
                .filter(|record| record.kind == kind)
            {
                if changes.snapshot.record(id).is_none() {
                    changes.snapshot.insert_shared(id, record.clone());
                    verified_since_checkpoint += 1;
                }
            } else {
                changes.snapshot.insert(id, Record::new(parent, name, kind));
                changes.upserts.push(id);
                verified_since_checkpoint += 1;
            }
            if descend {
                pending.push((id, entry.path()));
            } else if let Some(child_ids) = children.get(&id) {
                for child in child_ids {
                    for removed in subtree(*child, &children) {
                        changes.snapshot.remove(removed);
                        changes.deletes.push(removed);
                    }
                }
            }
            if changes.upserts.len() >= CHECKPOINT_CHANGES
                || (verified_since_checkpoint >= CHECKPOINT_ROWS
                    && last_checkpoint.elapsed() >= interval)
            {
                let checkpoint = Changes {
                    snapshot: changes.snapshot.clone(),
                    baseline: None,
                    upserts: std::mem::take(&mut changes.upserts),
                    deletes: std::mem::take(&mut changes.deletes),
                    skipped_directories: changes.skipped_directories,
                };
                if !publish(checkpoint) {
                    return None;
                }
                verified_since_checkpoint = 0;
                last_checkpoint = Instant::now();
            }
        }
        if !complete {
            changes.skipped_directories += 1;
        }
        for id in old_names.into_values() {
            let ids = subtree(id, &children);
            if complete {
                for removed in ids {
                    changes.snapshot.remove(removed);
                    changes.deletes.push(removed);
                }
            } else {
                for unconfirmed in ids {
                    changes.snapshot.remove(unconfirmed);
                    unverified.push(unconfirmed);
                }
            }
        }
    }
    if !unverified.is_empty() {
        let mut baseline = changes.snapshot.clone();
        for id in unverified {
            if let Some(record) = job.previous.shared_record(id) {
                baseline.insert_shared(id, record.clone());
            }
        }
        changes.baseline = Some(baseline);
    }
    Some(Ok(changes))
}

fn subtree(root: u64, children: &HashMap<u64, Vec<u64>>) -> impl Iterator<Item = u64> + '_ {
    let mut pending = vec![root];
    std::iter::from_fn(move || {
        let id = pending.pop()?;
        if let Some(descendants) = children.get(&id) {
            pending.extend(descendants);
        }
        Some(id)
    })
}

fn entry_kind(entry: &fs::DirEntry) -> std::io::Result<(EntryKind, bool)> {
    let file_type = entry.file_type()?;
    if file_type.is_dir() {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;

            const REPARSE_POINT: u32 = 0x400;
            let attributes = entry.metadata()?.file_attributes();
            return Ok((EntryKind::Directory, attributes & REPARSE_POINT == 0));
        }
        #[cfg(not(windows))]
        return Ok((EntryKind::Directory, true));
    }
    if file_type.is_file() {
        Ok((EntryKind::File, false))
    } else {
        Ok((EntryKind::Other, false))
    }
}

enum Wake {
    Command(Result<Command, flume::RecvError>),
    Scan(Result<Box<Scanned>, flume::RecvError>),
    Watch(Result<notify::Result<notify::Event>, flume::RecvError>),
    Classified(Result<(u64, ScanLane), flume::RecvError>),
}

struct Worker {
    roots: BTreeMap<u64, Root>,
    directory: Option<PathBuf>,
    store: Option<Store>,
    next_root: u64,
    watcher: Option<RecommendedWatcher>,
    watching: BTreeMap<PathBuf, RecursiveMode>,
    active: [Option<(u64, Arc<AtomicBool>)>; 2],
    classifying: bool,
    events: flume::Sender<Event>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        for (_, canceled) in self.active.iter().flatten() {
            canceled.store(true, Ordering::Relaxed);
        }
    }
}

fn scanner(
    lane: ScanLane,
    scan_results: flume::Sender<Box<Scanned>>,
) -> std::io::Result<flume::Sender<ScanJob>> {
    let (jobs, scan_requests) = flume::bounded::<ScanJob>(1);
    thread::Builder::new()
        .name(match lane {
            ScanLane::Local => "altove-index-local".into(),
            ScanLane::Remote => "altove-index-remote".into(),
        })
        .spawn(move || {
            while let Ok(job) = scan_requests.recv() {
                let result = scan(&job, CHECKPOINT_INTERVAL, |changes| {
                    scan_results
                        .send(Box::new(Scanned {
                            root: job.root,
                            lane,
                            complete: false,
                            result: Some(Ok(changes)),
                        }))
                        .is_ok()
                });
                if scan_results
                    .send(Box::new(Scanned {
                        root: job.root,
                        lane,
                        complete: true,
                        result,
                    }))
                    .is_err()
                {
                    return;
                }
            }
        })?;
    Ok(jobs)
}

fn run(
    directory: Option<PathBuf>,
    requests: flume::Receiver<Command>,
    events: flume::Sender<Event>,
) {
    let (scan_results, scanned) = flume::bounded(2);
    let jobs = match scanner(ScanLane::Local, scan_results.clone())
        .and_then(|local| scanner(ScanLane::Remote, scan_results).map(|remote| [local, remote]))
    {
        Ok(jobs) => jobs,
        Err(error) => {
            let _ = events.send(Event::Error(format!(
                "Could not start an index scanner: {error}"
            )));
            return;
        }
    };
    let (classify_job, classifications) = flume::bounded::<(u64, PathBuf)>(1);
    let (classified_result, classified) = flume::bounded(1);
    if let Err(error) = thread::Builder::new()
        .name("altove-index-classify".into())
        .spawn(move || {
            while let Ok((id, path)) = classifications.recv() {
                if classified_result.send((id, classify(&path))).is_err() {
                    return;
                }
            }
        })
    {
        let _ = events.send(Event::Error(format!(
            "Could not start index drive detection: {error}"
        )));
        return;
    }

    let (watch_events, changes) = flume::bounded(32);
    let watch_overflow = Arc::new(AtomicBool::new(false));
    let overflow = watch_overflow.clone();
    let watcher = notify::recommended_watcher(move |event| {
        if watch_events.try_send(event).is_err() {
            overflow.store(true, Ordering::Release);
        }
    });
    let mut worker = Worker {
        roots: BTreeMap::new(),
        directory,
        store: None,
        next_root: 1,
        watcher: watcher.ok(),
        watching: BTreeMap::new(),
        active: [None, None],
        classifying: false,
        events,
    };
    worker.load();
    worker.sync_watches();
    if !worker.publish() {
        return;
    }
    loop {
        if watch_overflow.swap(false, Ordering::AcqRel) {
            worker.schedule_changed(&[], DEBOUNCE);
        }
        if let Ok(command) = requests.try_recv() {
            worker.handle(command);
            if !worker.publish() {
                return;
            }
        }
        if !worker.start_classification(&classify_job) {
            return;
        }
        if !worker.start_scan(&jobs) {
            return;
        }

        let mut selector = flume::Selector::new()
            .recv(&requests, Wake::Command)
            .recv(&scanned, Wake::Scan)
            .recv(&classified, Wake::Classified);
        if worker.watcher.is_some() {
            selector = selector.recv(&changes, Wake::Watch);
        }
        let wake = match worker.wait_duration() {
            Some(wait) => match selector.wait_timeout(wait) {
                Ok(wake) => wake,
                Err(_) => continue,
            },
            None => selector.wait(),
        };
        match wake {
            Wake::Command(Ok(command)) => {
                worker.handle(command);
                if !worker.publish() {
                    return;
                }
            }
            Wake::Scan(Ok(result)) => {
                worker.finish_scan(*result);
                if !worker.publish() {
                    return;
                }
            }
            Wake::Watch(Ok(event)) => worker.notify(event),
            Wake::Classified(Ok((id, lane))) => {
                worker.classifying = false;
                if let Some(root) = worker.roots.get_mut(&id) {
                    root.lane = Some(lane);
                }
            }
            Wake::Command(Err(_))
            | Wake::Scan(Err(_))
            | Wake::Watch(Err(_))
            | Wake::Classified(Err(_)) => return,
        }
    }
}

impl Worker {
    fn load(&mut self) {
        self.store = None;
        let opened = self.directory.as_deref().map_or_else(
            || Err(io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is unset").into()),
            Store::open_in,
        );
        match opened {
            Ok((store, roots, recovery)) => {
                self.next_root = self
                    .next_root
                    .max(roots.keys().next_back().map_or(1, |id| id + 1));
                self.roots = roots;
                self.store = Some(store);
                if let Some(message) = recovery {
                    self.error(message);
                }
            }
            Err(error) => {
                for root in self.roots.values_mut() {
                    root.pending = None;
                    root.view.state =
                        RootState::Unavailable("Index storage is unavailable.".into());
                }
                self.error(format!("Index storage is unavailable: {error}"));
            }
        }
    }

    fn error(&self, message: String) {
        let _ = self.events.send(Event::Error(message));
    }

    fn publish(&self) -> bool {
        let roots = self.roots.values().map(|root| root.view.clone()).collect();
        self.events.send(Event::Roots(roots)).is_ok()
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Add(path) => self.add(path),
            Command::Remove(path) => self.remove(&path),
            Command::Rescan(path) => {
                if self.store.is_none() {
                    self.load();
                }
                if let Some(root) = self.roots.values_mut().find(|root| root.path == path) {
                    root.schedule(Instant::now());
                }
                self.sync_watches();
            }
            Command::Changed(paths) => {
                if !paths.is_empty() {
                    self.schedule_changed(&paths, DEBOUNCE);
                }
            }
        }
    }

    fn add(&mut self, path: PathBuf) {
        if !path.is_absolute() {
            self.error("Select an absolute folder path to index.".into());
            return;
        }
        if self.store.is_none() {
            self.load();
        }
        if self.roots.values().any(|root| root.path == path) {
            return;
        }
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let id = self.next_root;
        self.next_root += 1;
        if let Err(error) = store.add(id, &path) {
            self.storage_error(error);
            return;
        }
        self.roots.insert(
            id,
            Root::new(path.clone(), 0, Arc::new(Snapshot::empty(path))),
        );
        self.sync_watches();
    }

    fn remove(&mut self, path: &Path) {
        let Some((&id, _)) = self.roots.iter().find(|(_, root)| root.path == path) else {
            return;
        };
        let Some(store) = self.store.as_ref() else {
            self.error("The index cannot remove roots while storage is unavailable.".into());
            return;
        };
        if let Err(error) = store.remove(id) {
            self.storage_error(error);
            return;
        }
        self.roots.remove(&id);
        if let Some((_, canceled)) = self
            .active
            .iter()
            .flatten()
            .find(|(active, _)| *active == id)
        {
            canceled.store(true, Ordering::Relaxed);
        }
        self.sync_watches();
    }

    fn storage_error(&mut self, error: storage::Error) {
        self.error(format!("Could not save the index: {error}"));
        for (_, canceled) in self.active.iter().flatten() {
            canceled.store(true, Ordering::Relaxed);
        }
        // A failed commit can have reached durable storage. Open it again and use
        // the committed revision as the baseline rather than replaying the write.
        self.load();
        self.sync_watches();
    }

    fn sync_watches(&mut self) {
        let Some(watcher) = self.watcher.as_mut() else {
            return;
        };
        let mut wanted = BTreeMap::new();
        for root in self
            .roots
            .values()
            .filter(|root| root.lane == Some(ScanLane::Local))
        {
            wanted.insert(root.path.clone(), RecursiveMode::Recursive);
            if let Some(parent) = root.path.parent() {
                wanted
                    .entry(parent.to_owned())
                    .or_insert(RecursiveMode::NonRecursive);
            }
        }
        self.watching.retain(|path, mode| {
            if wanted.get(path) == Some(mode) {
                true
            } else {
                let _ = watcher.unwatch(path);
                false
            }
        });
        for (path, mode) in wanted {
            if !self.watching.contains_key(&path) && watcher.watch(&path, mode).is_ok() {
                self.watching.insert(path, mode);
            }
        }
    }

    fn notify(&mut self, result: notify::Result<notify::Event>) {
        match result {
            Ok(event) if event.need_rescan() => self.schedule_changed(&[], DEBOUNCE),
            Ok(event) if !matches!(event.kind, EventKind::Access(_)) => {
                if matches!(
                    event.kind,
                    EventKind::Create(_)
                        | EventKind::Remove(_)
                        | EventKind::Modify(ModifyKind::Name(_))
                ) {
                    // Parent watches detect when a watched directory is replaced or renamed.
                    self.reset_watches(|watched| {
                        event.paths.iter().any(|path| same_location(path, watched))
                    });
                }
                self.schedule_changed(&event.paths, DEBOUNCE);
            }
            Ok(_) => {}
            Err(error) => {
                // The native watch can be lost when its directory is removed.
                // Re-register affected watches before the next traversal.
                self.reset_watches(|path| {
                    error.paths.is_empty()
                        || error
                            .paths
                            .iter()
                            .any(|candidate| paths_overlap(candidate, path))
                });
                self.schedule_changed(&error.paths, DEBOUNCE);
            }
        }
    }

    fn reset_watches(&mut self, affected: impl Fn(&Path) -> bool) {
        let Some(watcher) = self.watcher.as_mut() else {
            return;
        };
        self.watching.retain(|path, _| {
            if affected(path) {
                let _ = watcher.unwatch(path);
                false
            } else {
                true
            }
        });
    }

    fn schedule_changed(&mut self, paths: &[PathBuf], debounce: Duration) {
        let due = Instant::now() + debounce;
        for root in self.roots.values_mut() {
            if paths.is_empty() || paths.iter().any(|path| paths_overlap(path, &root.path)) {
                root.schedule(due);
            }
        }
    }

    fn wait_duration(&self) -> Option<Duration> {
        self.store.as_ref()?;
        self.roots
            .values()
            .filter(|root| {
                root.lane
                    .is_some_and(|lane| self.active[lane as usize].is_none())
            })
            .filter_map(|root| root.pending)
            .min()
            .map(|due| due.saturating_duration_since(Instant::now()))
    }

    fn start_classification(&mut self, jobs: &flume::Sender<(u64, PathBuf)>) -> bool {
        if self.classifying || self.store.is_none() {
            return true;
        }
        let Some((&id, root)) = self.roots.iter().find(|(_, root)| root.lane.is_none()) else {
            return true;
        };
        if jobs.try_send((id, root.path.clone())).is_err() {
            self.error("Index drive detection has stopped.".into());
            return false;
        }
        self.classifying = true;
        true
    }

    fn start_scan(&mut self, jobs: &[flume::Sender<ScanJob>; 2]) -> bool {
        ScanLane::ALL
            .into_iter()
            .all(|lane| self.start_lane(lane, &jobs[lane as usize]))
    }

    fn start_lane(&mut self, lane: ScanLane, jobs: &flume::Sender<ScanJob>) -> bool {
        if self.active[lane as usize].is_some() || self.store.is_none() {
            return true;
        }
        let Some(id) = self
            .roots
            .iter()
            .filter(|(_, root)| root.lane == Some(lane))
            .filter_map(|(&id, root)| root.pending.map(|pending| (pending, id)))
            .min()
            .filter(|(pending, _)| *pending <= Instant::now())
            .map(|(_, id)| id)
        else {
            return true;
        };
        if lane == ScanLane::Local {
            self.sync_watches();
        }
        let root = self
            .roots
            .get_mut(&id)
            .expect("selected root is registered");
        root.pending = None;
        root.view.state = RootState::Indexing;
        let canceled = Arc::new(AtomicBool::new(false));
        let job = ScanJob {
            root: id,
            previous: root.baseline.clone(),
            published: root.view.snapshot.clone(),
            canceled: canceled.clone(),
        };
        if jobs.try_send(job).is_err() {
            self.error("The index scanner has stopped.".into());
            return false;
        }
        self.active[lane as usize] = Some((id, canceled));
        self.publish()
    }

    fn finish_scan(&mut self, scanned: Scanned) {
        let active = &mut self.active[scanned.lane as usize];
        let canceled = active
            .as_ref()
            .is_none_or(|(id, canceled)| *id != scanned.root || canceled.load(Ordering::Relaxed));
        if scanned.complete {
            *active = None;
        }
        if canceled {
            return;
        }
        let Some(root) = self.roots.get_mut(&scanned.root) else {
            return;
        };
        let Some(result) = scanned.result else {
            return;
        };
        let changes = match result {
            Ok(changes) => changes,
            Err(error) => {
                root.view.state = RootState::Unavailable(error);
                root.view.snapshot = Arc::new(Snapshot::empty(root.path.clone()));
                return;
            }
        };
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let revision = root.revision.saturating_add(1);
        if let Err(error) = store.apply(scanned.root, revision, &changes) {
            self.storage_error(error);
            return;
        }
        root.revision = revision;
        let snapshot = Arc::new(changes.snapshot);
        if scanned.complete {
            root.baseline = changes.baseline.map_or_else(|| snapshot.clone(), Arc::new);
        }
        root.view.snapshot = snapshot;
        root.view.state = if !scanned.complete {
            RootState::Indexing
        } else if changes.skipped_directories != 0 {
            RootState::Incomplete(format!(
                "{} folders could not be fully read.",
                changes.skipped_directories
            ))
        } else if !self.watching.contains_key(&root.path) {
            RootState::Incomplete(
                "Automatic refresh is unavailable. Rescan this root to update it.".into(),
            )
        } else {
            RootState::Ready
        };
    }
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    if left.starts_with(right) || right.starts_with(left) {
        return true;
    }
    #[cfg(windows)]
    {
        let left = PathBuf::from(left.to_string_lossy().to_lowercase());
        let right = PathBuf::from(right.to_string_lossy().to_lowercase());
        left.starts_with(&right) || right.starts_with(&left)
    }
    #[cfg(not(windows))]
    false
}

fn same_location(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    #[cfg(windows)]
    {
        let left = PathBuf::from(left.to_string_lossy().to_lowercase());
        let right = PathBuf::from(right.to_string_lossy().to_lowercase());
        left == right
    }
    #[cfg(not(windows))]
    false
}

#[cfg(test)]
mod tests {
    use std::{io, sync::atomic::AtomicU64};

    use super::*;

    pub(super) struct Fixture(PathBuf);

    impl Fixture {
        pub(super) fn new() -> io::Result<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "altove-index-test-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }

        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn walk(previous: Arc<Snapshot>) -> Changes {
        scan(
            &ScanJob {
                root: 1,
                published: previous.clone(),
                previous,
                canceled: Arc::new(AtomicBool::new(false)),
            },
            CHECKPOINT_INTERVAL,
            |_| true,
        )
        .expect("not canceled")
        .expect("root is readable")
    }

    #[test]
    fn rescans_preserve_entries_and_publish_only_actual_changes() -> io::Result<()> {
        let fixture = Fixture::new()?;
        let directory = fixture.path().join("日本語");
        fs::create_dir(&directory)?;
        fs::write(directory.join("keep.txt"), b"")?;
        fs::write(directory.join("remove.txt"), b"")?;
        let initial = Arc::new(walk(Arc::new(Snapshot::empty(fixture.path().into()))).snapshot);
        assert_eq!(initial.len(), 3);
        let (kept, _) = initial
            .candidates()
            .find(|(_, name)| *name == "keep.txt")
            .expect("the original candidate is indexed");
        assert_eq!(
            initial.entry(kept).unwrap().path,
            directory.join("keep.txt")
        );
        fs::remove_file(directory.join("remove.txt"))?;
        fs::write(directory.join("Added.txt"), b"")?;
        let changes = walk(initial.clone());
        assert_eq!(changes.upserts.len(), 1);
        assert_eq!(changes.deletes.len(), 1);
        assert_eq!(changes.snapshot.len(), 3);
        assert!(changes.snapshot.entry(kept).is_some());
        assert!(initial.entry(changes.deletes[0]).is_some());
        assert!(changes.snapshot.entry(changes.deletes[0]).is_none());
        assert!(
            changes
                .snapshot
                .candidates()
                .any(|(_, name)| name == "Added.txt")
        );
        Ok(())
    }

    #[test]
    fn canceled_scan_does_not_produce_a_snapshot() -> io::Result<()> {
        let fixture = Fixture::new()?;
        let job = ScanJob {
            root: 1,
            previous: Arc::new(Snapshot::empty(fixture.path().into())),
            published: Arc::new(Snapshot::empty(fixture.path().into())),
            canceled: Arc::new(AtomicBool::new(true)),
        };
        assert!(scan(&job, CHECKPOINT_INTERVAL, |_| true).is_none());
        Ok(())
    }

    #[test]
    fn restart_publishes_only_rows_seen_in_each_checkpoint() -> io::Result<()> {
        let fixture = Fixture::new()?;
        let stale = fixture.path().join("stale.txt");
        fs::write(&stale, b"")?;
        for row in 0..(CHECKPOINT_ROWS + 2) {
            fs::write(fixture.path().join(format!("{row}.txt")), b"")?;
        }
        let empty = Arc::new(Snapshot::empty(fixture.path().into()));
        let previous = Arc::new(walk(empty.clone()).snapshot);
        fs::remove_file(stale)?;
        let job = ScanJob {
            root: 1,
            previous,
            published: empty,
            canceled: Arc::new(AtomicBool::new(false)),
        };
        let mut observed = 0;
        let complete = scan(&job, Duration::ZERO, |checkpoint| {
            observed += 1;
            assert_eq!(checkpoint.snapshot.len(), CHECKPOINT_ROWS);
            assert!(
                checkpoint
                    .snapshot
                    .candidates()
                    .all(|(_, name)| name != "stale.txt")
            );
            true
        })
        .unwrap()
        .unwrap();
        assert_eq!(observed, 1);
        assert_eq!(complete.snapshot.len(), CHECKPOINT_ROWS + 2);
        assert_eq!(complete.deletes.len(), 1);
        Ok(())
    }

    #[test]
    fn an_unavailable_root_is_distinct_from_an_empty_listing() -> io::Result<()> {
        let fixture = Fixture::new()?;
        let job = ScanJob {
            root: 1,
            previous: Arc::new(Snapshot::empty(fixture.path().join("missing"))),
            published: Arc::new(Snapshot::empty(fixture.path().join("missing"))),
            canceled: Arc::new(AtomicBool::new(false)),
        };
        assert!(matches!(
            scan(&job, CHECKPOINT_INTERVAL, |_| true),
            Some(Err(_))
        ));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn index_service_publishes_notified_changes_and_reopens_the_saved_root() -> io::Result<()> {
        use crate::{browser::RequestKey, search};

        const TIMEOUT: Duration = Duration::from_secs(10);

        fn wait_for(events: &flume::Receiver<Event>, root: &Path, expected: &str) -> Arc<Snapshot> {
            let deadline = Instant::now() + TIMEOUT;
            loop {
                match events.recv_deadline(deadline).expect("index must publish") {
                    Event::Roots(roots) => {
                        for view in roots {
                            if view.path != root {
                                continue;
                            }
                            match view.state {
                                RootState::Ready
                                    if view.snapshot.len() == 1
                                        && view
                                            .snapshot
                                            .candidates()
                                            .any(|(_, name)| name == expected) =>
                                {
                                    return view.snapshot;
                                }
                                RootState::Incomplete(reason) | RootState::Unavailable(reason) => {
                                    panic!("test root could not be watched and indexed: {reason}");
                                }
                                _ => {}
                            }
                        }
                    }
                    Event::Error(error) => panic!("index service reported: {error}"),
                }
            }
        }

        fn close(service: IndexService, events: flume::Receiver<Event>) {
            drop(service);
            let deadline = Instant::now() + TIMEOUT;
            loop {
                match events.recv_deadline(deadline) {
                    Ok(Event::Roots(_)) => {}
                    Ok(Event::Error(error)) => panic!("index service reported: {error}"),
                    Err(flume::RecvTimeoutError::Disconnected) => return,
                    Err(flume::RecvTimeoutError::Timeout) => panic!("index service did not stop"),
                }
            }
        }

        let fixture = Fixture::new()?;
        let root = fixture.path().join("root");
        let database = fixture.path().join("storage");
        fs::create_dir(&root)?;
        fs::write(root.join("元.txt"), b"fixture")?;

        let (index, events) = start_in(Some(database.clone()));
        index.try_send(Command::Add(root.clone())).unwrap();
        let first = wait_for(&events, &root, "元.txt");
        fs::rename(root.join("元.txt"), root.join("変更.txt"))?;
        let changed = wait_for(&events, &root, "変更.txt");
        assert!(first.candidates().any(|(_, name)| name == "元.txt"));

        let (search, results) = search::start();
        let key = RequestKey {
            view: 1,
            generation: 1,
        };
        search.request(
            key,
            1,
            "変更.txt".into(),
            search::SearchSource::Index(changed),
        );
        let result = results.recv_timeout(TIMEOUT).expect("search must publish");
        assert_eq!(result.key, key);
        assert_eq!(result.query_generation, 1);
        let [entry] = result.entries.as_ref() else {
            panic!("indexed search must find exactly the renamed file");
        };
        assert_eq!(entry.path, root.join("変更.txt"));

        close(index, events);
        assert!(database.join("index-v1.redb").metadata()?.len() > 0);
        let (reopened, events) = start_in(Some(database));
        wait_for(&events, &root, "変更.txt");
        close(reopened, events);
        Ok(())
    }
}

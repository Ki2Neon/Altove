use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

const PREVIEW_ROWS: usize = 128;
const EVENT_CAPACITY: usize = 32;
const DELIVERY_INTERVAL: Duration = Duration::from_millis(25);
const WATCH_RETRY: Duration = Duration::from_millis(75);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub name: OsString,
    pub kind: EntryKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestKey {
    pub view: u64,
    pub generation: u64,
}

#[derive(Debug)]
pub enum Event {
    Preview {
        key: RequestKey,
        path: PathBuf,
        entries: Arc<[Entry]>,
    },
    Finished {
        key: RequestKey,
        path: PathBuf,
        entries: Arc<[Entry]>,
        warning: Option<String>,
    },
    Failed {
        key: RequestKey,
        path: PathBuf,
        message: String,
    },
    Changed {
        view: u64,
        path: PathBuf,
    },
}

struct Request {
    key: RequestKey,
    path: PathBuf,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
enum Lane {
    Classify,
    Local,
    Remote,
}

struct Shared {
    state: Mutex<State>,
    pending: Condvar,
}

#[derive(Default)]
struct State {
    // Per-view requests are coalesced, with the number of views bounded by the UI.
    active: HashMap<u64, Arc<AtomicBool>>,
    classify: VecDeque<Request>,
    local: VecDeque<Request>,
    remote: VecDeque<Request>,
    watch_paths: HashMap<u64, PathBuf>,
    watch_dirty: HashMap<u64, DirtyWatch>,
    watch_revision: u64,
    shutdown: bool,
}

struct DirtyWatch {
    path: PathBuf,
    rearm: bool,
}

impl State {
    fn queue(&mut self, lane: Lane) -> &mut VecDeque<Request> {
        match lane {
            Lane::Classify => &mut self.classify,
            Lane::Local => &mut self.local,
            Lane::Remote => &mut self.remote,
        }
    }

    fn cancel(&mut self, view: u64) {
        if let Some(request) = self.active.remove(&view) {
            request.store(true, Ordering::Relaxed);
        }
        for lane in [Lane::Classify, Lane::Local, Lane::Remote] {
            self.queue(lane).retain(|request| request.key.view != view);
        }
    }
}

pub struct Browser {
    shared: Arc<Shared>,
    system_drive: Option<u8>,
}

pub fn start() -> (Browser, flume::Receiver<Event>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        pending: Condvar::new(),
    });
    let (sender, receiver) = flume::bounded(EVENT_CAPACITY);
    {
        let shared = shared.clone();
        thread::spawn(move || classify_requests(shared));
    }
    for lane in [Lane::Local, Lane::Remote] {
        let shared = shared.clone();
        let sender = sender.clone();
        thread::spawn(move || list_directories(shared, lane, sender));
    }
    {
        let shared = shared.clone();
        thread::spawn(move || monitor_directories(shared, sender));
    }
    let system_drive = std::env::var_os("SystemDrive")
        .as_deref()
        .and_then(|name| drive_letter(Path::new(name)));
    (
        Browser {
            shared,
            system_drive,
        },
        receiver,
    )
}

impl Browser {
    pub fn request(&self, key: RequestKey, path: PathBuf) {
        let lane = route(&path, self.system_drive);
        let mut state = self.shared.state.lock().unwrap();
        state.cancel(key.view);
        let cancelled = Arc::new(AtomicBool::new(false));
        state.active.insert(key.view, cancelled.clone());
        state.queue(lane).push_back(Request {
            key,
            path,
            cancelled,
        });
        self.shared.pending.notify_all();
    }

    pub fn close(&self, view: u64) {
        let mut state = self.shared.state.lock().unwrap();
        state.cancel(view);
        state.watch_dirty.remove(&view);
        if state.watch_paths.remove(&view).is_some() {
            state.watch_revision += 1;
        }
        self.shared.pending.notify_all();
    }

    pub fn watch(&self, view: u64, path: PathBuf) {
        let mut state = self.shared.state.lock().unwrap();
        if state.watch_paths.get(&view) != Some(&path) {
            state.watch_paths.insert(view, path);
            state.watch_dirty.remove(&view);
            state.watch_revision += 1;
            self.shared.pending.notify_all();
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        state.shutdown = true;
        for request in state.active.values() {
            request.store(true, Ordering::Relaxed);
        }
        self.shared.pending.notify_all();
    }
}

fn next_request(shared: &Shared, lane: Lane) -> Option<Request> {
    let mut state = shared.state.lock().unwrap();
    while !state.shutdown {
        if let Some(request) = state.queue(lane).pop_front() {
            return Some(request);
        }
        state = shared.pending.wait(state).unwrap();
    }
    None
}

#[cfg(windows)]
fn route(path: &Path, system_drive: Option<u8>) -> Lane {
    use std::path::{Component, Prefix};

    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => Lane::Remote,
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) if system_drive != Some(drive) => {
                Lane::Classify
            }
            _ => Lane::Local,
        },
        _ => Lane::Local,
    }
}

#[cfg(not(windows))]
fn route(_: &Path, _: Option<u8>) -> Lane {
    Lane::Local
}

#[cfg(windows)]
pub(crate) fn drive_letter(path: &Path) -> Option<u8> {
    use std::path::{Component, Prefix};

    match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some(drive),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(not(windows))]
pub(crate) fn drive_letter(_: &Path) -> Option<u8> {
    None
}

fn classify_requests(shared: Arc<Shared>) {
    while let Some(request) = next_request(&shared, Lane::Classify) {
        if request.cancelled.load(Ordering::Relaxed) {
            continue;
        }
        let lane = if drive_letter(&request.path).is_some_and(requires_isolation) {
            Lane::Remote
        } else {
            Lane::Local
        };
        let mut state = shared.state.lock().unwrap();
        if !request.cancelled.load(Ordering::Relaxed) && !state.shutdown {
            state.queue(lane).push_back(request);
            shared.pending.notify_all();
        }
    }
}

#[cfg(windows)]
pub(crate) fn requires_isolation(drive: u8) -> bool {
    use windows::{Win32::Storage::FileSystem::GetDriveTypeW, core::PCWSTR};

    const DRIVE_UNKNOWN: u32 = 0;
    const DRIVE_NO_ROOT_DIR: u32 = 1;
    const DRIVE_REMOTE: u32 = 4;
    let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // GetDriveTypeW reads the null-terminated root string within this call.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    // A disconnected mapped drive may have no currently accessible root.
    matches!(drive_type, DRIVE_REMOTE | DRIVE_NO_ROOT_DIR | DRIVE_UNKNOWN)
}

#[cfg(not(windows))]
pub(crate) fn requires_isolation(_: u8) -> bool {
    false
}

fn list_directories(shared: Arc<Shared>, lane: Lane, sender: flume::Sender<Event>) {
    while let Some(request) = next_request(&shared, lane) {
        let Request {
            key,
            path,
            cancelled,
        } = request;
        let result = read_entries(&path, &cancelled, |entries| {
            let _ = sender.try_send(Event::Preview {
                key,
                path: path.clone(),
                entries: entries.into(),
            });
        });
        let event = match result {
            Ok(Some(Listing { entries, warning })) => Event::Finished {
                key,
                path,
                entries: entries.into(),
                warning,
            },
            Err(error) => Event::Failed {
                key,
                path,
                message: error.to_string(),
            },
            Ok(None) => continue,
        };
        if !deliver(&sender, event, &cancelled) {
            break;
        }
    }
}

fn deliver(sender: &flume::Sender<Event>, mut event: Event, cancelled: &AtomicBool) -> bool {
    while !cancelled.load(Ordering::Relaxed) {
        match sender.send_timeout(event, DELIVERY_INTERVAL) {
            Ok(()) => return true,
            Err(flume::SendTimeoutError::Disconnected(_)) => return false,
            Err(flume::SendTimeoutError::Timeout(pending)) => event = pending,
        }
    }
    true
}

struct Listing {
    entries: Vec<Entry>,
    warning: Option<String>,
}

fn read_entries(
    path: &Path,
    cancelled: &AtomicBool,
    mut publish_preview: impl FnMut(Vec<Entry>),
) -> std::io::Result<Option<Listing>> {
    if cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut directory = fs::read_dir(path)?;
    let mut entries = Vec::new();
    let mut first_error = None;
    let mut error_count = 0;
    let started = Instant::now();
    let mut preview_sent = false;
    while !cancelled.load(Ordering::Relaxed) {
        let Some(result) = directory.next() else {
            break;
        };
        match result {
            Ok(item) => {
                let kind = match item.file_type() {
                    Ok(kind) if is_directory(kind) => EntryKind::Directory,
                    Ok(kind) if kind.is_file() => EntryKind::File,
                    Ok(_) => EntryKind::Other,
                    Err(error) => {
                        error_count += 1;
                        first_error.get_or_insert(error);
                        EntryKind::Other
                    }
                };
                entries.push(Entry {
                    path: item.path(),
                    name: item.file_name(),
                    kind,
                });
            }
            Err(error) => {
                error_count += 1;
                first_error.get_or_insert(error);
                break;
            }
        }
        if !preview_sent
            && !entries.is_empty()
            && (entries.len() == PREVIEW_ROWS || started.elapsed() >= Duration::from_millis(40))
            && !cancelled.load(Ordering::Relaxed)
        {
            let mut preview = entries.clone();
            sort_entries(&mut preview);
            publish_preview(preview);
            preview_sent = true;
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }
    sort_entries(&mut entries);
    let warning = first_error.map(|error| format!("Failed to read {error_count} item(s): {error}"));
    Ok(Some(Listing { entries, warning }))
}

fn is_directory(kind: fs::FileType) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if kind.is_symlink_dir() {
            return true;
        }
    }
    kind.is_dir()
}

fn sort_entries(entries: &mut [Entry]) {
    entries.sort_unstable_by(|left, right| {
        (left.kind != EntryKind::Directory)
            .cmp(&(right.kind != EntryKind::Directory))
            .then_with(|| left.name.cmp(&right.name))
    });
}

fn monitor_directories(shared: Arc<Shared>, sender: flume::Sender<Event>) {
    let mut revision = 0;
    let mut watchers = HashMap::new();
    loop {
        let (paths, dirty) = {
            let mut state = shared.state.lock().unwrap();
            while !state.shutdown
                && state.watch_revision == revision
                && state.watch_dirty.is_empty()
            {
                state = shared.pending.wait(state).unwrap();
            }
            if state.shutdown {
                return;
            }
            let paths = (revision != state.watch_revision).then(|| state.watch_paths.clone());
            revision = state.watch_revision;
            (paths, std::mem::take(&mut state.watch_dirty))
        };
        if let Some(paths) = paths {
            sync_watchers(&shared, &mut watchers, paths);
        }
        let mut full = false;
        for (view, DirtyWatch { path, rearm }) in dirty {
            if rearm
                && watchers
                    .get(&view)
                    .is_some_and(|(active, _)| active == &path)
            {
                watchers.remove(&view);
                let watcher = attach_watcher(shared.clone(), view, path.clone()).ok();
                watchers.insert(view, (path.clone(), watcher));
            }
            match sender.try_send(Event::Changed { view, path }) {
                Ok(()) => {}
                Err(flume::TrySendError::Disconnected(_)) => return,
                Err(flume::TrySendError::Full(Event::Changed { view, path })) => {
                    mark_dirty(&shared, view, &path, false);
                    full = true;
                }
                Err(flume::TrySendError::Full(_)) => unreachable!(),
            }
        }
        if full {
            let state = shared.state.lock().unwrap();
            drop(shared.pending.wait_timeout(state, WATCH_RETRY).unwrap());
        }
    }
}

fn sync_watchers(
    shared: &Arc<Shared>,
    watchers: &mut HashMap<u64, (PathBuf, Option<RecommendedWatcher>)>,
    desired: HashMap<u64, PathBuf>,
) {
    watchers.retain(|view, (path, _)| desired.get(view) == Some(path));
    for (view, path) in desired {
        watchers.entry(view).or_insert_with(|| {
            let watcher = attach_watcher(shared.clone(), view, path.clone()).ok();
            if watcher.is_some() {
                // Reconcile changes between the original read and watcher installation.
                mark_dirty(shared, view, &path, false);
            }
            (path, watcher)
        });
    }
}

fn attach_watcher(
    shared: Arc<Shared>,
    view: u64,
    path: PathBuf,
) -> notify::Result<RecommendedWatcher> {
    let observed_path = path.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        use notify::{EventKind, event::ModifyKind};

        let Ok(event) = event else {
            mark_dirty(&shared, view, &observed_path, false);
            return;
        };
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        let rearm = matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        ) && event.paths.iter().any(|path| path == &observed_path);
        if event.paths.is_empty()
            || event
                .paths
                .iter()
                .any(|path| path.starts_with(&observed_path))
        {
            mark_dirty(&shared, view, &observed_path, rearm);
        }
    })?;
    let directory = watcher.watch(&path, RecursiveMode::NonRecursive);
    let parent_watched = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .is_some_and(|parent| watcher.watch(parent, RecursiveMode::NonRecursive).is_ok());
    if !parent_watched {
        directory?;
    }
    Ok(watcher)
}

fn mark_dirty(shared: &Shared, view: u64, path: &Path, rearm: bool) {
    let mut state = shared.state.lock().unwrap();
    if !state.shutdown
        && state
            .watch_paths
            .get(&view)
            .is_some_and(|active| active == path)
    {
        state
            .watch_dirty
            .entry(view)
            .and_modify(|watch| watch.rearm |= rearm)
            .or_insert_with(|| DirtyWatch {
                path: path.to_owned(),
                rearm,
            });
        shared.pending.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_listing_is_sorted_and_reports_missing_paths() {
        let root = std::env::temp_dir().join(format!("altove-browser-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let result = (|| {
            fs::write(root.join("zeta.txt"), b"z")?;
            fs::create_dir(root.join("folder"))?;
            fs::write(root.join("alpha.txt"), b"a")?;
            let cancelled = AtomicBool::new(false);
            let Listing { entries, warning } = read_entries(&root, &cancelled, |_| {})?.unwrap();
            assert!(warning.is_none());
            let names: Vec<_> = entries.iter().map(|entry| entry.name.as_os_str()).collect();
            assert_eq!(names, ["folder", "alpha.txt", "zeta.txt"]);
            assert_eq!(entries[0].kind, EntryKind::Directory);
            assert!(read_entries(&root.join("missing"), &cancelled, |_| {}).is_err());
            cancelled.store(true, Ordering::Relaxed);
            assert!(read_entries(&root, &cancelled, |_| {})?.is_none());
            Ok::<_, std::io::Error>(())
        })();
        fs::remove_file(root.join("zeta.txt")).unwrap();
        fs::remove_file(root.join("alpha.txt")).unwrap();
        fs::remove_dir(root.join("folder")).unwrap();
        fs::remove_dir(root).unwrap();
        result.unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn unc_paths_bypass_local_queue() {
        assert!(matches!(
            route(Path::new(r"\\server\share"), Some(b'C')),
            Lane::Remote
        ));
        assert!(matches!(
            route(Path::new(r"\\?\UNC\server\share"), Some(b'C')),
            Lane::Remote
        ));
        assert!(matches!(
            route(Path::new(r"Z:\folder"), Some(b'C')),
            Lane::Classify
        ));
        assert!(matches!(
            route(Path::new(r"C:\folder"), Some(b'C')),
            Lane::Local
        ));
    }

    #[cfg(windows)]
    #[test]
    fn in_flight_unc_does_not_block_local_listing_and_can_be_superseded() {
        let local = std::env::temp_dir().join(format!("altove-unc-test-{}", std::process::id()));
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            pending: Condvar::new(),
        });
        let browser = Browser {
            shared: shared.clone(),
            system_drive: drive_letter(&local),
        };
        let older = RequestKey {
            view: 1,
            generation: 1,
        };
        let replacement = RequestKey {
            generation: 2,
            ..older
        };
        let independent = RequestKey {
            view: 2,
            generation: 1,
        };
        browser.request(older, PathBuf::from(r"\\localhost\altove-unavailable-test"));
        // Hold the dequeued UNC request in flight without relying on SMB or timing.
        let blocked = shared
            .state
            .lock()
            .unwrap()
            .remote
            .pop_front()
            .expect("UNC request should be in the remote queue");
        assert_eq!(blocked.key, older);

        fs::create_dir(&local).unwrap();
        let (sender, receiver) = flume::bounded(EVENT_CAPACITY);
        let local_sender = sender.clone();
        let worker = thread::spawn(move || list_directories(shared, Lane::Local, local_sender));
        let request_local = |key| {
            browser.request(key, local.clone());
            receiver.recv_timeout(Duration::from_secs(5))
        };
        let independent_result = request_local(independent);
        let independent_preserved_unc = !blocked.cancelled.load(Ordering::Relaxed);
        let replacement_result = request_local(replacement);
        let old_cancelled = blocked.cancelled.load(Ordering::Relaxed);
        // Simulate the UNC call returning an error after the view moved on.
        deliver(
            &sender,
            Event::Failed {
                key: blocked.key,
                path: blocked.path,
                message: "Unavailable UNC".into(),
            },
            &blocked.cancelled,
        );
        let after_cancel = receiver.try_recv();
        drop(browser);
        worker.join().unwrap();
        fs::remove_dir(&local).unwrap();

        for (key, result) in [
            (independent, independent_result),
            (replacement, replacement_result),
        ] {
            assert!(matches!(
                result,
                Ok(Event::Finished { key: actual, path, entries, warning: None })
                    if actual == key && path == local && entries.is_empty()
            ));
        }
        assert!(independent_preserved_unc);
        assert!(old_cancelled);
        assert!(matches!(after_cancel, Err(flume::TryRecvError::Empty)));
    }
}

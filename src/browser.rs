use std::{
    cmp::Ordering as Compare,
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::prefs::Column;

const PREVIEW_ROWS: usize = 128;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const EVENT_CAPACITY: usize = 32;
const DELIVERY_INTERVAL: Duration = Duration::from_millis(25);
const WATCH_RETRY: Duration = Duration::from_millis(75);
const SIZE_UPDATE_DELAY: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub name: OsString,
    pub kind: EntryKind,
    pub metadata: EntryMetadata,
}

impl Entry {
    pub fn new(path: PathBuf, name: OsString, kind: EntryKind) -> Self {
        Self {
            path,
            name,
            kind,
            metadata: EntryMetadata::default(),
        }
    }

    pub(crate) fn from_dir_entry(item: &fs::DirEntry) -> std::io::Result<Self> {
        let file_type = item.file_type()?;
        let kind = if is_directory(file_type) {
            EntryKind::Directory
        } else if file_type.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        let mut entry = Self::new(item.path(), item.file_name(), kind);
        // On Windows DirEntry retains the enumeration metadata, including creation time
        // and attributes, so this does not need to reopen each listed file.
        let metadata = item.metadata()?;
        entry.metadata.modified = metadata.modified().ok();
        entry.metadata.created = metadata.created().ok();
        entry.metadata.size = (kind == EntryKind::File).then_some(metadata.len());
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            entry.metadata.attributes = metadata.file_attributes();
        }
        if file_type.is_symlink() {
            entry.metadata.attributes |= REPARSE_POINT;
        }
        Ok(entry)
    }
}

const HIDDEN: u32 = 0x0002;
const SYSTEM: u32 = 0x0004;
pub(crate) const REPARSE_POINT: u32 = 0x0400;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EntryMetadata {
    pub created: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub size: Option<u64>,
    pub attributes: u32,
}

impl EntryMetadata {
    pub(crate) fn is_reparse_point(&self) -> bool {
        self.attributes & REPARSE_POINT != 0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ListingOptions {
    pub sort: Column,
    pub descending: bool,
    pub show_hidden: bool,
    pub show_system: bool,
}

impl Default for ListingOptions {
    fn default() -> Self {
        Self {
            sort: Column::Name,
            descending: false,
            show_hidden: false,
            show_system: false,
        }
    }
}

impl ListingOptions {
    pub(crate) fn is_visible(self, entry: &Entry) -> bool {
        self.is_visible_attributes(entry.metadata.attributes)
    }

    pub(crate) fn is_visible_attributes(self, attributes: u32) -> bool {
        (self.show_hidden || attributes & HIDDEN == 0)
            && (self.show_system || attributes & (HIDDEN | SYSTEM) != (HIDDEN | SYSTEM))
    }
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
    Progress {
        key: RequestKey,
        processed: usize,
    },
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
    FolderSizes {
        key: RequestKey,
        path: PathBuf,
        entries: Arc<[Entry]>,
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

#[derive(Clone)]
struct Request {
    key: RequestKey,
    path: PathBuf,
    cancelled: Arc<AtomicBool>,
    options: ListingOptions,
    folders_only: bool,
}

struct SizeWork {
    view: u64,
    // No folder filter for the first pass after listing.
    folders: Option<HashSet<OsString>>,
    ready: Instant,
}

struct SizeListing {
    request: Request,
    entries: Arc<[Entry]>,
    lane: Lane,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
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
    size_listings: HashMap<u64, SizeListing>,
    local_sizes: VecDeque<SizeWork>,
    remote_sizes: VecDeque<SizeWork>,
    watch_paths: HashMap<u64, PathBuf>,
    watch_dirty: HashMap<u64, DirtyWatch>,
    watch_revision: u64,
    shutdown: bool,
}

struct DirtyWatch {
    path: PathBuf,
    change: WatchChange,
}

enum WatchChange {
    Listing { rearm: bool },
    Sizes(HashSet<OsString>),
}

impl WatchChange {
    fn merge(&mut self, new: Self) {
        match (self, new) {
            (Self::Listing { rearm }, Self::Listing { rearm: other }) => *rearm |= other,
            (current, change @ Self::Listing { .. }) => *current = change,
            (Self::Sizes(folders), Self::Sizes(new)) => folders.extend(new),
            (Self::Listing { .. }, Self::Sizes(_)) => {}
        }
    }
}

impl State {
    fn queue(&mut self, lane: Lane) -> &mut VecDeque<Request> {
        match lane {
            Lane::Classify => &mut self.classify,
            Lane::Local => &mut self.local,
            Lane::Remote => &mut self.remote,
        }
    }

    fn sizes(&mut self, lane: Lane) -> &mut VecDeque<SizeWork> {
        match lane {
            Lane::Local => &mut self.local_sizes,
            Lane::Remote => &mut self.remote_sizes,
            Lane::Classify => unreachable!(),
        }
    }

    fn queue_sizes(&mut self, view: u64, folders: Option<HashSet<OsString>>) {
        let Some(listing) = self.size_listings.get(&view) else {
            return;
        };
        let queue = self.sizes(listing.lane);
        if let Some(pending) = queue.iter_mut().find(|pending| pending.view == view) {
            if let (Some(pending), Some(folders)) = (&mut pending.folders, folders) {
                pending.extend(folders);
            }
        } else {
            let now = Instant::now();
            // Group writes with a fixed deadline so continuous writes still update sizes.
            let ready = if folders.is_some() {
                now + SIZE_UPDATE_DELAY
            } else {
                now
            };
            queue.push_back(SizeWork {
                view,
                folders,
                ready,
            });
        }
    }

    fn cancel(&mut self, view: u64) {
        if let Some(request) = self.active.remove(&view) {
            request.store(true, Ordering::Relaxed);
        }
        for lane in [Lane::Classify, Lane::Local, Lane::Remote] {
            self.queue(lane).retain(|request| request.key.view != view);
        }
        self.size_listings.remove(&view);
        for lane in [Lane::Local, Lane::Remote] {
            self.sizes(lane).retain(|sizes| sizes.view != view);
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
        let list_shared = shared.clone();
        let list_sender = sender.clone();
        thread::spawn(move || list_directories(list_shared, lane, list_sender));
        let size_shared = shared.clone();
        let size_sender = sender.clone();
        thread::spawn(move || measure_folders(size_shared, lane, size_sender));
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
    #[cfg(test)]
    pub fn request(&self, key: RequestKey, path: PathBuf) {
        self.request_ordered(key, path, ListingOptions::default());
    }

    pub fn request_ordered(&self, key: RequestKey, path: PathBuf, options: ListingOptions) {
        self.request_listing(key, path, options, false);
    }

    pub(crate) fn request_folders(&self, key: RequestKey, path: PathBuf, options: ListingOptions) {
        self.request_listing(key, path, options, true);
    }

    fn request_listing(
        &self,
        key: RequestKey,
        path: PathBuf,
        options: ListingOptions,
        folders_only: bool,
    ) {
        let lane = route(&path, self.system_drive);
        let mut state = self.shared.state.lock().unwrap();
        state.cancel(key.view);
        let cancelled = Arc::new(AtomicBool::new(false));
        state.active.insert(key.view, cancelled.clone());
        state.queue(lane).push_back(Request {
            key,
            path,
            cancelled,
            options,
            folders_only,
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
pub(crate) fn route(path: &Path, system_drive: Option<u8>) -> Lane {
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
pub(crate) fn route(_: &Path, _: Option<u8>) -> Lane {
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
        let lane = classify_path(&request.path);
        let mut state = shared.state.lock().unwrap();
        if !request.cancelled.load(Ordering::Relaxed) && !state.shutdown {
            state.queue(lane).push_back(request);
            shared.pending.notify_all();
        }
    }
}

pub(crate) fn classify_path(path: &Path) -> Lane {
    if drive_letter(path).is_some_and(requires_isolation) {
        Lane::Remote
    } else {
        Lane::Local
    }
}

#[cfg(windows)]
fn requires_isolation(drive: u8) -> bool {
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
fn requires_isolation(_: u8) -> bool {
    false
}

fn list_directories(shared: Arc<Shared>, lane: Lane, sender: flume::Sender<Event>) {
    while let Some(request) = next_request(&shared, lane) {
        let Request {
            key,
            path,
            cancelled,
            options,
            folders_only,
        } = &request;
        let result = read_entries(path, *options, *folders_only, cancelled, |update| {
            let event = match update {
                ListingUpdate::Progress(processed) => Event::Progress {
                    key: *key,
                    processed,
                },
                ListingUpdate::Preview(entries) => Event::Preview {
                    key: *key,
                    path: path.clone(),
                    entries: entries.into(),
                },
            };
            let _ = sender.try_send(event);
        });
        #[cfg(feature = "ui-test-visuals")]
        if !*folders_only {
            crate::loading_test::pause_path(path);
        }
        let Listing { entries, warning } = match result {
            Ok(Some(listing)) => listing,
            Err(error) => {
                let event = Event::Failed {
                    key: *key,
                    path: path.clone(),
                    message: if *folders_only {
                        folder_error(path, &error)
                    } else {
                        error.to_string()
                    },
                };
                if !deliver(&sender, event, cancelled) {
                    break;
                }
                continue;
            }
            Ok(None) => continue,
        };
        let entries: Arc<[Entry]> = entries.into();
        let event = Event::Finished {
            key: *key,
            path: path.clone(),
            entries: entries.clone(),
            warning,
        };
        if !deliver(&sender, event, cancelled) {
            break;
        }
        if !*folders_only
            && entries
                .iter()
                .take_while(|entry| entry.kind == EntryKind::Directory)
                .any(|entry| !entry.metadata.is_reparse_point())
        {
            let mut state = shared.state.lock().unwrap();
            if !state.shutdown && !cancelled.load(Ordering::Relaxed) {
                let view = key.view;
                state.size_listings.insert(
                    view,
                    SizeListing {
                        request,
                        entries,
                        lane,
                    },
                );
                state.queue_sizes(view, None);
                shared.pending.notify_all();
            }
        }
    }
}

fn measure_folders(shared: Arc<Shared>, lane: Lane, sender: flume::Sender<Event>) {
    loop {
        let (request, mut entries, folders) = {
            let mut state = shared.state.lock().unwrap();
            loop {
                if state.shutdown {
                    return;
                }
                let queue = state.sizes(lane);
                let now = Instant::now();
                if let Some(index) = queue.iter().position(|pending| pending.ready <= now) {
                    let pending = queue.remove(index).unwrap();
                    // Take the newest sizes so updates to distinct folders compose.
                    let listing = &state.size_listings[&pending.view];
                    break (
                        listing.request.clone(),
                        listing.entries.clone(),
                        pending.folders,
                    );
                }
                state = if let Some(ready) = queue.iter().map(|pending| pending.ready).min() {
                    shared
                        .pending
                        .wait_timeout(state, ready.saturating_duration_since(now))
                        .unwrap()
                        .0
                } else {
                    shared.pending.wait(state).unwrap()
                };
            }
        };
        let Request {
            key,
            path,
            cancelled,
            options,
            ..
        } = request;
        if cancelled.load(Ordering::Relaxed) {
            continue;
        }
        let mut updates = Vec::new();
        for (index, entry) in entries
            .iter()
            .take_while(|entry| entry.kind == EntryKind::Directory)
            .enumerate()
        {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            if !entry.metadata.is_reparse_point()
                && folders
                    .as_ref()
                    .is_none_or(|folders| folders.contains(&entry.name))
            {
                let size = folder_size(&entry.path, &cancelled).ok().flatten();
                if size != entry.metadata.size {
                    updates.push((index, size));
                }
            }
        }
        if updates.is_empty() || cancelled.load(Ordering::Relaxed) {
            continue;
        }
        let entries_mut = Arc::make_mut(&mut entries);
        for (index, size) in updates {
            entries_mut[index].metadata.size = size;
        }
        if options.sort == Column::Size {
            sort_entries(entries_mut, options);
        }
        {
            let mut state = shared.state.lock().unwrap();
            let Some(listing) = state
                .size_listings
                .get_mut(&key.view)
                .filter(|listing| Arc::ptr_eq(&listing.request.cancelled, &cancelled))
            else {
                continue;
            };
            listing.entries = entries.clone();
        }
        if !deliver(
            &sender,
            Event::FolderSizes { key, path, entries },
            &cancelled,
        ) {
            return;
        }
    }
}

fn folder_size(path: &Path, cancelled: &AtomicBool) -> std::io::Result<Option<u64>> {
    if cancelled.load(Ordering::Relaxed) || is_reparse_point(&fs::symlink_metadata(path)?) {
        return Ok(None);
    }
    let mut directories = vec![fs::read_dir(path)?];
    let mut total = 0u64;
    while let Some(directory) = directories.last_mut() {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let Some(item) = directory.next() else {
            directories.pop();
            continue;
        };
        let item = item?;
        let metadata = item.metadata()?;
        if metadata.is_dir() && !is_reparse_point(&metadata) {
            directories.push(fs::read_dir(item.path())?);
        } else if metadata.is_file() {
            total = total
                .checked_add(metadata.len())
                .ok_or_else(|| std::io::Error::other("Folder size exceeds u64"))?;
        }
    }
    Ok(Some(total))
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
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

enum ListingUpdate {
    Progress(usize),
    Preview(Vec<Entry>),
}

fn read_entries(
    path: &Path,
    options: ListingOptions,
    folders_only: bool,
    cancelled: &AtomicBool,
    mut publish: impl FnMut(ListingUpdate),
) -> std::io::Result<Option<Listing>> {
    if cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut directory = fs::read_dir(path)?;
    let mut entries = Vec::new();
    let mut first_error = None;
    let mut error_count = 0;
    let started = Instant::now();
    let mut last_progress = started;
    let mut reported_count = 0;
    let mut preview_sent = false;
    while !cancelled.load(Ordering::Relaxed) {
        let Some(result) = directory.next() else {
            break;
        };
        match result {
            Ok(item) => {
                let entry = match Entry::from_dir_entry(&item) {
                    Ok(entry) => entry,
                    Err(error) => {
                        error_count += 1;
                        first_error.get_or_insert(error);
                        Entry::new(item.path(), item.file_name(), EntryKind::Other)
                    }
                };
                if (!folders_only || entry.kind == EntryKind::Directory)
                    && options.is_visible(&entry)
                {
                    entries.push(entry);
                    if !folders_only
                        && last_progress.elapsed() >= PROGRESS_INTERVAL
                        && !cancelled.load(Ordering::Relaxed)
                    {
                        reported_count = entries.len();
                        publish(ListingUpdate::Progress(reported_count));
                        last_progress = Instant::now();
                    }
                }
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
            sort_entries(&mut preview, options);
            publish(ListingUpdate::Preview(preview));
            preview_sent = true;
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }
    // Report the observed count before sorting potentially large listings.
    if !folders_only && reported_count < entries.len() {
        publish(ListingUpdate::Progress(entries.len()));
    }
    sort_entries(&mut entries, options);
    let warning = first_error.map(|error| format!("Failed to read {error_count} item(s): {error}"));
    Ok(Some(Listing { entries, warning }))
}

fn folder_error(path: &Path, error: &std::io::Error) -> String {
    use std::io::ErrorKind;

    if error.kind() == ErrorKind::NotADirectory
        || fs::metadata(path).is_ok_and(|metadata| !metadata.is_dir())
    {
        return "ファイルは選択できません。フォルダーを指定してください".into();
    }
    match error.kind() {
        ErrorKind::NotFound => "フォルダーが見つかりません".into(),
        ErrorKind::PermissionDenied => "フォルダーへのアクセスが拒否されました".into(),
        _ => format!("フォルダーを開けません · {error}"),
    }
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

pub(crate) fn sort_entries(entries: &mut [Entry], options: ListingOptions) {
    sort_by_column(entries, options.sort, options.descending, true);
}

pub(crate) fn sort_search_entries(entries: &mut [Entry], column: Column, descending: bool) {
    sort_by_column(entries, column, descending, false);
}

fn sort_by_column(entries: &mut [Entry], column: Column, descending: bool, folders_first: bool) {
    let mut compare_names = NameComparison::default();
    entries.sort_unstable_by(|left, right| {
        if folders_first {
            let kind_order = entry_kind_order(left).cmp(&entry_kind_order(right));
            if kind_order != Compare::Equal {
                return kind_order;
            }
        }
        let primary = match column {
            Column::Name => compare_names.compare(&left.name, &right.name, descending),
            Column::Kind => order_optional(
                Path::new(&left.name).extension(),
                Path::new(&right.name).extension(),
                descending,
                |left, right| compare_names.compare(left, right, false),
            ),
            Column::Created => order_optional(
                left.metadata.created,
                right.metadata.created,
                descending,
                |a, b| a.cmp(&b),
            ),
            Column::Modified => order_optional(
                left.metadata.modified,
                right.metadata.modified,
                descending,
                |a, b| a.cmp(&b),
            ),
            Column::Size => order_optional(
                left.metadata.size,
                right.metadata.size,
                descending,
                |a, b| a.cmp(&b),
            ),
        };
        primary
            .then_with(|| compare_names.compare(&left.name, &right.name, false))
            .then_with(|| left.path.cmp(&right.path))
    });
}

fn entry_kind_order(entry: &Entry) -> bool {
    entry.kind != EntryKind::Directory
}

fn order_optional<T>(
    left: Option<T>,
    right: Option<T>,
    descending: bool,
    compare: impl FnOnce(T, T) -> Compare,
) -> Compare {
    match (left, right) {
        (Some(left), Some(right)) => {
            let order = compare(left, right);
            if descending { order.reverse() } else { order }
        }
        (Some(_), None) => Compare::Less,
        (None, Some(_)) => Compare::Greater,
        (None, None) => Compare::Equal,
    }
}

#[derive(Default)]
struct NameComparison {
    #[cfg(windows)]
    left: Vec<u16>,
    #[cfg(windows)]
    right: Vec<u16>,
}

impl NameComparison {
    fn compare(
        &mut self,
        left: &std::ffi::OsStr,
        right: &std::ffi::OsStr,
        descending: bool,
    ) -> Compare {
        #[cfg(windows)]
        let order = {
            use std::os::windows::ffi::OsStrExt;
            use windows::{Win32::UI::Shell::StrCmpLogicalW, core::PCWSTR};

            self.left.clear();
            self.left
                .extend(left.encode_wide().chain(std::iter::once(0)));
            self.right.clear();
            self.right
                .extend(right.encode_wide().chain(std::iter::once(0)));
            // Both strings remain NUL-terminated and live across the comparison.
            unsafe { StrCmpLogicalW(PCWSTR(self.left.as_ptr()), PCWSTR(self.right.as_ptr())) }
                .cmp(&0)
                .then_with(|| left.cmp(right))
        };
        #[cfg(not(windows))]
        let order = left.cmp(right);

        if descending { order.reverse() } else { order }
    }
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
        for (view, DirtyWatch { path, change }) in dirty {
            let rearm = match change {
                WatchChange::Listing { rearm } => rearm,
                WatchChange::Sizes(folders) => {
                    let mut state = shared.state.lock().unwrap();
                    if state
                        .size_listings
                        .get(&view)
                        .is_some_and(|listing| listing.request.path == path)
                    {
                        state.queue_sizes(view, Some(folders));
                        shared.pending.notify_all();
                    }
                    continue;
                }
            };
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
                    mark_dirty(&shared, view, &path, WatchChange::Listing { rearm: false });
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
                mark_dirty(shared, view, &path, WatchChange::Listing { rearm: false });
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
        let change = match event {
            Ok(event) => watch_change(&observed_path, &event),
            Err(_) => Some(WatchChange::Listing { rearm: false }),
        };
        if let Some(change) = change {
            mark_dirty(&shared, view, &observed_path, change);
        }
    })?;
    let directory = watcher
        .watch(&path, RecursiveMode::Recursive)
        .or_else(|_| watcher.watch(&path, RecursiveMode::NonRecursive));
    let parent_watched = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .is_some_and(|parent| watcher.watch(parent, RecursiveMode::NonRecursive).is_ok());
    if !parent_watched {
        directory?;
    }
    Ok(watcher)
}

fn watch_change(root: &Path, event: &notify::Event) -> Option<WatchChange> {
    use notify::{EventKind, event::ModifyKind};

    if matches!(event.kind, EventKind::Access(_)) {
        return None;
    }
    if event.need_rescan() || event.paths.is_empty() {
        return Some(WatchChange::Listing { rearm: false });
    }

    let root_replaced = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    );
    let mut folders = HashSet::new();
    let mut refresh = false;
    let mut rearm = false;
    for path in &event.paths {
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let mut components = relative.components();
        match (components.next(), components.next()) {
            (None, _) => {
                refresh = true;
                rearm |= root_replaced;
            }
            (Some(_), None) => refresh = true,
            (Some(folder), Some(_)) => {
                folders.insert(folder.as_os_str().to_owned());
            }
        }
    }
    if refresh {
        Some(WatchChange::Listing { rearm })
    } else {
        (!folders.is_empty()).then_some(WatchChange::Sizes(folders))
    }
}

fn mark_dirty(shared: &Shared, view: u64, path: &Path, change: WatchChange) {
    use std::collections::hash_map::Entry;

    let mut state = shared.state.lock().unwrap();
    if !state.shutdown
        && state
            .watch_paths
            .get(&view)
            .is_some_and(|active| active == path)
    {
        match state.watch_dirty.entry(view) {
            Entry::Occupied(mut entry) => entry.get_mut().change.merge(change),
            Entry::Vacant(entry) => {
                entry.insert(DirtyWatch {
                    path: path.to_owned(),
                    change,
                });
            }
        }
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
            let options = ListingOptions::default();
            let mut progress = Vec::new();
            let Listing { entries, warning } =
                read_entries(&root, options, false, &cancelled, |update| {
                    if let ListingUpdate::Progress(processed) = update {
                        progress.push(processed);
                    }
                })?
                .unwrap();
            assert!(warning.is_none());
            let names: Vec<_> = entries.iter().map(|entry| entry.name.as_os_str()).collect();
            assert_eq!(names, ["folder", "alpha.txt", "zeta.txt"]);
            assert_eq!(entries[0].kind, EntryKind::Directory);
            assert_eq!(progress.last(), Some(&entries.len()));
            assert!(progress.windows(2).all(|pair| pair[0] < pair[1]));
            let folders = read_entries(&root, options, true, &cancelled, |update| {
                assert!(!matches!(update, ListingUpdate::Progress(_)));
            })?
            .unwrap();
            assert_eq!(folders.entries, [entries[0].clone()]);
            let file = root.join("alpha.txt");
            let error = fs::read_dir(&file).unwrap_err();
            assert!(folder_error(&file, &error).starts_with("ファイルは選択できません"));
            assert!(
                read_entries(&root.join("missing"), options, false, &cancelled, |_| {}).is_err()
            );
            cancelled.store(true, Ordering::Relaxed);
            assert!(
                read_entries(&root, options, false, &cancelled, |_| {
                    panic!("canceled listing must not report progress");
                })?
                .is_none()
            );
            Ok::<_, std::io::Error>(())
        })();
        fs::remove_file(root.join("zeta.txt")).unwrap();
        fs::remove_file(root.join("alpha.txt")).unwrap();
        fs::remove_dir(root.join("folder")).unwrap();
        fs::remove_dir(root).unwrap();
        result.unwrap();
    }

    #[test]
    fn folder_sizes_follow_initial_listing_and_sort_empty_and_nested_folders() {
        use std::ffi::OsStr;

        let root = std::env::temp_dir().join(format!("altove-folder-sizes-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(root.join("a/nested")).unwrap();
        fs::create_dir(root.join("z")).unwrap();
        fs::write(root.join("a/direct"), b"AB").unwrap();
        fs::write(root.join("a/nested/deeper"), b"CDE").unwrap();
        fs::write(root.join("file"), b"F").unwrap();

        let key = RequestKey {
            view: 1,
            generation: 1,
        };
        let (browser, receiver) = start();
        browser.request_ordered(
            key,
            root.clone(),
            ListingOptions {
                sort: Column::Size,
                ..ListingOptions::default()
            },
        );
        let receive_final = || loop {
            let event = receiver.recv_timeout(Duration::from_secs(5)).ok()?;
            if !matches!(event, Event::Preview { .. } | Event::Progress { .. }) {
                return Some(event);
            }
        };
        let initial = receive_final();
        let sized = receive_final();
        drop(browser);
        fs::remove_dir_all(&root).unwrap();

        assert!(matches!(
            initial,
            Some(Event::Finished { key: actual, path, entries, warning: None })
                if actual == key && path == root && entries[0].name == "a"
                    && entries[0].metadata.size.is_none()
        ));
        let Some(Event::FolderSizes {
            key: actual,
            path,
            entries,
        }) = sized
        else {
            panic!("missing measured folder sizes: {sized:?}");
        };
        assert_eq!((actual, path), (key, root));
        let sizes: Vec<_> = entries
            .iter()
            .map(|entry| (entry.name.as_os_str(), entry.metadata.size))
            .collect();
        assert_eq!(
            sizes,
            [
                (OsStr::new("z"), Some(0)),
                (OsStr::new("a"), Some(5)),
                (OsStr::new("file"), Some(1))
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn logical_sort_and_visibility_follow_listing_options() {
        let mut larger_number = Entry::new("file10".into(), "file10".into(), EntryKind::File);
        larger_number.metadata.size = Some(2);
        let mut smaller_number = Entry::new("file2".into(), "file2".into(), EntryKind::File);
        smaller_number.metadata.size = Some(12);
        let mut entries = [larger_number, smaller_number];

        let options = ListingOptions::default();
        sort_entries(&mut entries, options);
        assert_eq!(entries[0].name, "file2");
        sort_entries(
            &mut entries,
            ListingOptions {
                sort: Column::Size,
                ..options
            },
        );
        assert_eq!(entries[0].name, "file10");

        let mut item = entries[0].clone();
        item.metadata.attributes = HIDDEN;
        assert!(!options.is_visible(&item));
        let visible_hidden = ListingOptions {
            show_hidden: true,
            ..options
        };
        assert!(visible_hidden.is_visible(&item));
        item.metadata.attributes |= SYSTEM;
        assert!(!visible_hidden.is_visible(&item));
        assert!(
            ListingOptions {
                show_system: true,
                ..visible_hidden
            }
            .is_visible(&item)
        );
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

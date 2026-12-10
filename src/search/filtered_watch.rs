//! Independent NTFS subscriptions distinguish metadata writes from changes
//! that can affect subtree membership or access.

use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_NOTIFY_EXTENDED_INFORMATION,
    ReadDirectoryChangesExW, ReadDirectoryNotifyExtendedInformation,
};
#[cfg(any(test, feature = "search-perf"))]
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
};
use windows::{
    Win32::{
        Foundation::{ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0},
        Storage::FileSystem::{
            FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
            FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_ID_INFO, FILE_LIST_DIRECTORY,
            FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME,
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_SECURITY, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
            GetFileInformationByHandleEx, ReadDirectoryChangesW,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Threading::{
                CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
                WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

const DRAIN_TIMEOUT_MS: u32 = 350;
const BUFFER_WORDS: usize = 16 * 1024;

pub(super) struct ChangeBatch {
    pub(super) subtree: bool,
    pub(super) paths: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeafAction {
    Added,
    Removed,
    RenameOld,
    RenameNew,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LeafNameChange {
    pub(super) file: u64,
    pub(super) parent: u64,
    pub(super) action: LeafAction,
}

pub(super) struct LeafPathChange {
    #[cfg(feature = "search-perf")]
    pub(super) path: PathBuf,
    pub(super) identity: LeafNameChange,
}

pub(super) enum Notification {
    Paths(ChangeBatch),
    LeafNames(Vec<LeafPathChange>),
}

struct Signals {
    stop: OwnedHandle,
    check: OwnedHandle,
    checked: OwnedHandle,
    online: AtomicBool,
    drain: Mutex<()>,
}

pub(super) struct Watch {
    signals: Arc<Signals>,
    thread: Option<JoinHandle<()>>,
    directory_identity: (u64, [u8; 16]),
}

impl Watch {
    #[cfg(any(test, feature = "search-perf"))]
    pub(super) fn start(
        root: &Path,
        emit: impl Fn(Option<ChangeBatch>) + Send + Sync + 'static,
    ) -> Option<Self> {
        let metadata = Subscription::metadata(root)?;
        let structure = Subscription::open(
            root,
            FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_ATTRIBUTES
                | FILE_NOTIFY_CHANGE_SECURITY,
            true,
        )?;
        Self::start_subscriptions([metadata, structure], move |batch| {
            emit(match batch {
                Some(Notification::Paths(paths)) => Some(paths),
                Some(Notification::LeafNames(_)) | None => None,
            });
        })
    }

    pub(super) fn start_leaf_names(
        root: &Path,
        emit: impl Fn(Option<Vec<LeafNameChange>>) + Send + Sync + 'static,
    ) -> Option<Self> {
        let names = Subscription::leaf_names(root)?;
        let structure = Subscription::structure(root)?;
        Self::start_subscriptions([names, structure], move |batch| {
            emit(batch.and_then(name_identities));
        })
    }

    pub(super) fn start_namespace_names(
        root: &Path,
        emit: impl Fn(Option<Vec<LeafNameChange>>) + Send + Sync + 'static,
    ) -> Option<Self> {
        let mut names = Subscription::leaf_names(root)?;
        names.filter |= FILE_NOTIFY_CHANGE_DIR_NAME;
        Self::start_subscriptions([names], move |batch| {
            emit(batch.and_then(name_identities));
        })
    }

    #[cfg(feature = "search-perf")]
    pub(super) fn start_classified(
        root: &Path,
        emit: impl Fn(Option<Notification>) + Send + Sync + 'static,
    ) -> Option<Self> {
        let mut subscriptions = [
            Subscription::metadata(root)?,
            Subscription::leaf_names(root)?,
            Subscription::structure(root)?,
        ];
        for subscription in &mut subscriptions {
            subscription.classified = true;
        }
        Self::start_subscriptions(subscriptions, emit)
    }

    fn start_subscriptions<const N: usize>(
        subscriptions: [Subscription; N],
        emit: impl Fn(Option<Notification>) + Send + Sync + 'static,
    ) -> Option<Self> {
        // The watches use different file objects so their filters and buffers
        // are independent. A rename during setup must not split the streams.
        let (first, rest) = subscriptions.split_first()?;
        let directory_identity = identity(&first.file)?;
        if rest
            .iter()
            .any(|watch| identity(&watch.file) != Some(directory_identity))
        {
            return None;
        }
        let signals = Arc::new(Signals {
            stop: event(false)?,
            check: event(false)?,
            checked: event(false)?,
            online: AtomicBool::new(false),
            drain: Mutex::new(()),
        });
        let (started, ready) = flume::bounded(1);
        let worker_signals = signals.clone();
        let thread = thread::Builder::new()
            .name("altove-filtered-watch".into())
            .spawn(move || {
                super::lower_index_priority();
                let _exit = Offline(&worker_signals);
                let mut requests = subscriptions.map(Pending::new);
                if !requests.iter_mut().all(Pending::arm) {
                    return;
                }
                worker_signals.online.store(true, Ordering::Release);
                if started.send(()).is_ok() && !maintain(&mut requests, &worker_signals, &emit) {
                    worker_signals.online.store(false, Ordering::Release);
                    emit(None);
                }
            })
            .ok()?;
        let watch = Self {
            signals,
            thread: Some(thread),
            directory_identity,
        };
        ready
            .recv_timeout(Duration::from_millis(u64::from(DRAIN_TIMEOUT_MS)))
            .ok()?;
        watch
            .signals
            .online
            .load(Ordering::Acquire)
            .then_some(watch)
    }

    pub(super) fn watches_directory(&self, identity: (u64, [u8; 16])) -> bool {
        self.directory_identity == identity
    }

    pub(super) fn watches_ntfs_directory(&self, (volume, file): (u64, u64)) -> bool {
        let mut identifier = [0; 16];
        identifier[..8].copy_from_slice(&file.to_le_bytes());
        self.watches_directory((volume, identifier))
    }

    pub(super) fn drain(&self) -> bool {
        let Ok(_drain) = self.signals.drain.try_lock() else {
            return false;
        };
        if !self.signals.online.load(Ordering::Acquire) {
            return false;
        }
        // Readiness is sampled after the worker processes all ready completions.
        let ready = unsafe {
            SetEvent(raw(&self.signals.check)).is_ok()
                && WaitForSingleObject(raw(&self.signals.checked), DRAIN_TIMEOUT_MS)
                    == WAIT_OBJECT_0
        } && self.signals.online.load(Ordering::Acquire);
        if !ready {
            // A late acknowledgement must not satisfy another drain operation.
            self.signals.online.store(false, Ordering::Release);
            let _ = unsafe { SetEvent(raw(&self.signals.stop)) };
        }
        ready
    }
}

fn name_identities(batch: Notification) -> Option<Vec<LeafNameChange>> {
    match batch {
        Notification::LeafNames(names) => {
            Some(names.into_iter().map(|change| change.identity).collect())
        }
        Notification::Paths(_structure) => None,
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = unsafe { SetEvent(raw(&self.signals.stop)) };
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

struct Offline<'a>(&'a Signals);

impl Drop for Offline<'_> {
    fn drop(&mut self) {
        self.0.online.store(false, Ordering::Release);
        let _ = unsafe { SetEvent(raw(&self.0.checked)) };
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn event(manual_reset: bool) -> Option<OwnedHandle> {
    let handle = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }.ok()?;
    // This successfully created event belongs to this process.
    Some(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn identity(file: &File) -> Option<(u64, [u8; 16])> {
    let mut info = FILE_ID_INFO::default();
    // The no-follow directory handle and output structure remain live for the query.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .ok()?;
    (info.FileId.Identifier != [0; 16]).then_some((info.VolumeSerialNumber, info.FileId.Identifier))
}

struct Subscription {
    file: File,
    completion: OwnedHandle,
    filter: FILE_NOTIFY_CHANGE,
    subtree: bool,
    extended: bool,
    #[cfg(feature = "search-perf")]
    classified: bool,
}

impl Subscription {
    #[cfg(any(test, feature = "search-perf"))]
    fn metadata(root: &Path) -> Option<Self> {
        Self::open(
            root,
            FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_CREATION,
            false,
        )
    }

    fn leaf_names(root: &Path) -> Option<Self> {
        let mut names = Self::open(root, FILE_NOTIFY_CHANGE_FILE_NAME, true)?;
        names.extended = true;
        Some(names)
    }

    fn structure(root: &Path) -> Option<Self> {
        Self::open(
            root,
            FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_ATTRIBUTES
                | FILE_NOTIFY_CHANGE_SECURITY,
            true,
        )
    }

    fn open(root: &Path, filter: FILE_NOTIFY_CHANGE, subtree: bool) -> Option<Self> {
        let file = OpenOptions::new()
            .access_mode((FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .custom_flags(
                (FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED)
                    .0,
            )
            .open(root)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_dir() || metadata.file_attributes() & crate::browser::REPARSE_POINT != 0 {
            return None;
        }
        Some(Self {
            file,
            completion: event(true)?,
            filter,
            subtree,
            extended: false,
            #[cfg(feature = "search-perf")]
            classified: false,
        })
    }
}

struct Pending {
    subscription: Subscription,
    buffer: Box<[u32]>,
    request: Box<OVERLAPPED>,
    active: bool,
}

impl Pending {
    fn new(subscription: Subscription) -> Self {
        Self {
            subscription,
            buffer: vec![0; BUFFER_WORDS].into_boxed_slice(),
            request: Box::default(),
            active: false,
        }
    }

    fn arm(&mut self) -> bool {
        debug_assert!(!self.active);
        let completion = raw(&self.subscription.completion);
        if unsafe { ResetEvent(completion) }.is_err() {
            return false;
        }
        *self.request = OVERLAPPED {
            hEvent: completion,
            ..OVERLAPPED::default()
        };
        let issued = self.issue();
        self.active = match issued {
            Ok(()) => true,
            Err(error) => error.code() == ERROR_IO_PENDING.to_hresult(),
        };
        self.active
    }

    fn issue(&mut self) -> windows::core::Result<()> {
        let handle = HANDLE(self.subscription.file.as_raw_handle());
        let buffer = self.buffer.as_mut_ptr().cast();
        let length = size_of_val(self.buffer.as_ref()) as u32;
        let filter = self.subscription.filter;
        let state = Some(self.request.as_mut() as *mut OVERLAPPED);
        // Both allocations remain in place until completion or drained cancellation.
        if self.subscription.extended {
            return unsafe {
                ReadDirectoryChangesExW(
                    handle,
                    buffer,
                    length,
                    true,
                    filter,
                    None,
                    state,
                    None,
                    ReadDirectoryNotifyExtendedInformation,
                )
            };
        }
        unsafe { ReadDirectoryChangesW(handle, buffer, length, true, filter, None, state, None) }
    }

    fn read(&mut self) -> Option<Notification> {
        let mut transferred = 0;
        // Keep active on failure so destruction also handles an incomplete request.
        unsafe {
            GetOverlappedResult(
                HANDLE(self.subscription.file.as_raw_handle()),
                self.request.as_ref(),
                &mut transferred,
                false,
            )
        }
        .ok()?;
        self.active = false;
        let size = transferred as usize;
        if size == 0 || size > size_of_val(self.buffer.as_ref()) {
            return None;
        }
        // All words are initialized, and completion bounded the valid bytes.
        let bytes = unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast(), size) };
        if self.subscription.extended {
            let namespace = self.subscription.filter.0 & FILE_NOTIFY_CHANGE_DIR_NAME.0 != 0;
            return decode_leaf_names(bytes, namespace).map(Notification::LeafNames);
        }
        #[cfg(feature = "search-perf")]
        if self.subscription.classified {
            return decode_paths(bytes, self.subscription.subtree, true).map(Notification::Paths);
        }
        decode(bytes, self.subscription.subtree).map(Notification::Paths)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.active {
            let handle = HANDLE(self.subscription.file.as_raw_handle());
            let mut transferred = 0;
            // Cancellation is asynchronous. Drain it before releasing either allocation.
            unsafe {
                let _ = CancelIoEx(handle, Some(self.request.as_ref()));
                let _ = GetOverlappedResult(handle, self.request.as_ref(), &mut transferred, true);
            }
        }
    }
}

fn maintain(
    requests: &mut [Pending],
    signals: &Signals,
    emit: &impl Fn(Option<Notification>),
) -> bool {
    let mut waits = Vec::with_capacity(requests.len() + 2);
    waits.push(raw(&signals.stop));
    waits.extend(
        requests
            .iter()
            .map(|request| raw(&request.subscription.completion)),
    );
    waits.push(raw(&signals.check));
    loop {
        let result = unsafe { WaitForMultipleObjects(&waits, false, INFINITE) };
        match result
            .0
            .checked_sub(WAIT_OBJECT_0.0)
            .map(|index| index as usize)
        {
            Some(0) => return true,
            Some(index) if index <= requests.len() => {
                let request = &mut requests[index - 1];
                let Some(batch) = request.read() else {
                    return false;
                };
                if !request.arm() {
                    return false;
                }
                emit(Some(batch));
            }
            Some(index) if index == requests.len() + 1 => {
                // All completion events have priority over the drain signal.
                if unsafe { SetEvent(raw(&signals.checked)) }.is_err() {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

pub(super) fn decode(bytes: &[u8], subtree: bool) -> Option<ChangeBatch> {
    decode_paths(bytes, subtree, false)
}

fn decode_paths(mut bytes: &[u8], subtree: bool, classified: bool) -> Option<ChangeBatch> {
    let mut batch = ChangeBatch {
        subtree,
        paths: Vec::new(),
    };
    loop {
        let (header, tail) = bytes.split_first_chunk::<12>()?;
        let next = u32::from_le_bytes(header[0..4].try_into().ok()?) as usize;
        let action = u32::from_le_bytes(header[4..8].try_into().ok()?);
        let size = u32::from_le_bytes(header[8..12].try_into().ok()?) as usize;
        if ![
            FILE_ACTION_ADDED,
            FILE_ACTION_REMOVED,
            FILE_ACTION_MODIFIED,
            FILE_ACTION_RENAMED_OLD_NAME,
            FILE_ACTION_RENAMED_NEW_NAME,
        ]
        .iter()
        .any(|known| known.0 == action)
            || size == 0
            || !size.is_multiple_of(2)
        {
            return None;
        }
        batch.paths.push(relative_name(tail.get(..size)?)?);
        batch.subtree |= action != FILE_ACTION_MODIFIED.0;
        if next == 0 {
            return (!classified || tail.len() - size < 8).then_some(batch);
        }
        if next < header.len().checked_add(size)? || !next.is_multiple_of(4) {
            return None;
        }
        bytes = bytes.get(next..)?;
    }
}

fn relative_name(bytes: &[u8]) -> Option<PathBuf> {
    let wide: Vec<_> = bytes
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect();
    if wide.iter().any(|&unit| matches!(unit, 0 | 47 | 58))
        || wide
            .split(|&unit| unit == b'\\' as u16)
            .any(|part| matches!(part, [] | [46] | [46, 46]))
    {
        return None;
    }
    Some(OsString::from_wide(&wide).into())
}

fn decode_leaf_names(mut bytes: &[u8], namespace: bool) -> Option<Vec<LeafPathChange>> {
    use std::mem::offset_of;

    type Record = FILE_NOTIFY_EXTENDED_INFORMATION;
    const NAME_START: usize = offset_of!(Record, FileName);
    let mut changes = Vec::new();
    loop {
        let (header, tail) = bytes.split_at_checked(NAME_START)?;
        let next = u32::from_le_bytes(header[..4].try_into().ok()?) as usize;
        let action = u32::from_le_bytes(header[4..8].try_into().ok()?);
        let action = match action {
            action if action == FILE_ACTION_ADDED.0 => Some(LeafAction::Added),
            action if action == FILE_ACTION_REMOVED.0 => Some(LeafAction::Removed),
            action if action == FILE_ACTION_RENAMED_OLD_NAME.0 => Some(LeafAction::RenameOld),
            action if action == FILE_ACTION_RENAMED_NEW_NAME.0 => Some(LeafAction::RenameNew),
            action if action == FILE_ACTION_MODIFIED.0 && namespace => None,
            _ => return None,
        };
        let name_len = u32::from_le_bytes(
            header[offset_of!(Record, FileNameLength)..][..4]
                .try_into()
                .ok()?,
        ) as usize;
        let attributes = u32::from_le_bytes(
            header[offset_of!(Record, FileAttributes)..][..4]
                .try_into()
                .ok()?,
        );
        let file = u64::from_le_bytes(header[offset_of!(Record, FileId)..][..8].try_into().ok()?);
        let parent = u64::from_le_bytes(
            header[offset_of!(Record, ParentFileId)..][..8]
                .try_into()
                .ok()?,
        );
        if name_len == 0
            || !name_len.is_multiple_of(2)
            || name_len > tail.len()
            || (!namespace
                && attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT).0 != 0)
            || matches!(file, 0 | u64::MAX)
            || matches!(parent, 0 | u64::MAX)
            || file == parent
        {
            return None;
        }
        // NTFS may report an 8.3 alias. The parent ID selects the live listing.
        let _name = relative_name(tail.get(..name_len)?)?;
        if let Some(action) = action {
            changes.push(LeafPathChange {
                #[cfg(feature = "search-perf")]
                path: _name,
                identity: LeafNameChange {
                    file,
                    parent,
                    action,
                },
            });
        }
        if next == 0 {
            return (tail.len() - name_len < 8).then_some(changes);
        }
        if next < NAME_START.checked_add(name_len)? || !next.is_multiple_of(4) {
            return None;
        }
        bytes = bytes.get(next..)?;
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write, sync::atomic::AtomicUsize, time::Instant};

    use super::*;

    fn record(name: &str, next: u32, action: u32) -> Vec<u8> {
        let name: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        [
            next.to_le_bytes().as_slice(),
            action.to_le_bytes().as_slice(),
            (name.len() as u32).to_le_bytes().as_slice(),
            name.as_slice(),
        ]
        .concat()
    }

    #[test]
    fn filtered_records_keep_relative_paths_and_reject_incomplete_buffers() {
        let metadata = record(r"親\a", 0, FILE_ACTION_MODIFIED.0);
        let batch = decode(&metadata, false).unwrap();
        assert!(!batch.subtree);
        assert_eq!(batch.paths, [PathBuf::from(r"親\a")]);

        // Align the next record to a DWORD and verify unexpected structural
        // actions on the metadata stream keep the conservative classification.
        let mut pair = record("a", 16, FILE_ACTION_MODIFIED.0);
        pair.resize(16, 0);
        pair.extend(record("b", 0, FILE_ACTION_RENAMED_NEW_NAME.0));
        let batch = decode(&pair, false).unwrap();
        assert!(batch.subtree);
        assert_eq!(batch.paths, [PathBuf::from("a"), PathBuf::from("b")]);
        assert!(decode(&[], false).is_none());
        assert!(decode(&metadata[..metadata.len() - 1], false).is_none());
        assert!(decode(&record("a", 12, FILE_ACTION_MODIFIED.0), false).is_none());
        for name in [r"C:\absolute", r"a\..\escape", r"\rooted", "a:stream"] {
            assert!(decode(&record(name, 0, FILE_ACTION_MODIFIED.0), false).is_none());
        }
    }

    #[test]
    fn extended_leaf_notifications_keep_ids_and_reject_invalid_records() {
        use std::mem::offset_of;

        type Record = FILE_NOTIFY_EXTENDED_INFORMATION;
        const NAME_START: usize = offset_of!(Record, FileName);
        let record = |name: &str, action: u32, file: u64, parent: u64, attrs: u32| {
            let name: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let mut record = vec![0; NAME_START];
            record[4..8].copy_from_slice(&action.to_le_bytes());
            record[offset_of!(Record, FileId)..][..8].copy_from_slice(&file.to_le_bytes());
            record[offset_of!(Record, ParentFileId)..][..8].copy_from_slice(&parent.to_le_bytes());
            record[offset_of!(Record, FileAttributes)..][..4].copy_from_slice(&attrs.to_le_bytes());
            record[offset_of!(Record, FileNameLength)..][..4]
                .copy_from_slice(&(name.len() as u32).to_le_bytes());
            record.extend(name);
            record
        };
        let mut old = record(
            r"long\FILEAB~1.TXT",
            FILE_ACTION_RENAMED_OLD_NAME.0,
            20,
            9,
            0,
        );
        let offset = old.len().next_multiple_of(4);
        old[..4].copy_from_slice(&(offset as u32).to_le_bytes());
        old.resize(offset, 0);
        let new = record(
            r"別\長い名前.txt",
            FILE_ACTION_RENAMED_NEW_NAME.0,
            20,
            31,
            0,
        );
        old.extend_from_slice(&new);
        let decoded = decode_leaf_names(&old, false).unwrap();
        #[cfg(feature = "search-perf")]
        {
            assert_eq!(decoded[0].path, Path::new(r"long\FILEAB~1.TXT"));
            assert_eq!(decoded[1].path, Path::new(r"別\長い名前.txt"));
        }
        assert_eq!(
            decoded
                .into_iter()
                .map(|change| change.identity)
                .collect::<Vec<_>>(),
            [
                LeafNameChange {
                    file: 20,
                    parent: 9,
                    action: LeafAction::RenameOld,
                },
                LeafNameChange {
                    file: 20,
                    parent: 31,
                    action: LeafAction::RenameNew,
                },
            ]
        );
        assert!(decode_leaf_names(&old[..old.len() - 1], false).is_none());
        old[..4].copy_from_slice(&4_u32.to_le_bytes());
        assert!(decode_leaf_names(&old, false).is_none());
        assert!(decode_leaf_names(&[], false).is_none());
        for (action, parent, attrs) in [
            (FILE_ACTION_MODIFIED.0, 9, 0),
            (FILE_ACTION_ADDED.0, 0, 0),
            (FILE_ACTION_ADDED.0, u64::MAX, 0),
            (FILE_ACTION_ADDED.0, 20, 0),
            (FILE_ACTION_ADDED.0, 9, FILE_ATTRIBUTE_DIRECTORY.0),
            (FILE_ACTION_REMOVED.0, 9, FILE_ATTRIBUTE_REPARSE_POINT.0),
        ] {
            assert!(decode_leaf_names(&record("file", action, 20, parent, attrs), false).is_none());
        }
        for name in [r"C:\absolute", r"a\..\escape", r"\rooted", "a:stream"] {
            assert!(
                decode_leaf_names(&record(name, FILE_ACTION_ADDED.0, 20, 9, 0), false).is_none()
            );
        }

        let folder = record(
            "folder",
            FILE_ACTION_ADDED.0,
            42,
            9,
            FILE_ATTRIBUTE_DIRECTORY.0,
        );
        let metadata = record(
            "folder",
            FILE_ACTION_MODIFIED.0,
            42,
            9,
            FILE_ATTRIBUTE_DIRECTORY.0,
        );
        assert_eq!(
            decode_leaf_names(&folder, true).unwrap()[0].identity,
            LeafNameChange {
                file: 42,
                parent: 9,
                action: LeafAction::Added
            }
        );
        assert!(decode_leaf_names(&metadata, true).unwrap().is_empty());
        assert!(decode_leaf_names(&metadata[..metadata.len() - 1], true).is_none());
    }

    #[test]
    fn extended_leaf_watch_delivers_ntfs_file_identity() {
        let root = std::env::temp_dir().join(format!("altove-leaf-watch-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("new.txt");
        let (send, receive) = flume::bounded(8);
        let watch = Watch::start_leaf_names(&root, move |batch| {
            let _ = send.try_send(batch);
        })
        .unwrap();
        let (_, parent) = super::super::local_directory::mft_scope_identity(&root).unwrap();
        fs::write(&file, []).unwrap();
        let identity = super::super::local_directory::file_id(&file).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut observed = false;
        while let Ok(batch) = receive.recv_deadline(deadline) {
            if batch.is_some_and(|items| {
                items.iter().any(|item| {
                    item.file == identity
                        && item.parent == parent
                        && item.action == LeafAction::Added
                })
            }) {
                observed = true;
                break;
            }
        }
        drop(watch);
        fs::remove_file(file).unwrap();
        fs::remove_dir(root).unwrap();
        assert!(
            observed,
            "the NTFS leaf notification must report stable file and parent IDs"
        );
    }

    #[test]
    fn filtered_watch_classifies_file_write_and_directory_creation() {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0.join("existing.txt"));
                let _ = fs::remove_dir(self.0.join("child"));
                let _ = fs::remove_dir(&self.0);
            }
        }
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "altove-filtered-watch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        fs::create_dir(&fixture.0).unwrap();
        let existing = fixture.0.join("existing.txt");
        fs::write(&existing, b"a").unwrap();
        let (send, receive) = flume::unbounded();
        let watch = Watch::start(&fixture.0, move |batch| {
            let _ = send.send(batch);
        })
        .unwrap();
        OpenOptions::new()
            .append(true)
            .open(&existing)
            .unwrap()
            .write_all(b"bc")
            .unwrap();
        fs::create_dir(fixture.0.join("child")).unwrap();

        let until = Instant::now() + Duration::from_secs(5);
        let mut write_only = false;
        let mut creation = false;
        while !write_only || !creation {
            let batch = receive
                .recv_deadline(until)
                .expect("watch did not report the fixture changes")
                .expect("the filtered watcher retired");
            for path in batch.paths {
                write_only |= !batch.subtree && path == Path::new("existing.txt");
                creation |= batch.subtree && path == Path::new("child");
            }
        }
        assert!(watch.drain());
    }
}

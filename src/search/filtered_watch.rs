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

use windows::{
    Win32::{
        Foundation::{ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0},
        Storage::FileSystem::{
            FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
            FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_ID_INFO, FILE_LIST_DIRECTORY,
            FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION,
            FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
            FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY, FILE_NOTIFY_CHANGE_SIZE,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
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
    #[cfg(feature = "search-perf")]
    directory_identity: (u64, [u8; 16]),
}

impl Watch {
    pub(super) fn start(
        root: &Path,
        emit: impl Fn(Option<ChangeBatch>) + Send + Sync + 'static,
    ) -> Option<Self> {
        let metadata = Subscription::open(
            root,
            FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_CREATION,
            false,
        )?;
        let structure = Subscription::open(
            root,
            FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_ATTRIBUTES
                | FILE_NOTIFY_CHANGE_SECURITY,
            true,
        )?;
        // The watches use different file objects so their filters and buffers
        // are independent. A rename during setup must not split the streams.
        let directory_identity = identity(&structure.file)?;
        if identity(&metadata.file)? != directory_identity {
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
                let mut requests = [metadata, structure].map(Pending::new);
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
            #[cfg(feature = "search-perf")]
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

    #[cfg(feature = "search-perf")]
    pub(super) fn watches_ntfs_directory(&self, (volume, file): (u64, u64)) -> bool {
        let (watched_volume, identifier) = self.directory_identity;
        watched_volume == volume
            && identifier[..8] == file.to_le_bytes()
            && identifier[8..] == [0; 8]
    }

    pub(super) fn drain(&self) -> bool {
        let Ok(_drain) = self.signals.drain.try_lock() else {
            return false;
        };
        if !self.signals.online.load(Ordering::Acquire) {
            return false;
        }
        // Readiness is sampled after the worker processes both ready completions.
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
}

impl Subscription {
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
        // Both allocations remain in place until completion or drained cancellation.
        let issued = unsafe {
            ReadDirectoryChangesW(
                HANDLE(self.subscription.file.as_raw_handle()),
                self.buffer.as_mut_ptr().cast(),
                size_of_val(self.buffer.as_ref()) as u32,
                true,
                self.subscription.filter,
                None,
                Some(self.request.as_mut()),
                None,
            )
        };
        self.active = match issued {
            Ok(()) => true,
            Err(error) => error.code() == ERROR_IO_PENDING.to_hresult(),
        };
        self.active
    }

    fn read(&mut self) -> Option<ChangeBatch> {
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
        decode(bytes, self.subscription.subtree)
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
    requests: &mut [Pending; 2],
    signals: &Signals,
    emit: &impl Fn(Option<ChangeBatch>),
) -> bool {
    let waits = [
        raw(&signals.stop),
        raw(&requests[0].subscription.completion),
        raw(&requests[1].subscription.completion),
        raw(&signals.check),
    ];
    loop {
        let result = unsafe { WaitForMultipleObjects(&waits, false, INFINITE) };
        match result.0.checked_sub(WAIT_OBJECT_0.0) {
            Some(0) => return true,
            Some(index @ (1 | 2)) => {
                let request = &mut requests[index as usize - 1];
                let Some(batch) = request.read() else {
                    return false;
                };
                if !request.arm() {
                    return false;
                }
                emit(Some(batch));
            }
            Some(3) => {
                // Both completion events have priority over the drain signal.
                if unsafe { SetEvent(raw(&signals.checked)) }.is_err() {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

pub(super) fn decode(mut bytes: &[u8], subtree: bool) -> Option<ChangeBatch> {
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
        let wide: Vec<_> = tail
            .get(..size)?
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
        batch.paths.push(PathBuf::from(OsString::from_wide(&wide)));
        batch.subtree |= action != FILE_ACTION_MODIFIED.0;
        if next == 0 {
            return Some(batch);
        }
        if next < header.len().checked_add(size)? || !next.is_multiple_of(4) {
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

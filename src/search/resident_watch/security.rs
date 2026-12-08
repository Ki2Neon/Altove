//! A separate Win32 security subscription distinguishes ACL changes from the
//! combined modification signal of the ordinary directory watcher.

use std::{
    ffi::OsString,
    fs::{self, File},
    mem::size_of_val,
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0},
        Storage::FileSystem::{
            FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
            FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
            FILE_NOTIFY_CHANGE_SECURITY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            ReadDirectoryChangesW,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Threading::{
                CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

use super::{Journal, relative, startup};

const DRAIN_TIMEOUT_MS: u32 = 350;

struct Signals {
    stop: OwnedHandle,
    check: OwnedHandle,
    checked: OwnedHandle,
}

pub(super) struct Watch {
    signals: Arc<Signals>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    pub(super) fn start(root: &Path, journal: Arc<Mutex<Journal>>) -> Option<Self> {
        let file = fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY.0)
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
        let signals = Arc::new(Signals {
            stop: event()?,
            check: event()?,
            checked: event()?,
        });
        let (started, ready) = flume::bounded(1);
        let root = root.to_owned();
        let worker_signals = signals.clone();
        let thread = thread::Builder::new()
            .name("altove-watch-security".into())
            .spawn(move || {
                super::super::lower_index_priority();
                maintain(file, &root, &journal, &worker_signals, started);
                journal.lock().unwrap().valid = false;
            })
            .ok()?;
        let watch = Self {
            signals,
            thread: Some(thread),
        };
        ready
            .recv_timeout(Duration::from_millis(u64::from(DRAIN_TIMEOUT_MS)))
            .ok()?;
        Some(watch)
    }

    pub(super) fn drain(&self) -> bool {
        // The worker handles a ready completion before acknowledging this check.
        unsafe {
            SetEvent(startup::raw(&self.signals.check)).is_ok()
                && WaitForSingleObject(startup::raw(&self.signals.checked), DRAIN_TIMEOUT_MS)
                    == WAIT_OBJECT_0
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = unsafe { SetEvent(startup::raw(&self.signals.stop)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn event() -> Option<OwnedHandle> {
    let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()).ok()? };
    Some(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn maintain(
    file: File,
    root: &Path,
    journal: &Mutex<Journal>,
    signals: &Signals,
    started: flume::Sender<()>,
) {
    let Some(completion) = event() else { return };
    let handle = HANDLE(file.as_raw_handle());
    let mut buffer = [0u32; 16 * 1024];
    let mut started = Some(started);
    let waits = [
        startup::raw(&signals.stop),
        startup::raw(&completion),
        startup::raw(&signals.check),
    ];
    loop {
        let mut request = OVERLAPPED {
            hEvent: startup::raw(&completion),
            ..OVERLAPPED::default()
        };
        // The request and buffer stay in place until completion or drained cancellation.
        let issued = unsafe {
            ReadDirectoryChangesW(
                handle,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                true,
                FILE_NOTIFY_CHANGE_SECURITY,
                None,
                Some(&mut request),
                None,
            )
        };
        if let Err(error) = issued
            && error.code() != ERROR_IO_PENDING.to_hresult()
        {
            return;
        }
        if let Some(started) = started.take() {
            let _ = started.send(());
        }
        loop {
            let result = unsafe { WaitForMultipleObjects(&waits, false, INFINITE) };
            if result.0 == WAIT_OBJECT_0.0 + 2 {
                let _ = unsafe { SetEvent(startup::raw(&signals.checked)) };
            } else if result.0 == WAIT_OBJECT_0.0 + 1 {
                break;
            } else {
                let mut transferred = 0;
                unsafe {
                    let _ = CancelIoEx(handle, Some(&request));
                    let _ = GetOverlappedResult(handle, &request, &mut transferred, true);
                }
                return;
            }
        }
        let mut bytes = 0u32;
        if unsafe { GetOverlappedResult(handle, &request, &mut bytes, false) }.is_err()
            || bytes == 0
            || bytes as usize > size_of_val(&buffer)
        {
            return;
        }
        // Every DWORD was initialized and the completed count is within this allocation.
        let data = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast(), bytes as usize) };
        let Some(paths) = decode(data) else { return };
        let mut journal = journal.lock().unwrap();
        for path in paths {
            if !super::super::catalogue::is_cache_path(&root.join(&path)) {
                journal.push(path, true);
            }
        }
    }
}

fn decode(mut bytes: &[u8]) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    loop {
        let (header, tail) = bytes.split_first_chunk::<12>()?;
        let next = u32::from_le_bytes(header[0..4].try_into().ok()?) as usize;
        let action = u32::from_le_bytes(header[4..8].try_into().ok()?);
        let size = u32::from_le_bytes(header[8..12].try_into().ok()?) as usize;
        if ![
            FILE_ACTION_ADDED,
            FILE_ACTION_MODIFIED,
            FILE_ACTION_REMOVED,
            FILE_ACTION_RENAMED_NEW_NAME,
            FILE_ACTION_RENAMED_OLD_NAME,
        ]
        .into_iter()
        .any(|known| known.0 == action)
            || size == 0
            || !size.is_multiple_of(2)
        {
            return None;
        }
        let wide: Vec<_> = tail
            .get(..size)?
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        if wide.contains(&0) {
            return None;
        }
        let path = PathBuf::from(OsString::from_wide(&wide));
        if !relative(&path) {
            return None;
        }
        paths.push(path);
        if next == 0 {
            return Some(paths);
        }
        if next < 12 + size || !next.is_multiple_of(4) {
            return None;
        }
        bytes = bytes.get(next..)?;
    }
}

#[cfg(test)]
#[test]
fn security_records_reject_invalid_offsets_and_absolute_names() {
    let record = |name: &str, next: u32| {
        let name: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        [
            next.to_le_bytes().as_slice(),
            FILE_ACTION_MODIFIED.0.to_le_bytes().as_slice(),
            (name.len() as u32).to_le_bytes().as_slice(),
            &name,
        ]
        .concat()
    };
    assert_eq!(decode(&record("子", 0)), Some(vec![PathBuf::from("子")]));
    assert!(decode(&record("子", 12)).is_none());
    assert!(decode(&record(r"C:\other", 0)).is_none());
}

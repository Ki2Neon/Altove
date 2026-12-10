//! One elevated search worker for an authenticated Altove window process.
//! The file system is always checked using that process's regular token before
//! a candidate path leaves the worker.

use std::{
    cell::Cell,
    collections::HashSet,
    ffi::{OsStr, OsString},
    io,
    iter::Peekable,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, HWND, LocalFree, WAIT_TIMEOUT},
        Security::{
            Authorization::ConvertSidToStringSidW, DuplicateTokenEx, GetTokenInformation,
            ImpersonateLoggedOnUser, RevertToSelf, SecurityImpersonation, TOKEN_ACCESS_MASK,
            TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY, TOKEN_USER, TokenImpersonation,
            TokenSessionId, TokenUser,
        },
        Storage::FileSystem::{ReadFile, WriteFile},
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateGuid, CoInitializeEx,
                CoUninitialize,
            },
            Pipes::{
                ConnectNamedPipe, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
                PeekNamedPipe,
            },
            Threading::{
                GetCurrentProcess, GetProcessId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
                WaitForSingleObject,
            },
        },
        UI::{
            Shell::{
                SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
                ShellExecuteExW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::{
    browser::{EntryKind, ListingOptions},
    search::{
        Filter, INDEX_MEMORY_PRESETS_MIB, MAX_DISK_INDEX_GIB, Options, RESULT_LIMIT, disk_index,
    },
    startup,
};

use super::{PrepareError, indexed, native, verification::ExactMatch};

const WORKER: &str = "--search-mft-worker";
const READY: &[u8; 4] = b"MFR8";
const QUERY: &[u8; 4] = b"MFQ8";
const CLEAR: &[u8; 4] = b"MFC8";
const CANCEL: &[u8; 4] = b"MFX8";
const QUERY_POLL: Duration = Duration::from_millis(2);
const PREPARE_POLL: Duration = Duration::from_millis(25);
const CANCEL_GRACE: Duration = Duration::from_millis(250);
const END: u8 = 0;
#[cfg(any(test, feature = "search-perf"))]
const EXACT_COMPLETE: u8 = 4;
const EXACT_PREPARED: u8 = 3;
const INDEX_COMPLETE: u8 = 5;
const INDEX_PREPARE_FAILED: u8 = 6;
#[cfg(any(test, feature = "search-perf"))]
const EXACT_REQUEST: u8 = 1 << 3;
#[cfg(any(test, feature = "search-perf"))]
const PREPARE_EXACT_REQUEST: u8 = 2 << 3;
#[cfg(any(test, feature = "search-perf"))]
const PREPARED_EXACT_REQUEST: u8 = 3 << 3;
const INDEX_REQUEST: u8 = 4 << 3;
const PREPARE_INDEX_REQUEST: u8 = 5 << 3;
const INDEX_PATH_REQUEST: u8 = 6 << 3;
const MIB: u64 = 1_024 * 1_024;
pub(super) const INDEX_BUILD_TIME: Duration = Duration::from_secs(10 * 60);
const MAX_PATH_UNITS: usize = 32_767;
const MAX_LITERAL_BYTES: usize = 16 * 1_024;
const INDEX_QUERY_TIME: Duration = Duration::from_secs(60);
const FILTER_HEADER: usize = 6;
const MAX_FILTER_BYTES: usize = 1_024;
const REQUEST_HEADER: usize = QUERY.len() + 5 + 2 * size_of::<u32>();
const MAX_WATCH_STAMP: usize = 512;
const MAX_REQUEST_BYTES: usize =
    REQUEST_HEADER + MAX_PATH_UNITS * 2 + MAX_LITERAL_BYTES + FILTER_HEADER + MAX_FILTER_BYTES;
#[cfg(any(test, feature = "search-perf"))]
const MAX_REPLY_BYTES: usize = 1 + MAX_PATH_UNITS * 2;
#[cfg(test)]
const EXACT_REPLY_HEADER: usize = 1 + size_of::<u16>();
const EXACT_MATCH_HEADER: usize = size_of::<u16>() + 2 * size_of::<u64>();
const INDEX_REPLY_HEADER: usize = 2 + size_of::<u32>();
const MAX_INDEX_REPLY_BYTES: usize = INDEX_REPLY_HEADER
    + size_of::<u16>()
    + RESULT_LIMIT * (EXACT_MATCH_HEADER + MAX_PATH_UNITS * size_of::<u16>());
const PREPARE_ERRORS: [PrepareError; 10] = [
    PrepareError::Interrupted,
    PrepareError::Busy,
    PrepareError::Scope,
    PrepareError::Volume,
    PrepareError::Watch,
    PrepareError::Journal,
    PrepareError::Layout,
    PrepareError::Storage,
    PrepareError::Memory,
    PrepareError::Transport,
];
const READY_TIMEOUT_MS: u32 = 5_000;
#[cfg(feature = "search-perf")]
const EXACT_REQUEST_TIME: Duration = Duration::from_millis(825);
#[cfg(feature = "search-perf")]
const PREPARE_EXACT_TIME: Duration = Duration::from_secs(30);

static EPOCH: AtomicU64 = AtomicU64::new(0);
static CONNECTING: AtomicBool = AtomicBool::new(false);
static SESSION: Mutex<Option<Arc<Session>>> = Mutex::new(None);

struct Session {
    pipe: OwnedHandle,
    child: OwnedHandle,
    epoch: u64,
    exchange: Mutex<()>,
    usable: AtomicBool,
}

impl Session {
    fn active(&self) -> bool {
        if !self.usable.load(Ordering::Acquire) {
            return false;
        }
        self.epoch == EPOCH.load(Ordering::Acquire)
            && unsafe { WaitForSingleObject(startup::raw(&self.child), 0) } == WAIT_TIMEOUT
    }

    fn single_reply<T>(
        &self,
        request: &[u8],
        stop: &impl Fn() -> bool,
        reply: &mut [u8],
        deadline: Instant,
        decode: impl FnOnce(&[u8]) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let Ok(_exchange) = self.exchange.try_lock() else {
            return Ok(None);
        };
        if stop() || !self.active() {
            return Ok(None);
        }
        let Some(write_timeout) = remaining_timeout_ms(Instant::now(), deadline) else {
            return Ok(None);
        };
        let pipe = startup::raw(&self.pipe);
        let result = (|| {
            let written = startup::overlapped(pipe, Some(write_timeout), |state| unsafe {
                WriteFile(pipe, Some(request), None, Some(state))
            })?;
            if written != request.len() {
                return Err(io::ErrorKind::WriteZero.into());
            }
            let read_timeout =
                remaining_timeout_ms(Instant::now(), deadline).ok_or(io::ErrorKind::TimedOut)?;
            let size = startup::overlapped(pipe, Some(read_timeout), |state| unsafe {
                ReadFile(pipe, Some(&mut *reply), None, Some(state))
            })?;
            decode(reply.get(..size).ok_or_else(protocol_error)?)
        })();
        if result.is_err() {
            // Keep other owners from reading a late reply after an incomplete exchange.
            self.usable.store(false, Ordering::Release);
        }
        let result = result?;
        if stop() || Instant::now() >= deadline || !self.active() {
            return Ok(None);
        }
        Ok(Some(result))
    }

    fn cancellable_reply<T>(
        &self,
        request: &[u8],
        stop: &dyn Fn() -> bool,
        reply_limit: usize,
        deadline: Instant,
        poll: Duration,
        decode: impl Fn(&[u8]) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let Ok(_exchange) = self.exchange.try_lock() else {
            return Ok(None);
        };
        if stop() || !self.active() || Instant::now() >= deadline {
            return Ok(None);
        }
        let pipe = startup::raw(&self.pipe);
        let result = (|| {
            write_index_frame(pipe, request)?;
            loop {
                if let Some(reply) = try_index_reply(pipe, reply_limit, &decode)? {
                    return Ok(if stop() || Instant::now() >= deadline {
                        None
                    } else {
                        Some(reply)
                    });
                }
                if stop() || Instant::now() >= deadline {
                    write_index_frame(pipe, CANCEL)?;
                    let drain_by = Instant::now() + CANCEL_GRACE;
                    while Instant::now() < drain_by {
                        if try_index_reply(pipe, reply_limit, &decode)?.is_some() {
                            return Ok(None);
                        }
                        std::thread::sleep(QUERY_POLL);
                    }
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(poll);
            }
        })();
        if result.is_err() {
            self.usable.store(false, Ordering::Release);
        }
        result
    }
}

fn try_index_reply<T>(
    pipe: HANDLE,
    limit: usize,
    decode: &impl Fn(&[u8]) -> io::Result<T>,
) -> io::Result<Option<T>> {
    let mut length = 0;
    // This is a message-mode pipe with one reader holding the exchange lock.
    // Peek obtains the next frame length without consuming it.
    unsafe { PeekNamedPipe(pipe, None, 0, None, None, Some(&mut length))? };
    let length = length as usize;
    if length == 0 {
        return Ok(None);
    }
    if length > limit {
        return Err(protocol_error());
    }
    let mut frame = vec![0; length];
    if startup::read(pipe, &mut frame)? != length {
        return Err(protocol_error());
    }
    decode(&frame).map(Some)
}

fn pipe_ready(pipe: HANDLE) -> io::Result<bool> {
    let mut available = 0;
    unsafe {
        PeekNamedPipe(pipe, None, 0, None, Some(&mut available), None)?;
    }
    Ok(available > 0)
}

fn write_index_frame(pipe: HANDLE, frame: &[u8]) -> io::Result<()> {
    let written = startup::overlapped(pipe, Some(100), |state| unsafe {
        WriteFile(pipe, Some(frame), None, Some(state))
    })?;
    if written == frame.len() {
        Ok(())
    } else {
        Err(io::ErrorKind::WriteZero.into())
    }
}

fn remaining_timeout_ms(now: Instant, deadline: Instant) -> Option<u32> {
    const MAX_FINITE_TIMEOUT: u32 = u32::MAX - 1;
    let remaining = deadline.checked_duration_since(now)?;
    (!remaining.is_zero())
        .then_some(remaining.as_millis().min(u128::from(MAX_FINITE_TIMEOUT)) as u32)
}

pub(in crate::search) fn request_access(owner: isize) -> bool {
    let epoch = EPOCH.load(Ordering::Acquire);
    if available() {
        return true;
    }
    if CONNECTING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let result = std::thread::Builder::new()
        .name("altove-mft-elevation".into())
        .spawn(move || connect(owner, epoch))
        .ok()
        .and_then(|thread| thread.join().ok())
        .and_then(Result::ok)
        .is_some_and(|session| {
            let mut current = SESSION.lock().unwrap_or_else(|error| error.into_inner());
            if session.active() {
                *current = Some(Arc::new(session));
                true
            } else {
                false
            }
        });
    CONNECTING.store(false, Ordering::Release);
    result
}

fn current_session() -> Option<Arc<Session>> {
    let mut session = SESSION.lock().unwrap_or_else(|error| error.into_inner());
    if session.as_ref().is_some_and(|session| !session.active()) {
        *session = None;
    }
    session.clone()
}

pub(in crate::search) fn available() -> bool {
    native::is_elevated() || current_session().is_some()
}

pub(in crate::search) fn release_access() {
    EPOCH.fetch_add(1, Ordering::AcqRel);
    let retired = SESSION
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    drop(retired);
}

pub(super) fn prepare_indexed(
    root: &Path,
    options: ListingOptions,
    stamp: &[u8],
    stop: &dyn Fn() -> bool,
) -> Result<(), PrepareError> {
    let session = current_session().ok_or(PrepareError::Transport)?;
    let mut request = encode_request(
        root,
        "",
        false,
        options,
        indexed::memory_mib(),
        QueryKind::PrepareIndex,
    )
    .ok_or(PrepareError::Volume)?;
    if stamp.len() > MAX_WATCH_STAMP {
        return Err(PrepareError::Watch);
    }
    request.extend_from_slice(stamp);
    match session.cancellable_reply(
        &request,
        stop,
        2,
        Instant::now() + INDEX_BUILD_TIME + Duration::from_secs(1),
        PREPARE_POLL,
        decode_index_prepare_reply,
    ) {
        Ok(Some(prepared)) if session.active() => prepared,
        Ok(None) if session.active() => Err(if stop() {
            PrepareError::Interrupted
        } else {
            PrepareError::Busy
        }),
        _ => {
            retire_session(&session);
            Err(PrepareError::Transport)
        }
    }
}

pub(super) fn clear_index() -> io::Result<()> {
    let session = current_session().ok_or_else(permission_error)?;
    let reply = session.single_reply(
        CLEAR,
        &|| false,
        &mut [0],
        Instant::now() + Duration::from_secs(5),
        decode_prepare_reply,
    )?;
    match reply {
        Some(true) => Ok(()),
        Some(false) => Err(io::Error::other("MFT 索引を消去できません")),
        None => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "MFT 索引は別の処理で使用中",
        )),
    }
}

pub(super) fn indexed_candidate(
    root: &Path,
    listing: ListingOptions,
    spec: indexed::Query<'_>,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
) -> Option<indexed::CandidateResults> {
    let session = current_session()?;
    let request = encode_index_request(root, listing, spec, indexed::memory_mib())?;
    match session.cancellable_reply(
        &request,
        stop,
        MAX_INDEX_REPLY_BYTES,
        deadline,
        QUERY_POLL,
        decode_index_reply,
    ) {
        Ok(result) if session.active() => result.flatten(),
        _ => {
            retire_session(&session);
            None
        }
    }
}

fn encode_index_request(
    root: &Path,
    listing: ListingOptions,
    spec: indexed::Query<'_>,
    memory: u32,
) -> Option<Vec<u8>> {
    let kind = if spec.path {
        QueryKind::IndexPath
    } else {
        QueryKind::Index
    };
    let mut request = encode_request(
        root,
        spec.text,
        !spec.options.match_case,
        listing,
        memory,
        kind,
    )?;
    let extension = spec.filter.extension.as_deref().unwrap_or_default();
    if extension.len() > MAX_FILTER_BYTES || extension.contains('\0') {
        return None;
    }
    let flags = u8::from(spec.nested)
        | (u8::from(spec.options.regex) << 1)
        | (u8::from(spec.options.whole_word) << 2);
    let kind = match spec.filter.kind {
        None => 0,
        Some(EntryKind::Directory) => 1,
        Some(EntryKind::File) => 2,
        Some(EntryKind::Other) => 3,
    };
    request.extend_from_slice(&[flags, kind]);
    request.extend_from_slice(&spec.filter.required_attributes.to_le_bytes());
    request.extend_from_slice(extension.as_bytes());
    Some(request)
}

fn decode_index_filter(bytes: &[u8]) -> Option<(Options, Filter, bool)> {
    let (header, extension) = bytes.split_first_chunk::<FILTER_HEADER>()?;
    let [flags, kind, a, b, c, d] = *header;
    if flags & !7 != 0 || extension.len() > MAX_FILTER_BYTES || extension.contains(&0) {
        return None;
    }
    let extension = std::str::from_utf8(extension).ok()?;
    Some((
        Options {
            match_case: false,
            regex: flags & 2 != 0,
            whole_word: flags & 4 != 0,
        },
        Filter {
            extension: (!extension.is_empty()).then(|| extension.to_owned()),
            kind: match kind {
                0 => None,
                1 => Some(EntryKind::Directory),
                2 => Some(EntryKind::File),
                3 => Some(EntryKind::Other),
                _ => return None,
            },
            required_attributes: u32::from_le_bytes([a, b, c, d]),
        },
        flags & 1 != 0,
    ))
}

fn retire_session(session: &Arc<Session>) {
    let mut current = SESSION.lock().unwrap_or_else(|error| error.into_inner());
    if current
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, session))
    {
        *current = None;
    }
}

fn connect(owner: isize, epoch: u64) -> io::Result<Session> {
    let gui = unsafe { GetCurrentProcess() };
    let identity = Identity::of(&open_token(gui, TOKEN_QUERY)?)?;
    let nonce = format!("{:032x}", unsafe { CoCreateGuid()? }.to_u128());
    let pipe = startup::create_server(&wide(pipe_name(&nonce)), &identity.sid)?;

    // ShellExecuteEx may use shell COM extensions. This is a dedicated
    // background thread and never a search request or preference-load path.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.ok()?;
    let _com = Apartment;
    let file = wide(std::env::current_exe()?);
    let verb = wide("runas");
    let args = wide(format!("{WORKER} {} {nonce}", std::process::id()));
    let mut execute = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: HWND(owner as *mut _),
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    if epoch != EPOCH.load(Ordering::Acquire) {
        return Err(permission_error());
    }
    unsafe { ShellExecuteExW(&mut execute)? };
    if execute.hProcess.is_invalid() {
        return Err(protocol_error());
    }
    let child = unsafe { OwnedHandle::from_raw_handle(execute.hProcess.0) };
    if epoch != EPOCH.load(Ordering::Acquire) {
        return Err(permission_error());
    }
    let connection = startup::overlapped(
        startup::raw(&pipe),
        Some(READY_TIMEOUT_MS),
        |state| unsafe { ConnectNamedPipe(startup::raw(&pipe), Some(state)) },
    );
    if let Err(error) = connection
        && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
    {
        return Err(error.into());
    }
    let mut client = 0;
    unsafe { GetNamedPipeClientProcessId(startup::raw(&pipe), &mut client)? };
    let mut greeting = [0; READY.len()];
    if client == 0
        || client != unsafe { GetProcessId(startup::raw(&child)) }
        || startup::read(startup::raw(&pipe), &mut greeting)? != READY.len()
        || &greeting != READY
    {
        return Err(permission_error());
    }
    Ok(Session {
        pipe,
        child,
        epoch,
        exchange: Mutex::new(()),
        usable: AtomicBool::new(true),
    })
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(in crate::search) fn run_worker(
    arguments: &mut Peekable<impl Iterator<Item = OsString>>,
) -> bool {
    if arguments.peek().is_none_or(|argument| argument != WORKER) {
        return false;
    }
    arguments.next();
    let parent = arguments
        .next()
        .and_then(|arg| arg.to_str()?.parse::<u32>().ok());
    let nonce = arguments.next().and_then(|arg| arg.into_string().ok());
    if let (Some(parent), Some(nonce)) = (parent, nonce)
        && parent != 0
        && nonce.len() == 32
        && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
        && arguments.next().is_none()
        && native::is_elevated()
    {
        let _ = serve(parent, &nonce);
    }
    true
}

fn serve(parent: u32, nonce: &str) -> io::Result<()> {
    let pipe = startup::open_client(&wide(pipe_name(nonce)))?;
    let pipe_handle = startup::raw(&pipe);
    let mut server = 0;
    unsafe { GetNamedPipeServerProcessId(pipe_handle, &mut server)? };
    if server != parent {
        return Err(permission_error());
    }
    let process = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            parent,
        )?
    };
    let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
    let gui = startup::raw(&process);
    let gui_token = open_token(gui, TOKEN_DUPLICATE | TOKEN_QUERY)?;
    let own_token = open_token(unsafe { GetCurrentProcess() }, TOKEN_QUERY)?;
    if Identity::of(&gui_token)? != Identity::of(&own_token)?
        || process_image(gui)?.canonicalize()? != std::env::current_exe()?.canonicalize()?
        || unsafe { WaitForSingleObject(gui, 0) } != WAIT_TIMEOUT
    {
        return Err(permission_error());
    }
    let gui_token = impersonation_token(&gui_token)?;
    startup::write(pipe_handle, READY)?;

    let mut buffer = vec![0; MAX_REQUEST_BYTES];
    loop {
        // Idle workers are owned by the open connection. Closing the GUI
        // end, including on a process crash, releases this request wait.
        let length = startup::overlapped(pipe_handle, None, |state| unsafe {
            ReadFile(pipe_handle, Some(&mut buffer), None, Some(state))
        })?;
        let frame = buffer.get(..length).ok_or_else(protocol_error)?;
        if frame == CANCEL {
            continue;
        }
        if frame == CLEAR {
            indexed::clear();
            let cleared = indexed::clear_storage().is_ok();
            startup::write(pipe_handle, &[if cleared { EXACT_PREPARED } else { END }])?;
            continue;
        }
        let request = decode_request(frame).ok_or_else(protocol_error)?;
        serve_query(pipe_handle, gui, &gui_token, request)?;
    }
}

fn serve_query(
    pipe: HANDLE,
    gui: HANDLE,
    token: &OwnedHandle,
    request: Request<'_>,
) -> io::Result<()> {
    let wait = match request.kind {
        #[cfg(test)]
        QueryKind::Preview => INDEX_QUERY_TIME,
        QueryKind::Index | QueryKind::IndexPath => INDEX_QUERY_TIME,
        QueryKind::PrepareIndex => INDEX_BUILD_TIME,
        #[cfg(feature = "search-perf")]
        QueryKind::Exact | QueryKind::PreparedExact => EXACT_REQUEST_TIME,
        #[cfg(feature = "search-perf")]
        QueryKind::PrepareExact => PREPARE_EXACT_TIME,
    };
    let deadline = Instant::now() + wait;
    let cancel_poll = match request.kind {
        QueryKind::Index | QueryKind::IndexPath => Some(QUERY_POLL),
        QueryKind::PrepareIndex => Some(PREPARE_POLL),
        #[cfg(any(test, feature = "search-perf"))]
        _ => None,
    };
    let next_poll = Cell::new(Instant::now());
    let cancelled = Cell::new(false);
    let stop = || {
        let now = Instant::now();
        if now >= deadline
            || cancelled.get()
            || unsafe { WaitForSingleObject(gui, 0) } != WAIT_TIMEOUT
        {
            return true;
        }
        if let Some(interval) = cancel_poll
            && now >= next_poll.get()
        {
            next_poll.set(now + interval);
            cancelled.set(pipe_ready(pipe).unwrap_or(true));
        }
        cancelled.get()
    };
    if request.kind == QueryKind::PrepareIndex {
        let prepared = indexed::prepare(
            &request.root,
            indexed::Budget {
                memory: request.resident_budget,
                disk: request.disk_budget,
            },
            request.watch_stamp,
            &stop,
            token,
        );
        return startup::write(
            pipe,
            &encode_index_prepare_reply(if stop() {
                Err(PrepareError::Interrupted)
            } else {
                prepared
            }),
        );
    }
    if matches!(request.kind, QueryKind::Index | QueryKind::IndexPath) {
        let result = indexed::query(
            &request.root,
            request.options,
            indexed::Query {
                text: request.literal,
                options: request.query_options,
                filter: &request.filter,
                path: request.kind == QueryKind::IndexPath,
                nested: request.nested,
            },
            indexed::Budget {
                memory: request.resident_budget,
                disk: request.disk_budget,
            },
            &stop,
            token,
        );
        let reply = encode_index_reply(if stop() { None } else { result.as_ref() });
        return startup::write(pipe, &reply);
    }
    #[cfg(feature = "search-perf")]
    if request.kind == QueryKind::PrepareExact {
        let prepared = super::exact::prepare(&request.root, request.resident_budget, &stop, token);
        return startup::write(
            pipe,
            &[if prepared && !stop() {
                EXACT_PREPARED
            } else {
                END
            }],
        );
    }
    #[cfg(feature = "search-perf")]
    if matches!(request.kind, QueryKind::Exact | QueryKind::PreparedExact) {
        let complete = if request.kind == QueryKind::Exact {
            super::exact::complete
        } else {
            super::exact::complete_prepared
        };
        let result = complete(
            &request.root,
            request.options,
            request.literal,
            request.ignore_case,
            &stop,
            token,
        );
        let reply = encode_exact_reply(if stop() { None } else { result.as_deref() });
        return startup::write(pipe, &reply);
    }
    Err(protocol_error())
}

fn decode_prepare_reply(frame: &[u8]) -> io::Result<bool> {
    match frame {
        [END] => Ok(false),
        [EXACT_PREPARED] => Ok(true),
        _ => Err(protocol_error()),
    }
}

fn encode_index_prepare_reply(result: Result<(), PrepareError>) -> Vec<u8> {
    match result {
        Ok(()) => vec![EXACT_PREPARED],
        Err(error) => {
            let index = PREPARE_ERRORS
                .iter()
                .position(|&issue| issue == error)
                .unwrap();
            vec![INDEX_PREPARE_FAILED, index as u8]
        }
    }
}

fn decode_index_prepare_reply(frame: &[u8]) -> io::Result<Result<(), PrepareError>> {
    match frame {
        [EXACT_PREPARED] => Ok(Ok(())),
        [INDEX_PREPARE_FAILED, index] => PREPARE_ERRORS
            .get(usize::from(*index))
            .copied()
            .map(Err)
            .ok_or_else(protocol_error),
        _ => Err(protocol_error()),
    }
}

fn encode_index_reply(result: Option<&indexed::CandidateResults>) -> Vec<u8> {
    let Some(result) = result else {
        return vec![END];
    };
    let count = u32::try_from(result.unverified).unwrap_or(u32::MAX);
    let mut header = [0; INDEX_REPLY_HEADER];
    header[0] = INDEX_COMPLETE;
    header[1] = u8::from(result.changed);
    header[2..].copy_from_slice(&count.to_le_bytes());
    encode_matches(&header, &result.hits, MAX_INDEX_REPLY_BYTES)
}

fn decode_index_reply(frame: &[u8]) -> io::Result<Option<indexed::CandidateResults>> {
    if frame == [END] {
        return Ok(None);
    }
    if frame.len() > MAX_INDEX_REPLY_BYTES {
        return Err(protocol_error());
    }
    let (header, rows) = frame
        .split_first_chunk::<INDEX_REPLY_HEADER>()
        .ok_or_else(protocol_error)?;
    let [INDEX_COMPLETE, changed @ 0..=1, unverified @ ..] = *header else {
        return Err(protocol_error());
    };
    Ok(Some(indexed::CandidateResults {
        hits: decode_matches(rows)?,
        unverified: u32::from_le_bytes(unverified) as usize,
        changed: changed != 0,
    }))
}

#[cfg(any(test, feature = "search-perf"))]
fn encode_exact_reply(result: Option<&[ExactMatch]>) -> Vec<u8> {
    match result {
        None => vec![END],
        Some(matches) => encode_matches(&[EXACT_COMPLETE], matches, MAX_REPLY_BYTES),
    }
}

fn encode_matches(header: &[u8], matches: &[ExactMatch], max_bytes: usize) -> Vec<u8> {
    if matches.len() > RESULT_LIMIT {
        return vec![END];
    }
    let mut seen = HashSet::with_capacity(matches.len());
    let mut lengths = [0; RESULT_LIMIT];
    let mut bytes = header.len() + size_of::<u16>();
    for (item, length) in matches.iter().zip(&mut lengths) {
        let path = &item.relative;
        let units = path.as_os_str().encode_wide().count();
        if item.parent_ref == 0
            || item.file_ref == 0
            || units > MAX_PATH_UNITS
            || !valid_relative(path)
            || !seen.insert(path.as_path())
        {
            return vec![END];
        }
        bytes += EXACT_MATCH_HEADER + units * size_of::<u16>();
        if bytes > max_bytes {
            return vec![END];
        }
        *length = units as u16;
    }

    let mut frame = Vec::with_capacity(bytes);
    frame.extend_from_slice(header);
    frame.extend_from_slice(&(matches.len() as u16).to_le_bytes());
    for (item, length) in matches.iter().zip(lengths) {
        frame.extend_from_slice(&length.to_le_bytes());
        frame.extend_from_slice(&item.parent_ref.to_le_bytes());
        frame.extend_from_slice(&item.file_ref.to_le_bytes());
        frame.extend(
            item.relative
                .as_os_str()
                .encode_wide()
                .flat_map(u16::to_le_bytes),
        );
    }
    frame
}

#[cfg(any(test, feature = "search-perf"))]
fn decode_exact_reply(frame: &[u8]) -> io::Result<Option<Vec<ExactMatch>>> {
    if frame == [END] {
        return Ok(None);
    }
    let [EXACT_COMPLETE, body @ ..] = frame else {
        return Err(protocol_error());
    };
    if frame.len() > MAX_REPLY_BYTES {
        return Err(protocol_error());
    }
    decode_matches(body).map(Some)
}

fn decode_matches(body: &[u8]) -> io::Result<Vec<ExactMatch>> {
    let (count, mut body) = body.split_first_chunk::<2>().ok_or_else(protocol_error)?;
    let count = usize::from(u16::from_le_bytes(*count));
    if count > RESULT_LIMIT {
        return Err(protocol_error());
    }
    let mut seen = HashSet::with_capacity(count);
    let mut matches = Vec::with_capacity(count);
    for _ in 0..count {
        let (length, rest) = body.split_first_chunk::<2>().ok_or_else(protocol_error)?;
        let (parent_ref, rest) = rest.split_first_chunk::<8>().ok_or_else(protocol_error)?;
        let (file_ref, rest) = rest.split_first_chunk::<8>().ok_or_else(protocol_error)?;
        let length = usize::from(u16::from_le_bytes(*length));
        let parent_ref = u64::from_le_bytes(*parent_ref);
        let file_ref = u64::from_le_bytes(*file_ref);
        let (name, rest) = rest
            .split_at_checked(length * 2)
            .ok_or_else(protocol_error)?;
        if parent_ref == 0 || file_ref == 0 || !seen.insert(name) {
            return Err(protocol_error());
        }
        let relative = decode_path(name)
            .filter(|path| valid_relative(path))
            .ok_or_else(protocol_error)?;
        matches.push(ExactMatch {
            relative,
            parent_ref,
            file_ref,
        });
        body = rest;
    }
    if !body.is_empty() {
        return Err(protocol_error());
    }
    Ok(matches)
}

fn open_token(process: HANDLE, rights: TOKEN_ACCESS_MASK) -> io::Result<OwnedHandle> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, rights, &mut token)? };
    Ok(unsafe { OwnedHandle::from_raw_handle(token.0) })
}

pub(super) fn audit_token() -> io::Result<OwnedHandle> {
    use windows::Win32::Security::{
        TOKEN_ELEVATION_TYPE, TOKEN_LINKED_TOKEN, TokenElevationType, TokenElevationTypeLimited,
        TokenLinkedToken,
    };

    let current = open_token(unsafe { GetCurrentProcess() }, TOKEN_QUERY)?;
    let mut link = TOKEN_LINKED_TOKEN::default();
    let mut size = 0;
    unsafe {
        GetTokenInformation(
            startup::raw(&current),
            TokenLinkedToken,
            Some((&raw mut link).cast()),
            size_of::<TOKEN_LINKED_TOKEN>() as u32,
            &mut size,
        )?;
    }
    if link.LinkedToken.is_invalid() {
        return Err(permission_error());
    }
    let linked = unsafe { OwnedHandle::from_raw_handle(link.LinkedToken.0) };
    if size as usize != size_of::<TOKEN_LINKED_TOKEN>()
        || Identity::of(&current)? != Identity::of(&linked)?
    {
        return Err(permission_error());
    }
    let mut kind = TOKEN_ELEVATION_TYPE::default();
    unsafe {
        GetTokenInformation(
            startup::raw(&linked),
            TokenElevationType,
            Some((&raw mut kind).cast()),
            size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut size,
        )?;
    }
    if size as usize != size_of::<TOKEN_ELEVATION_TYPE>() || kind != TokenElevationTypeLimited {
        return Err(permission_error());
    }
    impersonation_token(&linked)
}

pub(super) fn with_impersonation<T>(
    token: &OwnedHandle,
    work: impl FnOnce() -> T,
) -> io::Result<T> {
    let _impersonation = Impersonation::new(token)?;
    Ok(work())
}

#[cfg(feature = "search-perf")]
pub(super) use with_impersonation as with_audit_token;

fn impersonation_token(parent: &OwnedHandle) -> io::Result<OwnedHandle> {
    let mut token = HANDLE::default();
    unsafe {
        DuplicateTokenEx(
            startup::raw(parent),
            TOKEN_QUERY | TOKEN_IMPERSONATE,
            None,
            SecurityImpersonation,
            TokenImpersonation,
            &mut token,
        )?;
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(token.0) })
}

struct Impersonation;

impl Impersonation {
    fn new(token: &OwnedHandle) -> io::Result<Self> {
        unsafe { ImpersonateLoggedOnUser(startup::raw(token))? };
        Ok(Self)
    }
}

impl Drop for Impersonation {
    fn drop(&mut self) {
        if unsafe { RevertToSelf() }.is_err() {
            // Never make another privileged request with an unknown token.
            std::process::abort();
        }
    }
}

#[derive(PartialEq, Eq)]
struct Identity {
    sid: String,
    session: u32,
}

impl Identity {
    fn of(token: &OwnedHandle) -> io::Result<Self> {
        let token = startup::raw(token);
        let mut size = 0;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut size) };
        if !(size_of::<TOKEN_USER>()..=65_536).contains(&(size as usize)) {
            return Err(permission_error());
        }
        let mut buffer = vec![0_usize; (size as usize).div_ceil(size_of::<usize>())];
        let mut session = 0_u32;
        let mut sid = PWSTR::null();
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                size,
                &mut size,
            )?;
            GetTokenInformation(
                token,
                TokenSessionId,
                Some((&raw mut session).cast()),
                size_of::<u32>() as u32,
                &mut size,
            )?;
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
            let text = sid.to_string().map_err(io::Error::other);
            let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
            Ok(Self {
                sid: text?,
                session,
            })
        }
    }
}

fn process_image(process: HANDLE) -> io::Result<PathBuf> {
    let mut wide = vec![0_u16; MAX_PATH_UNITS + 1];
    let mut length = wide.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(wide.as_mut_ptr()),
            &mut length,
        )?;
    }
    Ok(PathBuf::from(OsString::from_wide(&wide[..length as usize])))
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

fn pipe_name(nonce: &str) -> String {
    format!(r"\\.\pipe\Altove-Mft-{nonce}")
}

fn protocol_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid MFT search message")
}

fn permission_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "unrecognized MFT search peer",
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryKind {
    #[cfg(test)]
    Preview,
    Index,
    IndexPath,
    PrepareIndex,
    #[cfg(feature = "search-perf")]
    Exact,
    #[cfg(feature = "search-perf")]
    PrepareExact,
    #[cfg(feature = "search-perf")]
    PreparedExact,
}

impl QueryKind {
    fn from_flags(flags: u8) -> Option<Self> {
        match flags & !7 {
            #[cfg(test)]
            0 => Some(Self::Preview),
            INDEX_REQUEST => Some(Self::Index),
            INDEX_PATH_REQUEST => Some(Self::IndexPath),
            PREPARE_INDEX_REQUEST => Some(Self::PrepareIndex),
            #[cfg(feature = "search-perf")]
            EXACT_REQUEST => Some(Self::Exact),
            #[cfg(feature = "search-perf")]
            PREPARE_EXACT_REQUEST => Some(Self::PrepareExact),
            #[cfg(feature = "search-perf")]
            PREPARED_EXACT_REQUEST => Some(Self::PreparedExact),
            _ => None,
        }
    }

    fn flag(self) -> u8 {
        match self {
            #[cfg(test)]
            Self::Preview => 0,
            Self::Index => INDEX_REQUEST,
            Self::IndexPath => INDEX_PATH_REQUEST,
            Self::PrepareIndex => PREPARE_INDEX_REQUEST,
            #[cfg(feature = "search-perf")]
            Self::Exact => EXACT_REQUEST,
            #[cfg(feature = "search-perf")]
            Self::PrepareExact => PREPARE_EXACT_REQUEST,
            #[cfg(feature = "search-perf")]
            Self::PreparedExact => PREPARED_EXACT_REQUEST,
        }
    }

    fn valid_body(self, literal: &str, resident_budget: usize, ignore_case: bool) -> bool {
        match self {
            #[cfg(test)]
            Self::Preview => !literal.is_empty() && !literal.contains('\0'),
            Self::Index | Self::IndexPath => resident_budget > 0 && !literal.contains('\0'),
            Self::PrepareIndex => literal.is_empty() && resident_budget > 0 && !ignore_case,
            #[cfg(feature = "search-perf")]
            Self::Exact | Self::PreparedExact => resident_budget == 0 && valid_exact_term(literal),
            #[cfg(feature = "search-perf")]
            Self::PrepareExact => literal.is_empty() && resident_budget > 0 && !ignore_case,
        }
    }
}

struct Request<'a> {
    root: PathBuf,
    literal: &'a str,
    #[cfg(any(test, feature = "search-perf"))]
    ignore_case: bool,
    options: ListingOptions,
    resident_budget: usize,
    kind: QueryKind,
    disk_budget: u64,
    watch_stamp: &'a [u8],
    query_options: Options,
    filter: Filter,
    nested: bool,
}

pub(super) fn resident_budget_bytes(mib: u32) -> Option<usize> {
    const MAX_MIB: u32 = INDEX_MEMORY_PRESETS_MIB[INDEX_MEMORY_PRESETS_MIB.len() - 1];
    // The authenticated GUI sends this sentinel for the user's unlimited
    // setting. Builders grow with actual rows, and I/O buffers and disk quota
    // retain their independent bounds.
    if mib == u32::MAX {
        return Some(usize::MAX);
    }
    if mib > MAX_MIB {
        return None;
    }
    usize::try_from(mib).ok()?.checked_mul(1_024 * 1_024)
}

fn encode_request(
    root: &Path,
    literal: &str,
    ignore_case: bool,
    options: ListingOptions,
    resident_budget_mib: u32,
    kind: QueryKind,
) -> Option<Vec<u8>> {
    let resident_budget = resident_budget_bytes(resident_budget_mib)?;
    let units = root.as_os_str().encode_wide();
    let count = units.clone().count();
    if !root.is_absolute()
        || count > MAX_PATH_UNITS
        || literal.len() > MAX_LITERAL_BYTES
        || !kind.valid_body(literal, resident_budget, ignore_case)
        || units.clone().any(|unit| unit == 0)
    {
        return None;
    }
    let flags = kind.flag()
        | u8::from(ignore_case)
        | (u8::from(options.show_hidden) << 1)
        | (u8::from(options.show_system) << 2);
    let mut request = Vec::with_capacity(REQUEST_HEADER + count * 2 + literal.len());
    request.extend_from_slice(QUERY);
    request.push(flags);
    request.extend_from_slice(&(count as u16).to_le_bytes());
    request.extend_from_slice(&(literal.len() as u16).to_le_bytes());
    let disk_mib = (disk_index::budget() / MIB) as u32;
    request.extend_from_slice(&disk_mib.to_le_bytes());
    request.extend_from_slice(&resident_budget_mib.to_le_bytes());
    request.extend(units.flat_map(u16::to_le_bytes));
    request.extend_from_slice(literal.as_bytes());
    Some(request)
}

fn decode_request(bytes: &[u8]) -> Option<Request<'_>> {
    let payload = bytes.strip_prefix(QUERY)?;
    let ([flags, low, high, literal_low, literal_high], payload) =
        payload.split_first_chunk::<5>()?;
    let (disk_mib, payload) = payload.split_first_chunk::<4>()?;
    let disk_mib = u32::from_le_bytes(*disk_mib);
    if disk_mib > MAX_DISK_INDEX_GIB * 1024 {
        return None;
    }
    let (budget_mib, payload) = payload.split_first_chunk::<4>()?;
    let resident_budget = resident_budget_bytes(u32::from_le_bytes(*budget_mib))?;
    let count = usize::from(u16::from_le_bytes([*low, *high]));
    let literal_bytes = usize::from(u16::from_le_bytes([*literal_low, *literal_high]));
    let kind = QueryKind::from_flags(*flags)?;
    if count > MAX_PATH_UNITS || literal_bytes > MAX_LITERAL_BYTES {
        return None;
    }
    let (path, literal) = payload.split_at_checked(count * 2)?;
    let (literal, trailer) = literal.split_at_checked(literal_bytes)?;
    let (mut query_options, filter, nested, watch_stamp) = match kind {
        QueryKind::Index | QueryKind::IndexPath => {
            let (options, filter, nested) = decode_index_filter(trailer)?;
            (options, filter, nested, &[][..])
        }
        QueryKind::PrepareIndex if trailer.len() <= MAX_WATCH_STAMP => {
            (Options::default(), Filter::default(), true, trailer)
        }
        _ if trailer.is_empty() => (Options::default(), Filter::default(), true, &[][..]),
        _ => return None,
    };
    let root = decode_path(path)?;
    if !root.is_absolute() {
        return None;
    }
    let literal = std::str::from_utf8(literal).ok()?;
    let ignore_case = *flags & 1 != 0;
    query_options.match_case = !ignore_case;
    if !kind.valid_body(literal, resident_budget, ignore_case)
        || (matches!(kind, QueryKind::Index | QueryKind::IndexPath)
            && literal.is_empty()
            && filter.is_empty())
    {
        return None;
    }
    Some(Request {
        root,
        literal,
        #[cfg(any(test, feature = "search-perf"))]
        ignore_case,
        options: ListingOptions {
            show_hidden: *flags & 2 != 0,
            show_system: *flags & 4 != 0,
            ..ListingOptions::default()
        },
        resident_budget,
        kind,
        disk_budget: u64::from(disk_mib) * MIB,
        watch_stamp,
        query_options,
        filter,
        nested,
    })
}

#[cfg(feature = "search-perf")]
fn valid_exact_term(literal: &str) -> bool {
    !literal.is_empty() && !literal.chars().any(|ch| ch == '\0' || ch.is_whitespace())
}

fn decode_path(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) || bytes.len() > MAX_PATH_UNITS * 2 {
        return None;
    }
    let units: Vec<_> = bytes
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect();
    (!units.contains(&0)).then(|| PathBuf::from(OsString::from_wide(&units)))
}

fn valid_relative(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    !bytes.is_empty()
        && bytes.split(|&byte| byte == b'\\').all(|part| {
            !matches!(part, b"" | b"." | b"..")
                && part.iter().all(|&byte| !matches!(byte, 0 | b'/' | b':'))
        })
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_broker_exact_timeout_uses_the_remaining_finite_budget() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(900);
        assert_eq!(remaining_timeout_ms(now, deadline), Some(900));
        assert_eq!(
            remaining_timeout_ms(now + Duration::from_millis(899), deadline),
            Some(1)
        );
        assert_eq!(
            remaining_timeout_ms(deadline - Duration::from_micros(500), deadline),
            Some(0)
        );
        assert_eq!(remaining_timeout_ms(deadline, deadline), None);
        assert_eq!(remaining_timeout_ms(deadline, now), None);
        assert_eq!(
            remaining_timeout_ms(now, now + Duration::from_millis(u64::from(u32::MAX))),
            Some(u32::MAX - 1)
        );
    }

    fn connected_session() -> (Session, OwnedHandle) {
        let gui = unsafe { GetCurrentProcess() };
        let identity = Identity::of(&open_token(gui, TOKEN_QUERY).unwrap()).unwrap();
        let nonce = format!("{:032x}", unsafe { CoCreateGuid().unwrap() }.to_u128());
        let name = wide(pipe_name(&nonce));
        let pipe = startup::create_server(&name, &identity.sid).unwrap();
        let client = startup::open_client(&name).unwrap();
        if let Err(error) = startup::overlapped(startup::raw(&pipe), Some(0), |state| unsafe {
            ConnectNamedPipe(startup::raw(&pipe), Some(state))
        }) {
            assert_eq!(error.code(), ERROR_PIPE_CONNECTED.to_hresult());
        }
        let child = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, std::process::id()).unwrap() };
        let child = unsafe { OwnedHandle::from_raw_handle(child.0) };
        let session = Session {
            pipe,
            child,
            epoch: EPOCH.load(Ordering::Acquire),
            exchange: Mutex::new(()),
            usable: AtomicBool::new(true),
        };
        assert!(session.active());
        (session, client)
    }

    #[test]
    fn mft_broker_index_prepare_round_trips_all_failure_stages() {
        let ready = encode_index_prepare_reply(Ok(()));
        assert_eq!(decode_index_prepare_reply(&ready).unwrap(), Ok(()));
        for failure in PREPARE_ERRORS {
            let frame = encode_index_prepare_reply(Err(failure));
            assert_eq!(decode_index_prepare_reply(&frame).unwrap(), Err(failure));
            assert!(decode_index_prepare_reply(&frame[..1]).is_err());
        }
        assert!(decode_index_prepare_reply(&[INDEX_PREPARE_FAILED, u8::MAX]).is_err());
    }

    #[test]
    fn mft_broker_index_reply_preserves_partial_status_and_large_result_sets() {
        let directory = "a".repeat(200);
        let matches = (0..RESULT_LIMIT)
            .map(|index| ExactMatch {
                relative: PathBuf::from(format!(
                    r"{directory}\{directory}\{directory}\{directory}\entry-{index}.txt"
                )),
                parent_ref: 1,
                file_ref: (index as u64) + 2,
            })
            .collect();
        let result = indexed::CandidateResults {
            hits: matches,
            unverified: 3,
            changed: true,
        };
        let frame = encode_index_reply(Some(&result));
        assert!(frame.len() > MAX_REPLY_BYTES);
        assert!(decode_index_reply(&frame[..frame.len() - 1]).is_err());
        let (session, client) = connected_session();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let client = startup::raw(&client);
                let mut request = [0; 5];
                assert_eq!(startup::read(client, &mut request).unwrap(), request.len());
                assert_eq!(&request, b"query");
                startup::write(client, &frame).unwrap();
            });
            let received = session.cancellable_reply(
                b"query",
                &|| false,
                MAX_INDEX_REPLY_BYTES,
                Instant::now() + Duration::from_secs(5),
                QUERY_POLL,
                decode_index_reply,
            );
            assert_eq!(received.unwrap().flatten(), Some(result));
        });
    }

    #[test]
    fn mft_broker_cancelled_prepare_drains_its_reply_and_keeps_the_session() {
        let (session, client) = connected_session();
        let received = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let client = startup::raw(&client);
                let mut request = [0; 7];
                assert_eq!(startup::read(client, &mut request).unwrap(), request.len());
                assert_eq!(&request, b"prepare");
                received.store(true, Ordering::Release);
                let mut cancel = [0; CANCEL.len()];
                assert_eq!(startup::read(client, &mut cancel).unwrap(), cancel.len());
                assert_eq!(&cancel, CANCEL);
                startup::write(client, &[END]).unwrap();
                assert_eq!(startup::read(client, &mut request).unwrap(), request.len());
                assert_eq!(&request, b"another");
                startup::write(client, &[EXACT_PREPARED]).unwrap();
            });
            let reply = session.cancellable_reply(
                b"prepare",
                &|| received.load(Ordering::Acquire),
                1,
                Instant::now() + Duration::from_secs(2),
                PREPARE_POLL,
                decode_prepare_reply,
            );
            assert_eq!(reply.unwrap(), None);
            assert!(session.active());
            let next = session.cancellable_reply(
                b"another",
                &|| false,
                1,
                Instant::now() + Duration::from_secs(2),
                PREPARE_POLL,
                decode_prepare_reply,
            );
            assert_eq!(next.unwrap(), Some(true));
        });
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_broker_reply_timeout_blocks_reusing_the_pipe_with_a_late_frame() {
        let (session, client) = connected_session();
        let pending = session.single_reply(
            b"first",
            &|| false,
            &mut [0],
            Instant::now() + Duration::from_millis(200),
            decode_prepare_reply,
        );
        assert!(pending.is_err());
        assert!(!session.active());
        let mut request = [0; 5];
        assert_eq!(
            startup::read(startup::raw(&client), &mut request).unwrap(),
            5
        );
        assert_eq!(&request, b"first");
        startup::write(startup::raw(&client), &[EXACT_PREPARED]).unwrap();
        let followup = session.single_reply(
            b"second",
            &|| false,
            &mut [0],
            Instant::now() + Duration::from_secs(1),
            decode_prepare_reply,
        );
        assert_eq!(followup.unwrap(), None);
    }

    #[test]
    fn mft_broker_request_rejects_truncated_and_oversized_frames() {
        let options = ListingOptions {
            show_system: true,
            ..ListingOptions::default()
        };
        let request = encode_request(
            Path::new(r"C:\資料"),
            "検索",
            true,
            options,
            512,
            QueryKind::Preview,
        )
        .unwrap();
        let decoded = decode_request(&request).unwrap();
        assert_eq!(decoded.root, Path::new(r"C:\資料"));
        assert_eq!(decoded.literal, "検索");
        assert!(decoded.ignore_case && decoded.options.show_system && !decoded.options.show_hidden);
        assert_eq!(decoded.resident_budget, 512 * 1_024 * 1_024);
        for end in 0..request.len() {
            assert!(decode_request(&request[..end]).is_none());
        }
        let largest_literal = "a".repeat(MAX_LITERAL_BYTES);
        let largest = encode_request(
            Path::new(r"C:\"),
            &largest_literal,
            false,
            options,
            0,
            QueryKind::Preview,
        )
        .unwrap();
        assert_eq!(decode_request(&largest).unwrap().literal, largest_literal);
        assert!(
            encode_request(
                Path::new(r"C:\"),
                &"a".repeat(MAX_LITERAL_BYTES + 1),
                false,
                options,
                0,
                QueryKind::Preview,
            )
            .is_none()
        );
        let mut malformed = request.clone();
        malformed[..QUERY.len()].copy_from_slice(b"MFQ4");
        assert!(decode_request(&malformed).is_none());
        malformed = request.clone();
        malformed[QUERY.len()] |= 1 << 7;
        assert!(decode_request(&malformed).is_none());
        malformed = request;
        malformed.push(0);
        assert!(decode_request(&malformed).is_none());
    }

    #[test]
    fn mft_broker_memory_budget_accepts_unlimited_and_rejects_other_out_of_range_values() {
        let root = Path::new(r"C:\");
        let options = ListingOptions::default();
        let maximum = *INDEX_MEMORY_PRESETS_MIB.last().unwrap();
        let disabled = encode_request(root, "name", true, options, 0, QueryKind::Preview).unwrap();
        assert_eq!(decode_request(&disabled).unwrap().resident_budget, 0);
        let mut frame = disabled;
        let mut decode_budget = |mib: u32| {
            frame[REQUEST_HEADER - size_of::<u32>()..REQUEST_HEADER]
                .copy_from_slice(&mib.to_le_bytes());
            decode_request(&frame).map(|request| request.resident_budget)
        };
        assert_eq!(
            decode_budget(maximum),
            (maximum as usize).checked_mul(1_024 * 1_024)
        );
        assert_eq!(decode_budget(maximum + 1), None);
        assert_eq!(decode_budget(u32::MAX - 1), None);
        assert!(
            encode_request(root, "name", true, options, maximum + 1, QueryKind::Preview).is_none()
        );
        assert_eq!(decode_budget(u32::MAX), Some(usize::MAX));
        for (kind, literal) in [
            (QueryKind::Preview, "name"),
            (QueryKind::Index, "name"),
            (QueryKind::IndexPath, "name"),
            (QueryKind::PrepareIndex, ""),
        ] {
            let mut request = if matches!(kind, QueryKind::Index | QueryKind::IndexPath) {
                encode_index_request(
                    root,
                    options,
                    indexed::Query {
                        text: literal,
                        options: Options::default(),
                        filter: &Filter::default(),
                        nested: true,
                        path: kind == QueryKind::IndexPath,
                    },
                    u32::MAX,
                )
                .unwrap()
            } else {
                encode_request(root, literal, false, options, u32::MAX, kind).unwrap()
            };
            let disk_field = REQUEST_HEADER - 2 * size_of::<u32>();
            request[disk_field..disk_field + size_of::<u32>()]
                .copy_from_slice(&17_u32.to_le_bytes());
            let decoded = decode_request(&request).unwrap();
            assert_eq!(decoded.resident_budget, usize::MAX);
            assert_eq!(decoded.disk_budget, 17 * MIB);
        }
    }

    #[test]
    fn mft_broker_round_trips_direct_path_regex_options_and_filters() {
        let filter = Filter {
            extension: Some("txt".into()),
            kind: Some(EntryKind::File),
            required_attributes: 32,
        };
        let options = Options {
            match_case: true,
            whole_word: true,
            regex: true,
        };
        let request = encode_index_request(
            Path::new(r"C:\scope"),
            ListingOptions::default(),
            indexed::Query {
                text: "",
                options,
                filter: &filter,
                path: true,
                nested: false,
            },
            u32::MAX,
        )
        .unwrap();
        let read = decode_request(&request).unwrap();
        assert_eq!(read.kind, QueryKind::IndexPath);
        assert_eq!(read.filter, filter);
        assert_eq!(read.query_options, options);
        assert!(!read.nested);
        let mut invalid = request;
        let trailer = invalid.len() - "txt".len() - FILTER_HEADER;
        invalid[trailer] |= 1 << 7;
        assert!(decode_request(&invalid).is_none());
    }

    #[test]
    fn mft_broker_reply_requires_a_relative_path_without_streams() {
        for denied in [
            r"..\file.txt",
            r"\file.txt",
            r"C:\file.txt",
            r"a\.\file.txt",
            r"a\\file.txt",
            "file.txt:secret",
            "a/b",
        ] {
            assert!(!valid_relative(Path::new(denied)));
        }
        assert!(valid_relative(Path::new(r"資料\月.txt")));
        assert!(decode_path(&[0, 0]).is_none());
        assert!(decode_path(&[1]).is_none());
    }

    #[test]
    fn mft_broker_exact_request_requires_performance_build() {
        let root = Path::new(r"C:\");
        let options = ListingOptions::default();
        for mode in [EXACT_REQUEST, PREPARED_EXACT_REQUEST] {
            let mut frame =
                encode_request(root, "name", true, options, 0, QueryKind::Preview).unwrap();
            frame[QUERY.len()] |= mode;
            assert_eq!(
                decode_request(&frame).is_some(),
                cfg!(feature = "search-perf")
            );
        }
        let mut frame = encode_request(root, "x", false, options, 1, QueryKind::Preview).unwrap();
        frame[QUERY.len()] |= PREPARE_EXACT_REQUEST;
        frame[QUERY.len() + 3..QUERY.len() + 5].fill(0);
        frame.pop();
        assert_eq!(
            decode_request(&frame).is_some(),
            cfg!(feature = "search-perf")
        );
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_broker_exact_request_accepts_only_single_term_without_resident_budget() {
        let root = Path::new(r"C:\資料");
        let options = ListingOptions::default();
        let frame = encode_request(root, "月.txt", false, options, 0, QueryKind::Exact).unwrap();
        let decoded = decode_request(&frame).unwrap();
        assert_eq!(decoded.kind, QueryKind::Exact);
        assert_eq!(decoded.literal, "月.txt");
        assert!(!decoded.ignore_case);
        assert!(encode_request(root, "name", false, options, 1, QueryKind::Exact).is_none());
        for malformed in ["", "two words", " padded", "name\0"] {
            assert!(encode_request(root, malformed, true, options, 0, QueryKind::Exact).is_none());
        }
        for (term, budget) in [("two words", 0), ("name", 1)] {
            let mut frame =
                encode_request(root, term, false, options, budget, QueryKind::Preview).unwrap();
            frame[QUERY.len()] |= EXACT_REQUEST;
            assert!(decode_request(&frame).is_none());
        }
        let mut nul = frame;
        *nul.last_mut().unwrap() = 0;
        assert!(decode_request(&nul).is_none());
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_broker_prepare_and_prepared_requests_have_distinct_bodies() {
        let root = Path::new(r"C:\資料");
        let options = ListingOptions::default();
        let prepared =
            encode_request(root, "name", true, options, 0, QueryKind::PreparedExact).unwrap();
        let decoded = decode_request(&prepared).unwrap();
        assert_eq!(decoded.kind, QueryKind::PreparedExact);
        assert_eq!(decoded.literal, "name");
        assert!(encode_request(root, "", false, options, 0, QueryKind::PreparedExact).is_none());
        assert!(encode_request(root, "name", true, options, 1, QueryKind::PreparedExact).is_none());

        let mut prepare =
            encode_request(root, "", false, options, 1, QueryKind::PrepareExact).unwrap();
        let decoded = decode_request(&prepare).unwrap();
        assert_eq!(decoded.kind, QueryKind::PrepareExact);
        assert_eq!(decoded.literal, "");
        assert_eq!(decoded.resident_budget, 1_024 * 1_024);
        for (term, ignore_case, budget) in [("name", false, 1), ("", true, 1), ("", false, 0)] {
            assert!(
                encode_request(
                    root,
                    term,
                    ignore_case,
                    options,
                    budget,
                    QueryKind::PrepareExact
                )
                .is_none()
            );
        }
        prepare[QUERY.len()] |= 1;
        assert!(decode_request(&prepare).is_none());
        prepare[QUERY.len()] &= !1;
        prepare[REQUEST_HEADER - size_of::<u32>()..REQUEST_HEADER].fill(0);
        assert!(decode_request(&prepare).is_none());
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_broker_prepare_acknowledgement_is_distinct_from_authoritative_results() {
        assert!(decode_prepare_reply(&[EXACT_PREPARED]).unwrap());
        assert!(!decode_prepare_reply(&[END]).unwrap());
        for malformed in [
            vec![],
            vec![EXACT_COMPLETE],
            vec![1], // Legacy preview reply.
            vec![EXACT_PREPARED, 0],
            vec![END, 0],
        ] {
            assert!(decode_prepare_reply(&malformed).is_err());
        }
        assert!(decode_exact_reply(&[EXACT_PREPARED]).is_err());
    }

    #[cfg(feature = "search-perf")]
    fn exact_match(relative: impl Into<PathBuf>, parent_ref: u64, file_ref: u64) -> ExactMatch {
        ExactMatch {
            relative: relative.into(),
            parent_ref,
            file_ref,
        }
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_broker_exact_reply_distinguishes_unavailable_empty_and_ordered_paths() {
        assert_eq!(decode_exact_reply(&encode_exact_reply(None)).unwrap(), None);
        let empty = encode_exact_reply(Some(&[]));
        assert_eq!(empty.as_slice(), &[EXACT_COMPLETE, 0, 0]);
        assert_eq!(decode_exact_reply(&empty).unwrap(), Some(Vec::new()));
        let relative = PathBuf::from(OsString::from_wide(&[0xd800, b'\\' as u16, b'n' as u16]));
        let matches = vec![
            exact_match(r"z\月.txt", 0x8765_4321_0123_4567, 0x1020_3040_5060_7080),
            exact_match(relative, 1, 2),
            exact_match(r"a\月.txt", 2, 0x1020_3040_5060_7080),
        ];
        let reply = encode_exact_reply(Some(&matches));
        let parent_start = EXACT_REPLY_HEADER + size_of::<u16>();
        assert_eq!(
            &reply[parent_start..parent_start + 16],
            &[
                0x67, 0x45, 0x23, 0x01, 0x21, 0x43, 0x65, 0x87, 0x80, 0x70, 0x60, 0x50, 0x40, 0x30,
                0x20, 0x10
            ],
        );
        assert_eq!(decode_exact_reply(&reply).unwrap(), Some(matches));
        for end in 0..reply.len() {
            assert!(decode_exact_reply(&reply[..end]).is_err());
        }
        for invalid in [
            Vec::new(),
            vec![END, 0],
            vec![1, b'x', 0], // Legacy preview reply.
            vec![EXACT_PREPARED],
            vec![2],          // MFQ4 empty response.
            vec![2, b'x', 0], // MFQ4 path response.
            vec![EXACT_COMPLETE, 0, 0, 0],
            vec![EXACT_COMPLETE, 1, 0, 0, 0],
        ] {
            assert!(decode_exact_reply(&invalid).is_err());
        }
        let mut extra = reply.clone();
        extra.push(0);
        assert!(decode_exact_reply(&extra).is_err());
        for wrong_count in [2_u16, 4] {
            let mut wrong = reply.clone();
            wrong[1..EXACT_REPLY_HEADER].copy_from_slice(&wrong_count.to_le_bytes());
            assert!(decode_exact_reply(&wrong).is_err());
        }
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_broker_exact_reply_rejects_invalid_paths_zero_ids_and_duplicates() {
        for invalid in [
            r"C:\x",
            r"a\..\x",
            "a:stream",
            r"\\server\share",
            "bad\0file",
        ] {
            let length = invalid.encode_utf16().count() as u16;
            let mut frame = vec![EXACT_COMPLETE, 1, 0];
            frame.extend_from_slice(&length.to_le_bytes());
            frame.extend_from_slice(&3_u64.to_le_bytes());
            frame.extend_from_slice(&5_u64.to_le_bytes());
            frame.extend(invalid.encode_utf16().flat_map(u16::to_le_bytes));
            assert!(decode_exact_reply(&frame).is_err());
            assert_eq!(
                encode_exact_reply(Some(&[exact_match(invalid, 3, 5)])),
                [END]
            );
        }
        let path = r"a\same.txt";
        assert_eq!(
            encode_exact_reply(Some(&[exact_match(path, 3, 5), exact_match(path, 3, 6)])),
            [END]
        );
        let one = encode_exact_reply(Some(&[exact_match(path, 3, 5)]));
        let different_id = encode_exact_reply(Some(&[exact_match(path, 3, 6)]));
        let mut repeated = one.clone();
        repeated[1..EXACT_REPLY_HEADER].copy_from_slice(&2_u16.to_le_bytes());
        repeated.extend_from_slice(&different_id[EXACT_REPLY_HEADER..]);
        assert!(decode_exact_reply(&repeated).is_err());

        for (parent_ref, file_ref) in [(0, 5), (3, 0)] {
            assert_eq!(
                encode_exact_reply(Some(&[exact_match(path, parent_ref, file_ref)])),
                [END]
            );
        }
        let parent_start = EXACT_REPLY_HEADER + size_of::<u16>();
        for offset in [parent_start, parent_start + size_of::<u64>()] {
            let mut invalid = one.clone();
            invalid[offset..offset + size_of::<u64>()].fill(0);
            assert!(decode_exact_reply(&invalid).is_err());
        }
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_broker_exact_reply_caps_result_count_and_total_bytes() {
        let mut matches: Vec<_> = (0..RESULT_LIMIT)
            .map(|index| exact_match(format!("{index}\\same.txt"), index as u64 + 1, 37))
            .collect();
        let at_count_limit = encode_exact_reply(Some(&matches));
        assert_eq!(
            decode_exact_reply(&at_count_limit).unwrap().as_deref(),
            Some(matches.as_slice())
        );
        matches.push(exact_match("over-count.txt", 1, 2));
        assert_eq!(encode_exact_reply(Some(&matches)), [END]);
        let over_limit_count = ((RESULT_LIMIT + 1) as u16).to_le_bytes();
        assert!(
            decode_exact_reply(&[EXACT_COMPLETE, over_limit_count[0], over_limit_count[1]])
                .is_err()
        );

        let units = (MAX_REPLY_BYTES - EXACT_REPLY_HEADER - EXACT_MATCH_HEADER) / 2;
        let limit = exact_match("x".repeat(units), 3, 5);
        let mut at_byte_limit = encode_exact_reply(Some(std::slice::from_ref(&limit)));
        assert_eq!(at_byte_limit.len(), MAX_REPLY_BYTES);
        assert_eq!(
            decode_exact_reply(&at_byte_limit).unwrap().as_deref(),
            Some(std::slice::from_ref(&limit))
        );
        at_byte_limit.push(0);
        assert!(decode_exact_reply(&at_byte_limit).is_err());
        assert_eq!(
            encode_exact_reply(Some(&[limit, exact_match("y", 3, 7)])),
            [END]
        );
        let over_path_limit = exact_match("x".repeat(MAX_PATH_UNITS + 1), 1, 2);
        assert_eq!(encode_exact_reply(Some(&[over_path_limit])), [END]);
    }
}

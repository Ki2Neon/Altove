//! A per-logon watcher keeps change coverage while the Altove window is closed.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    fs::{self, File},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read},
    iter::Peekable,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
            ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetTokenInformation,
            LABEL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics,
        },
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandleEx,
            GetVolumeInformationByHandleW, READ_CONTROL,
        },
        System::{
            Com::CoCreateGuid,
            Pipes::{ConnectNamedPipe, DisconnectNamedPipe, GetNamedPipeClientProcessId},
            Threading::{
                CREATE_NO_WINDOW, CreateProcessW, GetCurrentProcess, OpenProcess, OpenProcessToken,
                PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                STARTUPINFOW, WaitForSingleObject,
            },
        },
    },
    core::{HRESULT, PCWSTR, PWSTR},
};

use crate::startup;

#[cfg(any(test, feature = "search-perf"))]
use super::filtered_watch;

mod security;

const WORKER: &str = "--search-cache-watch";
const STOP_WORKER: &str = "--stop-search-cache-watch";
const MAX_SCOPES: usize = 8;
const MAX_CHANGES: usize = 4_096;
const CHANGE_BYTES: usize = 512 * 1024;
const MAX_PATH_UNITS: usize = 32_767;
const MAX_REPLY: usize = CHANGE_BYTES + 64;
const MAX_REQUEST: usize = 2 * MAX_PATH_UNITS + 64;
const CONNECT_LIMIT: Duration = Duration::from_millis(1_500);
const POLICY_POLL_MS: u32 = 1_500;
const MAGIC: &[u8; 4] = b"ASW2";
const LEGACY_REPLY: u8 = 1;
const VERIFIED_REPLY: u8 = 2;
#[cfg(feature = "search-perf")]
const VERIFIED_LEAVES_REPLY: u8 = 3;
#[cfg(feature = "search-perf")]
const VERIFIED_LEAVES_REFUSAL: u8 = 4;

static ENABLED: AtomicBool = AtomicBool::new(false);
static LIFECYCLE: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Checkpoint {
    watch: [u8; 16],
    sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WatchChange {
    pub(super) path: PathBuf,
    pub(super) subtree: bool,
}

pub(super) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

pub(crate) fn set_enabled(value: bool) {
    if ENABLED.swap(value, Ordering::AcqRel) && !value {
        let _ = thread::Builder::new()
            .name("altove-watch-stop".into())
            .spawn(|| {
                let _lifecycle = LIFECYCLE.lock().unwrap();
                if !enabled() {
                    let _ = stop_worker();
                }
            });
    }
}

pub(super) fn register(root: &Path) -> Option<Checkpoint> {
    if !enabled() || !valid_root(root) {
        return None;
    }
    let _lifecycle = LIFECYCLE.lock().unwrap();
    if !enabled() {
        return None;
    }
    let endpoint = Endpoint::open().ok()?;
    let until = Instant::now() + CONNECT_LIMIT;
    let mut launched = false;
    loop {
        match startup::open_client(&endpoint.name) {
            Ok(pipe) => {
                let (checkpoint, paths) = decode_reply(
                    &endpoint
                        .exchange(&pipe, &Request::Register(root.to_owned()))
                        .ok()?,
                    LEGACY_REPLY,
                )?;
                return (enabled() && paths.is_empty()).then_some(checkpoint);
            }
            Err(error)
                if Instant::now() < until && error.code() == ERROR_FILE_NOT_FOUND.to_hresult() =>
            {
                if !launched {
                    start_worker().ok()?;
                    launched = true;
                }
            }
            Err(error)
                if Instant::now() < until && error.code() == ERROR_PIPE_BUSY.to_hresult() => {}
            Err(_) => return None,
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
pub(super) fn changes(
    root: &Path,
    checkpoint: &Checkpoint,
) -> Option<(Checkpoint, Vec<WatchChange>)> {
    let request = Request::Changes(root.to_owned(), checkpoint.clone(), false);
    let (next, paths) = decode_reply(&exchange_changes(root, false, &request)?, LEGACY_REPLY)?;
    continued_checkpoint(checkpoint, &next).then(|| {
        (
            next,
            paths
                .into_iter()
                .map(|change| WatchChange {
                    path: root.join(change.path),
                    subtree: change.subtree,
                })
                .collect(),
        )
    })
}

/// Obtain the parents of every ordinary file name operation since the cursor.
/// Independent directory, attributes, and security notifications end this proof.
#[cfg(all(test, feature = "search-perf"))]
pub(super) fn verified_leaf_changes(
    root: &Path,
    checkpoint: &Checkpoint,
) -> Option<(Checkpoint, Vec<u64>)> {
    let request = Request::VerifiedLeaves(root.to_owned(), checkpoint.clone());
    let result = (|| {
        let reply = exchange_changes(root, true, &request).ok_or("transport_or_scope")?;
        let (next, parents) = decode_leaf_reply(&reply)
            .ok_or_else(|| decode_leaf_refusal(&reply).unwrap_or("unavailable_or_old_worker"))?;
        continued_checkpoint(checkpoint, &next)
            .then_some((next, parents))
            .ok_or("cursor_discontinuity")
    })();
    if let Err(reason) = result
        && super::search_performance_trace()
    {
        eprintln!("altove_perf search_checkpoint_projection_leaf_watch_declined {reason}");
    }
    result.ok()
}

#[cfg(test)]
fn continued_checkpoint(previous: &Checkpoint, next: &Checkpoint) -> bool {
    enabled() && next.watch == previous.watch && next.sequence >= previous.sequence
}

#[cfg(test)]
fn exchange_changes(root: &Path, volume_root: bool, request: &Request) -> Option<Vec<u8>> {
    if !enabled() || !valid_root(root) || (volume_root && volume_root_letter(root).is_none()) {
        return None;
    }
    let endpoint = Endpoint::open().ok()?;
    let until = Instant::now() + CONNECT_LIMIT;
    let pipe = loop {
        match startup::open_client(&endpoint.name) {
            Ok(pipe) => break pipe,
            Err(error)
                if Instant::now() < until && error.code() == ERROR_PIPE_BUSY.to_hresult() =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    };
    endpoint.exchange(&pipe, request).ok()
}

pub(crate) fn run_worker(arguments: &mut Peekable<impl Iterator<Item = OsString>>) -> bool {
    if arguments.peek().is_some_and(|argument| argument == WORKER) {
        let _ = serve();
        true
    } else if arguments
        .peek()
        .is_some_and(|argument| argument == STOP_WORKER)
    {
        if let Err(error) = stop_worker() {
            eprintln!("検索索引の監視を停止できません: {error}");
            std::process::exit(1);
        }
        true
    } else {
        false
    }
}

fn start_worker() -> io::Result<()> {
    let executable = worker_binary()?;
    let executable: Vec<u16> = executable.as_os_str().encode_wide().chain([0]).collect();
    let mut command_line: Vec<u16> = [u16::from(b'"')]
        .into_iter()
        .chain(executable[..executable.len() - 1].iter().copied())
        .chain([u16::from(b'"'), u16::from(b' ')])
        .chain(WORKER.encode_utf16())
        .chain([0])
        .collect();
    let startup_info = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..STARTUPINFOW::default()
    };
    let mut process_info = PROCESS_INFORMATION::default();
    // The resident process outlives the caller. No inherited file, pipe, or job
    // handles may keep the caller's resources alive after the window closes.
    unsafe {
        CreateProcessW(
            PCWSTR(executable.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup_info,
            &mut process_info,
        )?;
        let _ = CloseHandle(process_info.hThread);
        let _ = CloseHandle(process_info.hProcess);
    }
    Ok(())
}

fn worker_binary() -> io::Result<PathBuf> {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("ALTOVE_TEST_RESIDENT_WATCH") {
        let path = PathBuf::from(path);
        if path.is_absolute() && path.is_file() {
            return Ok(path);
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ALTOVE_TEST_RESIDENT_WATCH must name the absolute path to the app executable",
        ));
    }
    std::env::current_exe()
}

fn stop_worker() -> io::Result<()> {
    let endpoint = Endpoint::open()?;
    let until = Instant::now() + CONNECT_LIMIT;
    loop {
        match startup::open_client(&endpoint.name) {
            Ok(pipe) => {
                let (pid, sid) = startup::server_identity(startup::raw(&pipe))?;
                if sid != endpoint.sid {
                    return Err(permission_error());
                }
                let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid)? };
                let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
                let reply = endpoint.exchange(&pipe, &Request::Stop);
                drop(pipe);
                if unsafe { WaitForSingleObject(startup::raw(&process), 2_000) } == WAIT_OBJECT_0
                    && reply.is_ok_and(|reply| reply == [1])
                {
                    return Ok(());
                }
                return Err(io::Error::other("the search watcher did not stop"));
            }
            Err(error) if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(()),
            Err(error)
                if Instant::now() < until && error.code() == ERROR_PIPE_BUSY.to_hresult() =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[derive(PartialEq, Eq)]
struct AccessIdentity {
    authentication: (u32, i32),
    modified: (u32, i32),
}

impl AccessIdentity {
    fn of(process: HANDLE) -> io::Result<Self> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
        let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
        let mut statistics = TOKEN_STATISTICS::default();
        let mut returned = 0;
        unsafe {
            GetTokenInformation(
                startup::raw(&token),
                TokenStatistics,
                Some((&raw mut statistics).cast()),
                size_of::<TOKEN_STATISTICS>() as u32,
                &mut returned,
            )?;
        }
        Ok(Self {
            authentication: (
                statistics.AuthenticationId.LowPart,
                statistics.AuthenticationId.HighPart,
            ),
            modified: (
                statistics.ModifiedId.LowPart,
                statistics.ModifiedId.HighPart,
            ),
        })
    }
}

struct Endpoint {
    name: Vec<u16>,
    sid: String,
    identity: AccessIdentity,
    profile: PathBuf,
}

impl Endpoint {
    fn open() -> io::Result<Self> {
        let profile = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other("missing local settings profile"))?;
        let profile = fs::canonicalize(&profile).unwrap_or(profile);
        let process = unsafe { GetCurrentProcess() };
        let sid = startup::logon_sid(process)?;
        let identity = AccessIdentity::of(process)?;
        let mut namespace = DefaultHasher::new();
        profile.hash(&mut namespace);
        let name = format!(
            r"\\.\pipe\Altove-SearchWatch-v2-{sid}-{:016x}",
            namespace.finish()
        )
        .encode_utf16()
        .chain([0])
        .collect();
        Ok(Self {
            name,
            sid,
            identity,
            profile,
        })
    }

    fn authenticate(&self, pid: u32, stop: bool) -> io::Result<()> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? };
        let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
        let handle = startup::raw(&process);
        if startup::logon_sid(handle)? != self.sid
            || (!stop && AccessIdentity::of(handle)? != self.identity)
        {
            return Err(permission_error());
        }
        Ok(())
    }

    fn exchange(&self, pipe: &OwnedHandle, request: &Request) -> io::Result<Vec<u8>> {
        let pipe = startup::raw(pipe);
        let (pid, _) = startup::server_identity(pipe)?;
        self.authenticate(pid, matches!(request, Request::Stop))?;
        startup::write(pipe, &request.encode().ok_or_else(protocol_error)?)?;
        let mut reply = vec![
            0;
            if matches!(request, Request::Stop) {
                1
            } else {
                MAX_REPLY
            }
        ];
        let bytes = startup::read(pipe, &mut reply)?;
        reply.truncate(bytes);
        Ok(reply)
    }

    fn accept_request(&self, pipe: HANDLE, request: &Request) -> io::Result<()> {
        let mut pid = 0;
        unsafe { GetNamedPipeClientProcessId(pipe, &mut pid)? };
        self.authenticate(pid, matches!(request, Request::Stop))
    }

    fn preference_allows_watch(&self) -> bool {
        #[derive(Deserialize)]
        struct Policy {
            #[serde(default)]
            watch_search_after_exit: bool,
            search_index_disk_gib: Option<u32>,
        }
        let mut bytes = Vec::new();
        File::open(self.profile.join("Altove").join("settings.json"))
            .and_then(|file| file.take(8 * 1024 * 1024).read_to_end(&mut bytes))
            .is_ok()
            && serde_json::from_slice::<Policy>(&bytes).is_ok_and(|policy| {
                policy.watch_search_after_exit && policy.search_index_disk_gib != Some(0)
            })
    }
}

fn permission_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "search watcher belongs to another Windows security context",
    )
}

fn protocol_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid search watcher message")
}

fn serve() -> io::Result<()> {
    super::lower_index_priority();
    let endpoint = Endpoint::open()?;
    let until = Instant::now() + Duration::from_millis(750);
    while !endpoint.preference_allows_watch() {
        if Instant::now() >= until {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    let pipe = startup::create_server(&endpoint.name, &endpoint.sid)?;
    let handle = startup::raw(&pipe);
    let mut frame = vec![0; MAX_REQUEST];
    let mut watches = Watches::default();
    while endpoint.preference_allows_watch() {
        let connected = startup::overlapped(handle, Some(POLICY_POLL_MS), |state| unsafe {
            ConnectNamedPipe(handle, Some(state))
        });
        if let Err(error) = connected {
            if error.code() == HRESULT::from_win32(WAIT_TIMEOUT.0) {
                // A timed-out overlapped connect was cancelled and drained by startup.
                let _ = unsafe { DisconnectNamedPipe(handle) };
                continue;
            }
            if error.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                return Err(error.into());
            }
        }
        let request = startup::read(handle, &mut frame)
            .ok()
            .and_then(|size| Request::decode(&frame[..size]))
            .filter(|request| endpoint.accept_request(handle, request).is_ok());
        let stopping = matches!(request, Some(Request::Stop));
        let response = match request {
            Some(Request::Stop) => Some(vec![1]),
            Some(Request::Register(root)) => watches
                .register(root)
                .and_then(|cursor| encode_reply(&cursor, &[], LEGACY_REPLY)),
            Some(Request::Changes(root, cursor, verified)) => watches
                .changes(&root, &cursor, verified)
                .and_then(|(cursor, paths)| {
                    let kind = if verified {
                        VERIFIED_REPLY
                    } else {
                        LEGACY_REPLY
                    };
                    encode_reply(&cursor, &paths, kind)
                }),
            #[cfg(feature = "search-perf")]
            Some(Request::VerifiedLeaves(root, cursor)) => {
                match watches.leaf_changes(&root, &cursor) {
                    Ok((cursor, parents)) => encode_leaf_reply(&cursor, &parents),
                    Err(reason) => Some(vec![VERIFIED_LEAVES_REFUSAL, reason as u8]),
                }
            }
            None => None,
        };
        if startup::write(handle, response.as_deref().unwrap_or(&[0])).is_ok() {
            // Disconnect would discard unread bytes. Wait for the client to close.
            let _ = startup::read(handle, &mut [0]);
        }
        let _ = unsafe { DisconnectNamedPipe(handle) };
        if stopping {
            break;
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Register(PathBuf),
    Changes(PathBuf, Checkpoint, bool),
    #[cfg(feature = "search-perf")]
    VerifiedLeaves(PathBuf, Checkpoint),
    Stop,
}

impl Request {
    fn encode(&self) -> Option<Vec<u8>> {
        let mut bytes = MAGIC.to_vec();
        match self {
            Self::Register(root) => {
                bytes.push(1);
                push_path(&mut bytes, root)?;
            }
            Self::Changes(root, cursor, verified) => {
                bytes.push(if *verified { 4 } else { 2 });
                push_path(&mut bytes, root)?;
                push_checkpoint(&mut bytes, cursor);
            }
            #[cfg(feature = "search-perf")]
            Self::VerifiedLeaves(root, cursor) => {
                bytes.push(5);
                push_path(&mut bytes, root)?;
                push_checkpoint(&mut bytes, cursor);
            }
            Self::Stop => bytes.push(3),
        }
        Some(bytes)
    }

    fn decode(frame: &[u8]) -> Option<Self> {
        let mut frame = frame.strip_prefix(MAGIC)?;
        let opcode = frame.split_off_first().copied()?;
        let request = match opcode {
            1 => Self::Register(take_root(&mut frame)?),
            2 | 4 => {
                let root = take_root(&mut frame)?;
                let verified = opcode == 4;
                if verified
                    && (!cfg!(any(test, feature = "search-perf"))
                        || volume_root_letter(&root).is_none())
                {
                    return None;
                }
                Self::Changes(root, take_checkpoint(&mut frame)?, verified)
            }
            3 => Self::Stop,
            #[cfg(feature = "search-perf")]
            5 => {
                let root = take_root(&mut frame)?;
                volume_root_letter(&root)?;
                Self::VerifiedLeaves(root, take_checkpoint(&mut frame)?)
            }
            _ => return None,
        };
        frame.is_empty().then_some(request)
    }
}

fn valid_root(root: &Path) -> bool {
    root.is_absolute()
        && super::catalogue::fixed_drive(root)
        && !super::catalogue::is_cache_path(root)
        && root.components().all(|component| {
            matches!(
                component,
                Component::Prefix(_) | Component::RootDir | Component::Normal(_)
            )
        })
}

fn volume_root_letter(root: &Path) -> Option<u8> {
    let letter = crate::browser::drive_letter(root)?;
    let mut components = root.components();
    (matches!(components.next(), Some(Component::Prefix(_)))
        && components.next() == Some(Component::RootDir)
        && components.next().is_none())
    .then_some(letter)
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn push_path(bytes: &mut Vec<u8>, path: &Path) -> Option<()> {
    let start = bytes.len();
    bytes.extend([0; 2]);
    let mut units = 0;
    for unit in path.as_os_str().encode_wide() {
        if unit == 0 || units >= MAX_PATH_UNITS {
            return None;
        }
        bytes.extend(unit.to_le_bytes());
        units += 1;
    }
    bytes[start..start + 2].copy_from_slice(&(units as u16).to_le_bytes());
    Some(())
}

fn take_path(frame: &mut &[u8]) -> Option<PathBuf> {
    let units = u16::from_le_bytes(frame.split_off(..2)?.try_into().ok()?) as usize;
    if units == 0 || units > MAX_PATH_UNITS {
        return None;
    }
    let wide = frame
        .split_off(..units * 2)?
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect::<Vec<_>>();
    (!wide.contains(&0)).then(|| PathBuf::from(OsString::from_wide(&wide)))
}

fn take_root(frame: &mut &[u8]) -> Option<PathBuf> {
    let root = take_path(frame)?;
    valid_root(&root).then_some(root)
}

fn push_checkpoint(bytes: &mut Vec<u8>, checkpoint: &Checkpoint) {
    bytes.extend(checkpoint.watch);
    bytes.extend(checkpoint.sequence.to_le_bytes());
}

fn take_checkpoint(frame: &mut &[u8]) -> Option<Checkpoint> {
    Some(Checkpoint {
        watch: frame.split_off(..16)?.try_into().ok()?,
        sequence: u64::from_le_bytes(frame.split_off(..8)?.try_into().ok()?),
    })
}

fn encode_reply(cursor: &Checkpoint, paths: &[WatchChange], kind: u8) -> Option<Vec<u8>> {
    if paths.len() > MAX_CHANGES {
        return None;
    }
    let mut bytes = vec![kind];
    push_checkpoint(&mut bytes, cursor);
    bytes.extend((paths.len() as u16).to_le_bytes());
    for change in paths {
        bytes.push(u8::from(change.subtree));
        push_path(&mut bytes, &change.path)?;
    }
    (bytes.len() <= MAX_REPLY).then_some(bytes)
}

fn decode_reply(mut frame: &[u8], kind: u8) -> Option<(Checkpoint, Vec<WatchChange>)> {
    if frame.split_off_first() != Some(&kind) {
        return None;
    }
    let cursor = take_checkpoint(&mut frame)?;
    let count = u16::from_le_bytes(frame.split_off(..2)?.try_into().ok()?) as usize;
    if count > MAX_CHANGES {
        return None;
    }
    let paths = (0..count)
        .map(|_| {
            let subtree = match frame.split_off_first()? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let path = take_path(&mut frame).filter(|path| relative(path))?;
            Some(WatchChange { path, subtree })
        })
        .collect::<Option<_>>()?;
    frame.is_empty().then_some((cursor, paths))
}

#[cfg(feature = "search-perf")]
fn encode_leaf_reply(cursor: &Checkpoint, parents: &[u64]) -> Option<Vec<u8>> {
    if parents.len() > MAX_CHANGES {
        return None;
    }
    let mut bytes = vec![VERIFIED_LEAVES_REPLY];
    push_checkpoint(&mut bytes, cursor);
    bytes.extend((parents.len() as u16).to_le_bytes());
    for parent in parents {
        bytes.extend(parent.to_le_bytes());
    }
    Some(bytes)
}

#[cfg(all(test, feature = "search-perf"))]
fn decode_leaf_reply(mut frame: &[u8]) -> Option<(Checkpoint, Vec<u64>)> {
    if frame.split_off_first() != Some(&VERIFIED_LEAVES_REPLY) {
        return None;
    }
    let cursor = take_checkpoint(&mut frame)?;
    let count = u16::from_le_bytes(frame.split_off(..2)?.try_into().ok()?) as usize;
    if count > MAX_CHANGES || frame.len() != count * size_of::<u64>() {
        return None;
    }
    let mut parents = Vec::with_capacity(count);
    for units in frame.chunks_exact(size_of::<u64>()) {
        let parent = u64::from_le_bytes(units.try_into().ok()?);
        if matches!(parent, 0 | u64::MAX) || parents.last().is_some_and(|last| *last >= parent) {
            return None;
        }
        parents.push(parent);
    }
    Some((cursor, parents))
}

#[cfg(feature = "search-perf")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum LeafDecline {
    ScopeMissing = 1,
    Unclassified,
    RootIdentity,
    NativeDrain,
    JournalInvalid,
    WatchGeneration,
    HistoryEvicted,
    FutureCursor,
    CacheStructure,
    ExternalStructure,
    IncompleteRename,
}

#[cfg(all(test, feature = "search-perf"))]
fn decode_leaf_refusal(frame: &[u8]) -> Option<&'static str> {
    let [VERIFIED_LEAVES_REFUSAL, code] = frame else {
        return None;
    };
    let reasons = [
        (LeafDecline::ScopeMissing, "scope_missing"),
        (LeafDecline::Unclassified, "unclassified"),
        (LeafDecline::RootIdentity, "root_identity"),
        (LeafDecline::NativeDrain, "native_drain"),
        (LeafDecline::JournalInvalid, "journal_invalid"),
        (LeafDecline::WatchGeneration, "watch_generation"),
        (LeafDecline::HistoryEvicted, "history_evicted"),
        (LeafDecline::FutureCursor, "future_cursor"),
        (LeafDecline::CacheStructure, "cache_structure"),
        (LeafDecline::ExternalStructure, "external_structure"),
        (LeafDecline::IncompleteRename, "incomplete_rename"),
    ];
    reasons
        .into_iter()
        .find_map(|(reason, label)| (reason as u8 == *code).then_some(label))
}

#[derive(PartialEq, Eq)]
struct RootIdentity {
    volume: u64,
    id: [u8; 16],
    attributes: u32,
    security: String,
    #[cfg(any(test, feature = "search-perf"))]
    volume_root: bool,
}

impl RootIdentity {
    fn open(root: &Path) -> Option<Self> {
        let file = fs::OpenOptions::new()
            .access_mode((FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | READ_CONTROL).0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
            .open(root)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_dir() || metadata.file_attributes() & crate::browser::REPARSE_POINT != 0 {
            return None;
        }
        // A path on a fixed drive may still lead to a remote drive via an ancestor link.
        let canonical = fs::canonicalize(root).ok()?;
        if !super::catalogue::fixed_drive(&canonical) {
            return None;
        }
        let handle = HANDLE(file.as_raw_handle());
        let mut fs_name = [0u16; 16];
        let mut identity = FILE_ID_INFO::default();
        unsafe {
            GetVolumeInformationByHandleW(handle, None, None, None, None, Some(&mut fs_name))
                .ok()?;
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut identity).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
            .ok()?;
        }
        if !fs_name.starts_with(&[b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0])
            || identity.FileId.Identifier == [0; 16]
        {
            return None;
        }
        Some(Self {
            volume: identity.VolumeSerialNumber,
            id: identity.FileId.Identifier,
            attributes: metadata.file_attributes(),
            security: root_security(handle)?,
            // A SUBST drive can open an ordinary NTFS directory. The native
            // volume proof cannot cover its root name via a parent watcher.
            #[cfg(any(test, feature = "search-perf"))]
            volume_root: volume_root_letter(root)
                .is_some_and(|letter| volume_root_letter(&canonical) == Some(letter)),
        })
    }
}

fn root_security(handle: HANDLE) -> Option<String> {
    let mask = OWNER_SECURITY_INFORMATION
        | GROUP_SECURITY_INFORMATION
        | DACL_SECURITY_INFORMATION
        | LABEL_SECURITY_INFORMATION;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut string = PWSTR::null();
    // Both functions allocate outputs with LocalAlloc. The caller owns them until copied.
    unsafe {
        if GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            mask,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let result = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            mask,
            &mut string,
            None,
        );
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        result.ok()?;
        let encoded = string.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(string.0.cast())));
        encoded
    }
}

#[derive(Default)]
struct Watches {
    roots: HashMap<PathBuf, Scope>,
}

impl Watches {
    fn register(&mut self, root: PathBuf) -> Option<Checkpoint> {
        let identity = RootIdentity::open(&root)?;
        if let Some(scope) = self.roots.get_mut(&root)
            && scope.identity == identity
            && let Some(cursor) = scope.journal.lock().unwrap().cursor()
        {
            scope.used = Instant::now();
            return Some(cursor);
        }
        self.roots.remove(&root);
        if self.roots.len() == MAX_SCOPES {
            let oldest = self
                .roots
                .iter()
                .min_by_key(|(_, scope)| scope.used)
                .map(|(path, _)| path.clone())?;
            self.roots.remove(&oldest);
        }
        let scope = Scope::open(&root, identity)?;
        let cursor = scope.journal.lock().unwrap().cursor()?;
        self.roots.insert(root, scope);
        Some(cursor)
    }

    fn changes(
        &mut self,
        root: &Path,
        since: &Checkpoint,
        verified: bool,
    ) -> Option<(Checkpoint, Vec<WatchChange>)> {
        let scope = self.scope_at_barrier(root, verified).ok()?;
        scope.journal.lock().unwrap().changes(since)
    }

    #[cfg(feature = "search-perf")]
    fn leaf_changes(
        &mut self,
        root: &Path,
        since: &Checkpoint,
    ) -> Result<(Checkpoint, Vec<u64>), LeafDecline> {
        let scope = self.roots.get(root).ok_or(LeafDecline::ScopeMissing)?;
        if !matches!(&scope.watch, ScopeWatch::Classified(_)) {
            return Err(LeafDecline::Unclassified);
        }
        if !scope.journal.lock().unwrap().valid {
            return Err(LeafDecline::JournalInvalid);
        }
        let scope = self
            .scope_at_barrier(root, true)
            .map_err(|failure| match failure {
                BarrierFailure::ScopeMissing => LeafDecline::ScopeMissing,
                BarrierFailure::NotNative => LeafDecline::Unclassified,
                BarrierFailure::RootIdentity => LeafDecline::RootIdentity,
                BarrierFailure::NativeDrain => LeafDecline::NativeDrain,
            })?;
        scope.journal.lock().unwrap().leaf_changes(since)
    }

    fn scope_at_barrier(
        &mut self,
        root: &Path,
        verified: bool,
    ) -> Result<&mut Scope, BarrierFailure> {
        let scope = self
            .roots
            .get_mut(root)
            .ok_or(BarrierFailure::ScopeMissing)?;
        if verified && !scope.watch.uses_native_coverage() {
            return Err(BarrierFailure::NotNative);
        }
        if RootIdentity::open(root).as_ref() != Some(&scope.identity) {
            scope.journal.lock().unwrap().valid = false;
            return Err(BarrierFailure::RootIdentity);
        }
        if !scope.watch.drain() {
            scope.journal.lock().unwrap().valid = false;
            return Err(BarrierFailure::NativeDrain);
        }
        if verified && RootIdentity::open(root).as_ref() != Some(&scope.identity) {
            scope.journal.lock().unwrap().valid = false;
            return Err(BarrierFailure::RootIdentity);
        }
        scope.used = Instant::now();
        Ok(scope)
    }
}

enum BarrierFailure {
    ScopeMissing,
    NotNative,
    RootIdentity,
    NativeDrain,
}

struct Scope {
    identity: RootIdentity,
    journal: Arc<Mutex<Journal>>,
    used: Instant,
    watch: ScopeWatch,
}

enum ScopeWatch {
    #[cfg(any(test, feature = "search-perf"))]
    Native(filtered_watch::Watch),
    #[cfg(feature = "search-perf")]
    Classified(filtered_watch::Watch),
    Legacy {
        security: security::Watch,
        _watcher: RecommendedWatcher,
    },
}

impl ScopeWatch {
    fn uses_native_coverage(&self) -> bool {
        match self {
            #[cfg(any(test, feature = "search-perf"))]
            Self::Native(_) => true,
            #[cfg(feature = "search-perf")]
            Self::Classified(_) => true,
            Self::Legacy { .. } => false,
        }
    }

    fn drain(&self) -> bool {
        match self {
            #[cfg(any(test, feature = "search-perf"))]
            Self::Native(watch) => watch.drain(),
            #[cfg(feature = "search-perf")]
            Self::Classified(watch) => watch.drain(),
            Self::Legacy { security, .. } => security.drain(),
        }
    }
}

impl Scope {
    fn open(root: &Path, identity: RootIdentity) -> Option<Self> {
        let watch = unsafe { CoCreateGuid().ok()? }.to_u128().to_le_bytes();
        #[cfg(any(test, feature = "search-perf"))]
        if identity.volume_root
            && std::env::var("ALTOVE_TEST_CHECKPOINT_PROJECTION").as_deref() == Ok("1")
        {
            #[cfg(feature = "search-perf")]
            {
                let journal = Arc::new(Mutex::new(Journal::new(watch)));
                let sink = journal.clone();
                let target = root.to_owned();
                if let Some(native) = filtered_watch::Watch::start_classified(root, move |batch| {
                    sink.lock().unwrap().classified_batch(&target, batch);
                })
                .filter(|native| native.watches_directory((identity.volume, identity.id)))
                {
                    return (RootIdentity::open(root).as_ref() == Some(&identity)).then_some(
                        Self {
                            identity,
                            journal,
                            used: Instant::now(),
                            watch: ScopeWatch::Classified(native),
                        },
                    );
                }
            }
            let journal = Arc::new(Mutex::new(Journal::new(watch)));
            let sink = journal.clone();
            let target = root.to_owned();
            if let Some(native) = filtered_watch::Watch::start(root, move |batch| {
                sink.lock().unwrap().native_batch(&target, batch);
            })
            .filter(|native| native.watches_directory((identity.volume, identity.id)))
            {
                return (RootIdentity::open(root).as_ref() == Some(&identity)).then_some(Self {
                    identity,
                    journal,
                    used: Instant::now(),
                    watch: ScopeWatch::Native(native),
                });
            }
        }
        let journal = Arc::new(Mutex::new(Journal::new(watch)));
        let security = security::Watch::start(root, journal.clone())?;
        let sink = journal.clone();
        let target = root.to_owned();
        let mut watcher =
            notify::recommended_watcher(move |event| sink.lock().unwrap().event(&target, event))
                .ok()?;
        watcher.watch(root, RecursiveMode::Recursive).ok()?;
        if let Some(parent) = root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            watcher.watch(parent, RecursiveMode::NonRecursive).ok()?;
        }
        (RootIdentity::open(root).as_ref() == Some(&identity)).then_some(Self {
            identity,
            journal,
            used: Instant::now(),
            watch: ScopeWatch::Legacy {
                security,
                _watcher: watcher,
            },
        })
    }
}

struct Change {
    sequence: u64,
    change: WatchChange,
    #[cfg(feature = "search-perf")]
    leaf: Option<filtered_watch::LeafNameChange>,
    bytes: usize,
}

struct Journal {
    watch: [u8; 16],
    latest: u64,
    floor: u64,
    #[cfg(feature = "search-perf")]
    leaf_floor: u64,
    retained_bytes: usize,
    changes: VecDeque<Change>,
    valid: bool,
}

impl Journal {
    fn new(watch: [u8; 16]) -> Self {
        Self {
            watch,
            latest: 0,
            floor: 0,
            #[cfg(feature = "search-perf")]
            leaf_floor: 0,
            retained_bytes: 0,
            changes: VecDeque::new(),
            valid: true,
        }
    }

    fn cursor(&self) -> Option<Checkpoint> {
        self.valid.then_some(Checkpoint {
            watch: self.watch,
            sequence: self.latest,
        })
    }

    #[cfg(any(test, feature = "search-perf"))]
    fn native_batch(&mut self, root: &Path, batch: Option<filtered_watch::ChangeBatch>) {
        let Some(batch) = batch else {
            self.valid = false;
            return;
        };
        for path in batch.paths {
            if !relative(&path) {
                self.valid = false;
                return;
            }
            if !super::catalogue::is_cache_path(&root.join(&path)) {
                self.push(path, batch.subtree);
            }
        }
    }

    #[cfg(feature = "search-perf")]
    fn classified_batch(&mut self, root: &Path, batch: Option<filtered_watch::Notification>) {
        match batch {
            Some(filtered_watch::Notification::LeafNames(changes)) => {
                for change in changes {
                    if !relative(&change.path) {
                        self.valid = false;
                        return;
                    }
                    if !super::catalogue::is_cache_path(&root.join(&change.path)) {
                        // Normal V4 replay still sees this as a structural name notification.
                        self.push_record(change.path, true, Some(change.identity));
                    }
                }
            }
            Some(filtered_watch::Notification::Paths(batch)) => {
                for path in batch.paths {
                    if !relative(&path) {
                        self.valid = false;
                        return;
                    }
                    if !super::catalogue::is_cache_path(&root.join(&path)) {
                        self.push(path, batch.subtree);
                    } else if batch.subtree
                        && let Some(sequence) = self.advance()
                    {
                        // An attribute change at an ignored cache name may affect
                        // another hard link. Decline leaf proof without adding
                        // an own-cache path to the legacy reconciliation list.
                        self.leaf_floor = sequence;
                    }
                }
            }
            None => self.valid = false,
        }
    }

    fn event(&mut self, root: &Path, event: notify::Result<Event>) {
        let Ok(event) = event else {
            self.valid = false;
            return;
        };
        if event.need_rescan() {
            self.valid = false;
            return;
        }
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        if event.paths.is_empty() {
            self.valid = false;
        }
        for path in event.paths {
            if super::catalogue::is_cache_path(&path) {
                continue;
            }
            if path == root
                && matches!(
                    event.kind,
                    EventKind::Modify(ModifyKind::Any | ModifyKind::Metadata(_))
                )
            {
                // The parent watch reports the root's timestamp when its children change.
                // Every cursor handoff independently checks its ACL, attributes and identity.
                continue;
            }
            if root.starts_with(&path) {
                self.valid = false;
                return;
            }
            if let Ok(path) = path.strip_prefix(root) {
                if !relative(path) {
                    self.valid = false;
                    return;
                }
                let subtree = matches!(
                    event.kind,
                    EventKind::Create(_)
                        | EventKind::Remove(_)
                        | EventKind::Modify(ModifyKind::Name(_))
                );
                self.push(path.to_owned(), subtree);
            }
        }
    }

    fn push(&mut self, path: PathBuf, subtree: bool) {
        self.push_record(
            path,
            subtree,
            #[cfg(feature = "search-perf")]
            None,
        );
    }

    fn push_record(
        &mut self,
        path: PathBuf,
        subtree: bool,
        #[cfg(feature = "search-perf")] leaf: Option<filtered_watch::LeafNameChange>,
    ) {
        let units = path.as_os_str().encode_wide().count();
        let bytes = path.as_os_str().len().max(units * 2) + size_of::<Change>();
        if !self.valid || units > MAX_PATH_UNITS || bytes > CHANGE_BYTES {
            self.valid = false;
            return;
        }
        let Some(next) = self.advance() else {
            return;
        };
        while self.changes.len() >= MAX_CHANGES || self.retained_bytes + bytes > CHANGE_BYTES {
            let old = self
                .changes
                .pop_front()
                .expect("over-limit journal is nonempty");
            self.retained_bytes -= old.bytes;
            self.floor = old.sequence;
        }
        self.retained_bytes += bytes;
        self.changes.push_back(Change {
            sequence: next,
            change: WatchChange { path, subtree },
            #[cfg(feature = "search-perf")]
            leaf,
            bytes,
        });
    }

    fn advance(&mut self) -> Option<u64> {
        let Some(next) = self.latest.checked_add(1).filter(|_| self.valid) else {
            self.valid = false;
            return None;
        };
        self.latest = next;
        Some(next)
    }

    fn changes(&self, since: &Checkpoint) -> Option<(Checkpoint, Vec<WatchChange>)> {
        let next = self.cursor_since(since)?;
        let mut indices = HashMap::<_, usize>::new();
        let mut paths: Vec<WatchChange> = Vec::new();
        for entry in self
            .changes
            .iter()
            .filter(|entry| entry.sequence > since.sequence)
        {
            if let Some(index) = indices.get(&entry.change.path) {
                paths[*index].subtree |= entry.change.subtree;
            } else {
                indices.insert(&entry.change.path, paths.len());
                paths.push(entry.change.clone());
            }
        }
        Some((next, paths))
    }

    fn cursor_since(&self, since: &Checkpoint) -> Option<Checkpoint> {
        if since.watch != self.watch || !(self.floor..=self.latest).contains(&since.sequence) {
            return None;
        }
        self.cursor()
    }

    #[cfg(feature = "search-perf")]
    fn leaf_changes(&self, since: &Checkpoint) -> Result<(Checkpoint, Vec<u64>), LeafDecline> {
        use filtered_watch::LeafAction;
        use std::collections::{BTreeSet, HashSet};

        if since.watch != self.watch {
            return Err(LeafDecline::WatchGeneration);
        }
        if since.sequence < self.floor {
            return Err(LeafDecline::HistoryEvicted);
        }
        if since.sequence > self.latest {
            return Err(LeafDecline::FutureCursor);
        }
        if since.sequence < self.leaf_floor {
            return Err(LeafDecline::CacheStructure);
        }
        let next = self.cursor().ok_or(LeafDecline::JournalInvalid)?;
        let mut parents = BTreeSet::new();
        let mut renaming = HashSet::new();
        for entry in self
            .changes
            .iter()
            .filter(|entry| entry.sequence > since.sequence)
        {
            if entry.change.subtree {
                let leaf = entry.leaf.ok_or(LeafDecline::ExternalStructure)?;
                parents.insert(leaf.parent);
                match leaf.action {
                    LeafAction::RenameOld if !renaming.insert(leaf.file) => {
                        return Err(LeafDecline::IncompleteRename);
                    }
                    LeafAction::RenameNew if !renaming.remove(&leaf.file) => {
                        return Err(LeafDecline::IncompleteRename);
                    }
                    _ => {}
                }
            }
        }
        renaming
            .is_empty()
            .then(|| (next, parents.into_iter().collect()))
            .ok_or(LeafDecline::IncompleteRename)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::windows::process::CommandExt, process::Command};

    #[test]
    fn journal_honors_cursor_boundaries_and_deduplicates_paths() {
        let mut journal = Journal::new([1; 16]);
        let start = journal.cursor().unwrap();
        journal.push("a".into(), false);
        journal.push("a".into(), true);
        journal.push("b".into(), false);
        let (next, paths) = journal.changes(&start).unwrap();
        assert_eq!(next.sequence, 3);
        assert_eq!(
            paths,
            [
                WatchChange {
                    path: "a".into(),
                    subtree: true
                },
                WatchChange {
                    path: "b".into(),
                    subtree: false
                }
            ]
        );
        assert!(journal.changes(&next).unwrap().1.is_empty());
        for _ in 0..MAX_CHANGES {
            journal.push("a".into(), false);
        }
        assert!(journal.changes(&start).is_none());
        assert!(journal.changes(&next).is_some());
        assert!(
            journal
                .changes(&Checkpoint {
                    watch: [2; 16],
                    ..next.clone()
                })
                .is_none()
        );
        journal.valid = false;
        assert!(journal.changes(&next).is_none());
    }

    #[test]
    fn wire_roundtrips_lossless_names_and_rejects_paths_outside_the_root() {
        let point = Checkpoint {
            watch: [3; 16],
            sequence: u64::MAX,
        };
        let name = WatchChange {
            path: PathBuf::from(OsString::from_wide(&[b'x' as u16, 0xd800])),
            subtree: true,
        };
        let reply = encode_reply(&point, std::slice::from_ref(&name), LEGACY_REPLY).unwrap();
        assert_eq!(
            decode_reply(&reply, LEGACY_REPLY),
            Some((point.clone(), vec![name]))
        );
        assert!(decode_reply(&reply[..reply.len() - 1], LEGACY_REPLY).is_none());
        for path in [PathBuf::from(r"..\other"), PathBuf::from(r"C:\outside")] {
            assert!(
                decode_reply(
                    &encode_reply(
                        &point,
                        &[WatchChange {
                            path,
                            subtree: false
                        }],
                        LEGACY_REPLY,
                    )
                    .unwrap(),
                    LEGACY_REPLY,
                )
                .is_none()
            );
        }
        assert_eq!(
            Request::decode(&Request::Stop.encode().unwrap()),
            Some(Request::Stop)
        );
        assert!(Request::decode(b"ASW2\x03extra").is_none());
    }

    #[test]
    fn verified_wire_requires_an_explicit_reply_and_volume_root() {
        let point = Checkpoint {
            watch: [4; 16],
            sequence: 1,
        };
        let legacy = encode_reply(&point, &[], LEGACY_REPLY).unwrap();
        let verified = encode_reply(&point, &[], VERIFIED_REPLY).unwrap();
        assert!(decode_reply(&legacy, VERIFIED_REPLY).is_none());
        assert!(decode_reply(&verified, LEGACY_REPLY).is_none());
        assert!(decode_reply(&[0], VERIFIED_REPLY).is_none());
        assert_eq!(
            decode_reply(&verified, VERIFIED_REPLY),
            Some((point.clone(), Vec::new()))
        );

        let root = PathBuf::from(r"C:\");
        let legacy_request = Request::Changes(root.clone(), point.clone(), false);
        let verified_request = Request::Changes(root, point.clone(), true);
        assert_eq!(legacy_request.encode().unwrap()[MAGIC.len()], 2);
        assert_eq!(verified_request.encode().unwrap()[MAGIC.len()], 4);
        let subtree = Request::Changes(PathBuf::from(r"C:\folder"), point, true);
        assert!(Request::decode(&subtree.encode().unwrap()).is_none());
        assert_eq!(volume_root_letter(Path::new(r"C:\")), Some(b'C'));
        assert_eq!(volume_root_letter(Path::new(r"\\?\C:\")), Some(b'C'));
        assert_eq!(volume_root_letter(Path::new(r"C:\folder")), None);
        assert_eq!(volume_root_letter(Path::new(r"\\server\share\")), None);
    }

    #[test]
    fn native_batches_distinguish_metadata_and_invalidate_lost_coverage() {
        let mut journal = Journal::new([5; 16]);
        let initial = journal.cursor().unwrap();
        let root = Path::new(r"C:\");
        let path = PathBuf::from("altove-native-watch-fixture.txt");
        journal.native_batch(
            root,
            Some(filtered_watch::ChangeBatch {
                paths: vec![path.clone()],
                subtree: false,
            }),
        );
        assert_eq!(
            journal.changes(&initial).unwrap().1,
            [WatchChange {
                path: path.clone(),
                subtree: false,
            }]
        );
        journal.native_batch(
            root,
            Some(filtered_watch::ChangeBatch {
                paths: vec![path.clone()],
                subtree: true,
            }),
        );
        assert_eq!(
            journal.changes(&initial).unwrap().1,
            [WatchChange {
                path,
                subtree: true,
            }]
        );
        journal.native_batch(root, None);
        assert!(journal.changes(&initial).is_none());
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn leaf_wire_keeps_the_old_replies_distinct_and_validates_parent_ids() {
        let point = Checkpoint {
            watch: [7; 16],
            sequence: 42,
        };
        let command = Request::VerifiedLeaves(PathBuf::from(r"C:\"), point.clone());
        assert_eq!(command.encode().unwrap()[MAGIC.len()], 5);
        assert_eq!(Request::decode(&command.encode().unwrap()), Some(command));
        let subtree = Request::VerifiedLeaves(PathBuf::from(r"C:\folder"), point.clone());
        assert!(Request::decode(&subtree.encode().unwrap()).is_none());

        let reply = encode_leaf_reply(&point, &[8, 20]).unwrap();
        assert_eq!(
            decode_leaf_reply(&reply),
            Some((point.clone(), vec![8, 20]))
        );
        assert!(decode_reply(&reply, VERIFIED_REPLY).is_none());
        assert!(decode_leaf_reply(&encode_reply(&point, &[], VERIFIED_REPLY).unwrap()).is_none());
        assert!(decode_leaf_reply(&reply[..reply.len() - 1]).is_none());
        for parents in [[0, 8], [8, 8], [20, 8], [8, u64::MAX]] {
            assert!(decode_leaf_reply(&encode_leaf_reply(&point, &parents).unwrap()).is_none());
        }
        let refusal = [VERIFIED_LEAVES_REFUSAL, LeafDecline::CacheStructure as u8];
        assert_eq!(decode_leaf_refusal(&refusal), Some("cache_structure"));
        assert!(decode_leaf_reply(&refusal).is_none());
        assert!(decode_reply(&refusal, LEGACY_REPLY).is_none());
        assert!(decode_leaf_refusal(&[VERIFIED_LEAVES_REFUSAL, u8::MAX]).is_none());
        assert!(decode_leaf_refusal(&[refusal[0], refusal[1], 0]).is_none());
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn leaf_journal_rejects_partial_renames_structure_and_evicted_history() {
        use filtered_watch::{LeafAction, LeafNameChange, LeafPathChange, Notification};

        let mut journal = Journal::new([8; 16]);
        let start = journal.cursor().unwrap();
        let root = Path::new(r"C:\");
        let original = PathBuf::from(r"old\file.txt");
        let new = PathBuf::from(r"new\file.txt");
        let rename = |path, parent, action| {
            Some(Notification::LeafNames(vec![LeafPathChange {
                path,
                identity: LeafNameChange {
                    file: 15,
                    parent,
                    action,
                },
            }]))
        };
        journal.classified_batch(root, rename(original.clone(), 20, LeafAction::RenameOld));
        let partial = journal.cursor().unwrap();
        assert_eq!(
            journal.leaf_changes(&start),
            Err(LeafDecline::IncompleteRename)
        );
        journal.classified_batch(root, rename(new.clone(), 8, LeafAction::RenameNew));
        let (after, parents) = journal.leaf_changes(&start).unwrap();
        assert_eq!(parents, [8, 20]);
        assert_eq!(
            journal.leaf_changes(&partial),
            Err(LeafDecline::IncompleteRename)
        );
        let (_, paths) = journal.changes(&start).unwrap();
        assert_eq!(
            paths
                .iter()
                .map(|change| change.path.clone())
                .collect::<Vec<_>>(),
            [original, new]
        );
        assert!(paths.iter().all(|path| path.subtree));

        journal.classified_batch(
            root,
            Some(Notification::Paths(filtered_watch::ChangeBatch {
                paths: vec![PathBuf::from("directory")],
                subtree: true,
            })),
        );
        assert_eq!(
            journal.leaf_changes(&after),
            Err(LeafDecline::ExternalStructure)
        );
        let structural = journal.cursor().unwrap();
        for _ in 0..MAX_CHANGES {
            journal.push(PathBuf::from("data.txt"), false);
        }
        assert_eq!(
            journal.leaf_changes(&after),
            Err(LeafDecline::HistoryEvicted)
        );
        assert!(journal.leaf_changes(&structural).unwrap().1.is_empty());
        journal.classified_batch(root, None);
        assert_eq!(
            journal.leaf_changes(&structural),
            Err(LeafDecline::JournalInvalid)
        );
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn leaf_journal_excludes_only_the_own_cache_subtree() {
        use filtered_watch::{LeafAction, LeafNameChange, LeafPathChange, Notification};
        let cache = super::super::catalogue::cache_dir().unwrap();
        let root = cache.ancestors().last().unwrap();
        let inside = cache
            .join("temporary.txt")
            .strip_prefix(root)
            .unwrap()
            .to_owned();
        let outside = cache
            .with_file_name("search-cache-neighbor")
            .join("temporary.txt")
            .strip_prefix(root)
            .unwrap()
            .to_owned();

        let mut journal = Journal::new([9; 16]);
        let start = journal.cursor().unwrap();
        journal.classified_batch(
            root,
            Some(Notification::LeafNames(vec![
                LeafPathChange {
                    path: inside.clone(),
                    identity: LeafNameChange {
                        file: 21,
                        parent: 8,
                        action: LeafAction::Added,
                    },
                },
                LeafPathChange {
                    path: outside.clone(),
                    identity: LeafNameChange {
                        file: 22,
                        parent: 9,
                        action: LeafAction::Added,
                    },
                },
            ])),
        );
        let (cache_unaffected, parents) = journal.leaf_changes(&start).unwrap();
        assert_eq!(parents, [9]);
        journal.classified_batch(
            root,
            Some(Notification::Paths(filtered_watch::ChangeBatch {
                paths: vec![inside.clone()],
                subtree: false,
            })),
        );
        assert_eq!(journal.leaf_changes(&start).unwrap().0, cache_unaffected);
        journal.classified_batch(
            root,
            Some(Notification::Paths(filtered_watch::ChangeBatch {
                paths: vec![inside],
                subtree: true,
            })),
        );
        assert_eq!(
            journal.leaf_changes(&cache_unaffected),
            Err(LeafDecline::CacheStructure)
        );
        assert_eq!(
            journal.changes(&start).unwrap().1,
            [WatchChange {
                path: outside,
                subtree: true
            }]
        );
        assert!(
            journal
                .leaf_changes(&journal.cursor().unwrap())
                .unwrap()
                .1
                .is_empty()
        );
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn classified_watch_tracks_live_file_parent_ids_and_rejects_directory_renames() {
        use super::super::local_directory::mft_scope_identity;
        use std::sync::atomic::AtomicUsize;

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                for path in ["a/old.txt", "b/new.txt"] {
                    let _ = fs::remove_file(self.0.join(path));
                }
                for path in ["a", "b", "c"] {
                    let _ = fs::remove_dir(self.0.join(path));
                }
                let _ = fs::remove_dir(&self.0);
            }
        }
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "altove-watch-leaves-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        fs::create_dir(&fixture.0).unwrap();
        let a = fixture.0.join("a");
        let b = fixture.0.join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("old.txt"), []).unwrap();
        let mut expected = [
            mft_scope_identity(&a).unwrap().1,
            mft_scope_identity(&b).unwrap().1,
        ];
        expected.sort_unstable();

        let journal = Arc::new(Mutex::new(Journal::new([10; 16])));
        let start = journal.lock().unwrap().cursor().unwrap();
        let sink = journal.clone();
        let root = fixture.0.clone();
        let (changed, events) = flume::unbounded();
        let watch = filtered_watch::Watch::start_classified(&fixture.0, move |change| {
            sink.lock().unwrap().classified_batch(&root, change);
            let _ = changed.send(());
        })
        .unwrap();
        assert!(watch.watches_ntfs_directory(mft_scope_identity(&fixture.0).unwrap()));
        fs::rename(a.join("old.txt"), b.join("new.txt")).unwrap();

        let until = Instant::now() + Duration::from_secs(5);
        let after = loop {
            if let Ok((next, parents)) = journal.lock().unwrap().leaf_changes(&start)
                && parents == expected
            {
                break next;
            }
            events
                .recv_deadline(until)
                .expect("the rename did not report both leaf parent IDs");
        };
        assert!(watch.drain());
        fs::rename(&a, fixture.0.join("c")).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while journal.lock().unwrap().leaf_changes(&after).is_ok() {
            events
                .recv_deadline(until)
                .expect("the directory rename did not invalidate leaf proof");
        }
    }

    #[test]
    #[ignore = "requires a release app in ALTOVE_TEST_RESIDENT_WATCH and an empty LOCALAPPDATA under target"]
    fn worker_replays_a_change_for_a_new_client_and_stops() {
        struct StopWorker;
        impl Drop for StopWorker {
            fn drop(&mut self) {
                let _ = stop_worker();
            }
        }

        let profile = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
        let target = std::env::current_dir()
            .unwrap()
            .join("target")
            .canonicalize()
            .unwrap();
        assert!(profile.canonicalize().unwrap().starts_with(&target));
        let settings = profile.join("Altove");
        fs::create_dir_all(&settings).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(settings.join("settings.json"))
            .unwrap()
            .write_all(br#"{"watch_search_after_exit":true,"search_index_disk_gib":4}"#)
            .unwrap();
        let root = profile.join("resident-fixture");
        fs::create_dir(&root).unwrap();
        let permission_change = root.join("permissions");
        fs::create_dir(&permission_change).unwrap();
        let timestamp_change = root.join("timestamp");
        fs::create_dir(&timestamp_change).unwrap();
        let _stop = StopWorker;
        set_enabled(true);
        let original = register(&root).expect("new watch registered");
        thread::sleep(Duration::from_millis(u64::from(POLICY_POLL_MS) + 60));
        let changed = root.join("新しい項目.txt");
        fs::write(&changed, b"created after the first client disconnected").unwrap();
        let changed_acl = Command::new("icacls.exe")
            .arg(&permission_change)
            .arg("/inheritance:d")
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .unwrap();
        assert!(changed_acl.status.success(), "{changed_acl:?}");
        fs::OpenOptions::new()
            .access_mode(windows::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(&timestamp_change)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
            .unwrap();

        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "search::resident_watch::tests::worker_second_client",
                "--exact",
                "--ignored",
            ])
            .env("ALTOVE_TEST_RESIDENT_CLIENT_ROOT", &root)
            .env(
                "ALTOVE_TEST_RESIDENT_CLIENT_CURSOR",
                serde_json::to_string(&original).unwrap(),
            )
            .creation_flags(CREATE_NO_WINDOW.0)
            .status()
            .unwrap();
        assert!(status.success());

        let stopped = Command::new(worker_binary().unwrap())
            .arg(STOP_WORKER)
            .creation_flags(CREATE_NO_WINDOW.0)
            .status()
            .unwrap();
        assert!(stopped.success());
        assert!(changes(&root, &original).is_none());
        set_enabled(false);
    }

    #[test]
    #[ignore = "invoked in a separate client process by the resident lifecycle test"]
    fn worker_second_client() {
        let root = PathBuf::from(std::env::var_os("ALTOVE_TEST_RESIDENT_CLIENT_ROOT").unwrap());
        let original: Checkpoint =
            serde_json::from_str(&std::env::var("ALTOVE_TEST_RESIDENT_CLIENT_CURSOR").unwrap())
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        set_enabled(true);
        loop {
            let (position, paths) = changes(&root, &original).expect("same continuous watch");
            let changed = |name, subtree| {
                paths
                    .iter()
                    .any(|change| change.path == root.join(name) && change.subtree == subtree)
            };
            if changed("新しい項目.txt", true)
                && changed("permissions", true)
                && changed("timestamp", false)
            {
                assert!(position.sequence > original.sequence);
                return;
            }
            assert!(Instant::now() < deadline, "file change was not delivered");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

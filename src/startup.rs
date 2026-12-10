use std::{
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
            ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_GROUPS,
            TOKEN_QUERY, TokenLogonSid,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_ID_INFO,
            FILE_SHARE_MODE, FileIdInfo, FindClose, FindFirstFileW, GetFileInformationByHandleEx,
            OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
            SECURITY_SQOS_PRESENT, WIN32_FIND_DATAW, WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeServerProcessId, PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_TYPE_MESSAGE, SetNamedPipeHandleState,
            },
            StationsAndDesktops::{
                GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::WindowsAndMessaging::AllowSetForegroundWindow,
    },
    core::{PCWSTR, PWSTR},
};

const OPEN_MAGIC: &[u8; 4] = b"ALT1";
const SELECT_MAGIC: &[u8; 4] = b"SEL1";
const MAX_UNITS: usize = 32_767;
const MAX_FRAME: usize = MAX_UNITS * 2 + OPEN_MAGIC.len();
const IO_TIMEOUT_MS: u32 = 2_000;
const UI_TIMEOUT: Duration = Duration::from_millis(1_500);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Default,
    Folder(PathBuf),
    Select(PathBuf),
}

impl Target {
    pub(crate) fn from_args(mut arguments: impl Iterator<Item = OsString>) -> io::Result<Self> {
        let Some(argument) = arguments.next() else {
            return Ok(Self::Default);
        };
        if argument == "--select" {
            let error = || {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--select には項目の絶対パスを1つ指定する",
                )
            };
            let path = PathBuf::from(arguments.next().ok_or_else(error)?);
            if !path.is_absolute() || arguments.next().is_some() {
                return Err(error());
            }
            let mut path = std::path::absolute(path)?;
            if !can_select(&path) {
                return Err(error());
            }
            if let Some(name) = find_literal_name(&path) {
                path.set_file_name(name);
            }
            return Ok(Self::Select(path));
        }
        let path = PathBuf::from(argument);
        Ok(Self::Folder(std::path::absolute(&path).unwrap_or(path)))
    }
}

fn can_select(path: &Path) -> bool {
    path.is_absolute() && path.file_name().is_some()
}

fn find_literal_name(path: &Path) -> Option<OsString> {
    // FindFirstFileW accepts wildcard patterns. Selection must resolve a single literal name.
    if path.components().any(|component| {
        matches!(component, Component::Normal(part) if part.encode_wide().any(|unit| unit == 0 || unit == u16::from(b'*') || unit == u16::from(b'?')))
    }) {
        return None;
    }
    let mut query: Vec<_> = path.as_os_str().encode_wide().collect();
    while query
        .last()
        .is_some_and(|unit| *unit == u16::from(b'\\') || *unit == u16::from(b'/'))
    {
        query.pop();
    }
    query.push(0);
    let mut data = WIN32_FIND_DATAW::default();
    // The returned name is the directory entry itself, including when it is a symbolic link.
    let search = unsafe { FindFirstFileW(PCWSTR(query.as_ptr()), &mut data) }.ok()?;
    let _ = unsafe { FindClose(search) };
    let length = data.cFileName.iter().position(|unit| *unit == 0)?;
    Some(OsString::from_wide(&data.cFileName[..length]))
}

pub(crate) struct Request {
    pub target: Target,
    pub completed: flume::Sender<bool>,
}

pub(crate) fn connect(target: &Target) -> io::Result<Option<flume::Receiver<Request>>> {
    let sid = logon_sid(unsafe { GetCurrentProcess() })?;
    let name = pipe_name(&sid, &std::env::current_exe()?)?;
    let frame = encode(target)?;
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        match create_server(&name, &sid) {
            Ok(pipe) => {
                let (sender, receiver) = flume::bounded(16);
                std::thread::Builder::new()
                    .name("altove-startup".into())
                    .spawn(move || serve(pipe, sender))?;
                return Ok(Some(receiver));
            }
            Err(error)
                if [
                    ERROR_ACCESS_DENIED.to_hresult(),
                    ERROR_PIPE_BUSY.to_hresult(),
                ]
                .contains(&error.code()) => {}
            Err(error) => return Err(error.into()),
        }

        match open_client(&name) {
            Ok(pipe) => {
                let (pid, server_sid) = server_identity(raw(&pipe))?;
                if server_sid != sid {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Altove startup pipe belongs to a different Windows logon",
                    ));
                }
                let _ = unsafe { AllowSetForegroundWindow(pid) };
                let pipe = raw(&pipe);
                write(pipe, &frame)?;
                let mut result = [0];
                if read(pipe, &mut result)? == 1 && result == [1] {
                    return Ok(None);
                }
                return Err(io::Error::other(
                    "existing Altove process rejected the startup request",
                ));
            }
            Err(error)
                if [
                    ERROR_PIPE_BUSY.to_hresult(),
                    ERROR_FILE_NOT_FOUND.to_hresult(),
                ]
                .contains(&error.code())
                    && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

pub(crate) fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

pub(crate) fn server_identity(pipe: HANDLE) -> io::Result<(u32, String)> {
    let mut pid = 0;
    unsafe { GetNamedPipeServerProcessId(pipe, &mut pid)? };
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? };
    let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
    Ok((pid, logon_sid(raw(&process))?))
}

pub(crate) fn logon_sid(process: HANDLE) -> io::Result<String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let token = raw(&token);
    let mut bytes = 0;
    let _ = unsafe { GetTokenInformation(token, TokenLogonSid, None, 0, &mut bytes) };
    if (bytes as usize) < size_of::<TOKEN_GROUPS>() {
        return Err(io::Error::other("missing Windows logon SID"));
    }
    let mut data = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token,
            TokenLogonSid,
            Some(data.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )?
    };
    let groups = unsafe { &*data.as_ptr().cast::<TOKEN_GROUPS>() };
    if groups.GroupCount != 1 {
        return Err(io::Error::other("unexpected Windows logon SID count"));
    }
    let mut sid = PWSTR::null();
    unsafe {
        ConvertSidToStringSidW(groups.Groups[0].Sid, &mut sid)?;
        let result = sid.to_string().map_err(io::Error::other);
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
        result
    }
}

fn object_name(handle: HANDLE) -> io::Result<OsString> {
    let mut bytes = 0;
    let _ = unsafe { GetUserObjectInformationW(handle, UOI_NAME, None, 0, Some(&mut bytes)) };
    if bytes < 2 {
        return Err(io::Error::other(
            "missing Windows desktop or window station name",
        ));
    }
    let mut data = vec![0u16; (bytes as usize).div_ceil(2)];
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(data.as_mut_ptr().cast()),
            bytes,
            None,
        )?
    };
    let end = data
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(data.len());
    Ok(OsString::from_wide(&data[..end]))
}

fn pipe_name(sid: &str, executable: &Path) -> io::Result<Vec<u16>> {
    let station = unsafe { GetProcessWindowStation()? };
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId())? };
    let mut scope = DefaultHasher::new();
    object_name(HANDLE(station.0))?.hash(&mut scope);
    object_name(HANDLE(desktop.0))?.hash(&mut scope);
    if let Some(profile) = std::env::var_os("LOCALAPPDATA") {
        let profile = PathBuf::from(profile);
        profile.canonicalize().unwrap_or(profile).hash(&mut scope);
    }
    // An earlier build running in this profile must never receive the new
    // executable's startup request. File identity also covers upgrades that
    // reuse the install path and product version.
    env!("CARGO_PKG_VERSION").hash(&mut scope);
    let executable = executable
        .canonicalize()
        .unwrap_or_else(|_| executable.to_path_buf());
    executable.hash(&mut scope);
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .access_mode(0)
        .open(executable)
    {
        if let Ok(metadata) = file.metadata() {
            metadata.creation_time().hash(&mut scope);
            metadata.last_write_time().hash(&mut scope);
            metadata.file_size().hash(&mut scope);
        }
        let mut id = FILE_ID_INFO::default();
        // This handle is queried for metadata only. No executable data is read.
        if unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        }
        .is_ok()
        {
            id.VolumeSerialNumber.hash(&mut scope);
            id.FileId.Identifier.hash(&mut scope);
        }
    }
    Ok(wide(format!(
        r"\\.\pipe\Altove-v2-{sid}-{:016x}",
        scope.finish()
    )))
}

pub(crate) fn create_server(name: &[u16], sid: &str) -> windows::core::Result<OwnedHandle> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let sddl = wide(format!("D:P(A;;GA;;;{sid})"));
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let pipe = CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            MAX_FRAME as u32,
            MAX_FRAME as u32,
            IO_TIMEOUT_MS,
            Some(&attributes),
        );
        let result = if pipe.is_invalid() {
            Err(windows::core::Error::from_win32())
        } else {
            Ok(OwnedHandle::from_raw_handle(pipe.0))
        };
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        result
    }
}

pub(crate) fn open_client(name: &[u16]) -> windows::core::Result<OwnedHandle> {
    unsafe {
        let handle = CreateFileW(
            PCWSTR(name.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )?;
        let pipe = OwnedHandle::from_raw_handle(handle.0);
        SetNamedPipeHandleState(handle, Some(&PIPE_READMODE_MESSAGE), None, None)?;
        Ok(pipe)
    }
}

fn serve(pipe: OwnedHandle, sender: flume::Sender<Request>) {
    let pipe_handle = raw(&pipe);
    let mut frame = vec![0; MAX_FRAME];
    while !sender.is_disconnected() {
        let connection = overlapped(pipe_handle, None, |state| unsafe {
            ConnectNamedPipe(pipe_handle, Some(state))
        });
        if let Err(error) = connection
            && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
        {
            break;
        }
        let accepted = read(pipe_handle, &mut frame)
            .ok()
            .and_then(|length| decode(&frame[..length]))
            .is_some_and(|target| {
                let (completed, result) = flume::bounded(1);
                sender.try_send(Request { target, completed }).is_ok()
                    && result.recv_timeout(UI_TIMEOUT).unwrap_or(false)
            });
        if write(pipe_handle, &[u8::from(accepted)]).is_ok() {
            // Disconnect discards unread bytes. Let the launcher read its reply and close first.
            let _ = read(pipe_handle, &mut [0]);
        }
        let _ = unsafe { DisconnectNamedPipe(pipe_handle) };
    }
}

pub(crate) fn overlapped(
    pipe: HANDLE,
    timeout: Option<u32>,
    begin: impl FnOnce(&mut OVERLAPPED) -> windows::core::Result<()>,
) -> windows::core::Result<usize> {
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null())? };
    let _event = unsafe { OwnedHandle::from_raw_handle(event.0) };
    let mut state = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut transferred = 0;
    if let Err(error) = begin(&mut state) {
        if error.code() != ERROR_IO_PENDING.to_hresult() {
            return Err(error);
        }
        unsafe {
            if let Some(timeout) = timeout {
                if let Err(error) =
                    GetOverlappedResultEx(pipe, &state, &mut transferred, timeout, false)
                {
                    let _ = CancelIoEx(pipe, Some(&state));
                    // Finish cancellation before Windows can no longer access the state or buffer.
                    let _ = GetOverlappedResult(pipe, &state, &mut transferred, true);
                    return Err(error);
                }
            } else {
                GetOverlappedResult(pipe, &state, &mut transferred, true)?;
            }
        }
    } else {
        unsafe { GetOverlappedResult(pipe, &state, &mut transferred, false)? };
    }
    Ok(transferred as usize)
}

pub(crate) fn read(pipe: HANDLE, buffer: &mut [u8]) -> windows::core::Result<usize> {
    overlapped(pipe, Some(IO_TIMEOUT_MS), |state| unsafe {
        ReadFile(pipe, Some(buffer), None, Some(state))
    })
}

pub(crate) fn write(pipe: HANDLE, buffer: &[u8]) -> io::Result<()> {
    let length = overlapped(pipe, Some(IO_TIMEOUT_MS), |state| unsafe {
        WriteFile(pipe, Some(buffer), None, Some(state))
    })?;
    if length != buffer.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "incomplete Altove startup request",
        ));
    }
    Ok(())
}

fn encode(target: &Target) -> io::Result<Vec<u8>> {
    let (magic, path) = match target {
        Target::Default => return Ok(OPEN_MAGIC.to_vec()),
        Target::Folder(path) => (OPEN_MAGIC, path),
        Target::Select(path) if can_select(path) => (SELECT_MAGIC, path),
        Target::Select(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "selection path must be an absolute item path",
            ));
        }
    };
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "startup path must be absolute",
        ));
    }
    let mut frame = magic.to_vec();
    for unit in path.as_os_str().encode_wide() {
        if frame.len() == MAX_FRAME || unit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid startup path length or content",
            ));
        }
        frame.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(frame)
}

fn decode(frame: &[u8]) -> Option<Target> {
    if frame.len() > MAX_FRAME || !frame.len().is_multiple_of(2) {
        return None;
    }
    let (select, body) = if let Some(body) = frame.strip_prefix(OPEN_MAGIC) {
        if body.is_empty() {
            return Some(Target::Default);
        }
        (false, body)
    } else {
        (true, frame.strip_prefix(SELECT_MAGIC)?)
    };
    let path = body
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect::<Vec<_>>();
    if path.contains(&0) {
        return None;
    }
    let path = PathBuf::from(OsString::from_wide(&path));
    if select {
        can_select(&path).then_some(Target::Select(path))
    } else {
        path.is_absolute().then_some(Target::Folder(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_scope_matches_path_aliases_and_separates_installed_replacements() {
        let root =
            std::env::temp_dir().join(format!("altove-startup-image-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let image = root.join("altove.exe");
        let replacement = root.join("update.exe");
        let retired = root.join("retired.exe");
        std::fs::write(&image, b"old").unwrap();
        std::fs::write(&replacement, b"new").unwrap();
        let before = pipe_name("test-logon", &image).unwrap();
        let alias = pipe_name("test-logon", &root.join(r".\altove.exe")).unwrap();
        let other = pipe_name("test-logon", &replacement).unwrap();
        std::fs::rename(&image, &retired).unwrap();
        std::fs::rename(&replacement, &image).unwrap();
        let updated = pipe_name("test-logon", &image).unwrap();

        std::fs::remove_file(&image).unwrap();
        std::fs::remove_file(&retired).unwrap();
        std::fs::remove_dir(&root).unwrap();
        assert_eq!(before, alias);
        assert_ne!(before, other);
        assert_ne!(before, updated);
    }

    #[test]
    fn startup_arguments_distinguish_folder_open_from_selection() {
        let parse = |args: &[&str]| Target::from_args(args.iter().copied().map(OsString::from));
        let item = r"C:\A folder\日本語.txt";
        assert_eq!(parse(&[]).unwrap(), Target::Default);
        assert_eq!(
            parse(&[r"C:\A folder"]).unwrap(),
            Target::Folder(r"C:\A folder".into())
        );
        assert_eq!(
            parse(&["--select", item]).unwrap(),
            Target::Select(item.into())
        );
        for invalid in [
            vec!["--select"],
            vec!["--select", "relative.txt"],
            vec!["--select", r"C:\"],
            vec!["--select", item, "extra"],
        ] {
            assert_eq!(
                parse(&invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn startup_selection_resolves_literal_name_without_wildcard_expansion() {
        let parent =
            std::env::temp_dir().join(format!("altove-startup-select-{}", std::process::id()));
        std::fs::create_dir(&parent).unwrap();
        let item = parent.join("Mixed Case 日本語.txt");
        drop(std::fs::File::create_new(&item).unwrap());

        let parse = |requested: PathBuf| {
            Target::from_args([OsString::from("--select"), requested.into_os_string()].into_iter())
        };
        let alternate = parse(parent.join(r"subdirectory\..\mixed case 日本語.txt"));
        let wildcard_path = parent.join("Mixed Case *.txt");
        let wildcard = parse(wildcard_path.clone());

        std::fs::remove_file(&item).unwrap();
        std::fs::remove_dir(&parent).unwrap();
        assert_eq!(alternate.unwrap(), Target::Select(item));
        assert_eq!(wildcard.unwrap(), Target::Select(wildcard_path));
    }

    #[test]
    fn startup_request_frames_preserve_native_paths_and_reject_bad_messages() {
        let path = PathBuf::from(OsString::from_wide(&[67, 58, 92, 0xdc00]));
        let folder = Target::Folder(path.clone());
        let selection = Target::Select(path);
        let old_folder_frame = b"ALT1C\0:\0\\\0\0\xdc";
        assert_eq!(encode(&folder).unwrap(), old_folder_frame);
        assert_eq!(decode(old_folder_frame), Some(folder));
        assert_eq!(decode(&encode(&selection).unwrap()), Some(selection));
        assert_eq!(encode(&Target::Default).unwrap(), b"ALT1");
        assert_eq!(decode(b"ALT1"), Some(Target::Default));
        assert_eq!(decode(b"ALT1\0"), None);
        assert_eq!(decode(b"ALT1\0\0"), None);
        assert_eq!(decode(b"SEL1"), None);
        assert_eq!(decode(b"SEL1C\0:\0\\\0"), None);
        assert_eq!(decode(b"SEL1C\0:\0\\\0a\0\0\0"), None);
        assert_eq!(decode(b"NEW1"), None);
        assert_eq!(decode(&vec![0; MAX_FRAME + 2]), None);
        assert!(encode(&Target::Folder("relative".into())).is_err());
        assert!(encode(&Target::Select("relative".into())).is_err());
    }

    #[test]
    fn startup_selection_path_limits_match_folder_limits() {
        let path = format!(r"C:\{}", "a".repeat(MAX_UNITS - 3));
        let selection = Target::Select(PathBuf::from(&path));
        let frame = encode(&selection).unwrap();
        assert_eq!(frame.len(), MAX_FRAME);
        assert_eq!(decode(&frame), Some(selection));
        assert!(encode(&Target::Select(format!("{path}a").into())).is_err());
    }

    #[test]
    fn same_logon_client_delivers_one_native_path_and_receives_window_result() {
        let sid = logon_sid(unsafe { GetCurrentProcess() }).unwrap();
        for (target, accepted) in [
            (Target::Folder(r"C:\A folder\日本語".into()), true),
            (Target::Select(r"C:\A folder\日本語.txt".into()), true),
            (Target::Select(r"C:\A folder\missing.txt".into()), false),
        ] {
            let name = wide(format!(
                r"\\.\pipe\Altove-startup-test-{}-{sid}-{accepted}",
                std::process::id()
            ));
            let server = create_server(&name, &sid).unwrap();
            assert!(create_server(&name, &sid).is_err());
            let (sender, requests) = flume::bounded(1);
            let client = open_client(&name).unwrap();
            let (pid, server_sid) = server_identity(raw(&client)).unwrap();
            assert_eq!(pid, std::process::id());
            assert_eq!(server_sid, sid);
            let worker = std::thread::spawn(move || serve(server, sender));
            write(raw(&client), &encode(&target).unwrap()).unwrap();
            let request = requests.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(request.target, target);
            request.completed.send(accepted).unwrap();
            let mut reply = [0];
            assert_eq!(read(raw(&client), &mut reply).unwrap(), 1);
            assert_eq!(reply, [u8::from(accepted)]);
            drop(requests);
            drop(client);
            worker.join().unwrap();
        }
    }
}

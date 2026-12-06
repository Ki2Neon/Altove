use std::{
    ffi::{OsStr, OsString},
    hash::{DefaultHasher, Hash, Hasher},
    io,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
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
            CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE,
            OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
            SECURITY_SQOS_PRESENT, WriteFile,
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

const MAGIC: &[u8] = b"ALT1";
const MAX_UNITS: usize = 32_767;
const MAX_FRAME: usize = MAX_UNITS * 2 + 4;
const IO_TIMEOUT_MS: u32 = 2_000;
const UI_TIMEOUT: Duration = Duration::from_millis(1_500);

pub struct Request {
    pub initial: Option<PathBuf>,
    pub completed: flume::Sender<bool>,
}

pub fn connect(initial: Option<&Path>) -> io::Result<Option<flume::Receiver<Request>>> {
    let sid = logon_sid(unsafe { GetCurrentProcess() })?;
    let name = pipe_name(&sid)?;
    let frame = encode(initial)?;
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

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn server_identity(pipe: HANDLE) -> io::Result<(u32, String)> {
    let mut pid = 0;
    unsafe { GetNamedPipeServerProcessId(pipe, &mut pid)? };
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? };
    let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
    Ok((pid, logon_sid(raw(&process))?))
}

fn logon_sid(process: HANDLE) -> io::Result<String> {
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

fn pipe_name(sid: &str) -> io::Result<Vec<u16>> {
    let station = unsafe { GetProcessWindowStation()? };
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId())? };
    let mut scope = DefaultHasher::new();
    object_name(HANDLE(station.0))?.hash(&mut scope);
    object_name(HANDLE(desktop.0))?.hash(&mut scope);
    if let Some(profile) = std::env::var_os("LOCALAPPDATA") {
        let profile = PathBuf::from(profile);
        profile.canonicalize().unwrap_or(profile).hash(&mut scope);
    }
    Ok(wide(format!(
        r"\\.\pipe\Altove-v1-{sid}-{:016x}",
        scope.finish()
    )))
}

fn create_server(name: &[u16], sid: &str) -> windows::core::Result<OwnedHandle> {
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

fn open_client(name: &[u16]) -> windows::core::Result<OwnedHandle> {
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
            .is_some_and(|initial| {
                let (completed, result) = flume::bounded(1);
                sender.try_send(Request { initial, completed }).is_ok()
                    && result.recv_timeout(UI_TIMEOUT).unwrap_or(false)
            });
        if write(pipe_handle, &[u8::from(accepted)]).is_ok() {
            // Disconnect discards unread bytes. Let the launcher read its reply and close first.
            let _ = read(pipe_handle, &mut [0]);
        }
        let _ = unsafe { DisconnectNamedPipe(pipe_handle) };
    }
}

fn overlapped(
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

fn read(pipe: HANDLE, buffer: &mut [u8]) -> windows::core::Result<usize> {
    overlapped(pipe, Some(IO_TIMEOUT_MS), |state| unsafe {
        ReadFile(pipe, Some(buffer), None, Some(state))
    })
}

fn write(pipe: HANDLE, buffer: &[u8]) -> io::Result<()> {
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

fn encode(path: Option<&Path>) -> io::Result<Vec<u8>> {
    let mut frame = MAGIC.to_vec();
    if let Some(path) = path {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "startup path must be absolute",
            ));
        }
        for unit in path.as_os_str().encode_wide() {
            if frame.len() == MAX_FRAME || unit == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid startup path length or content",
                ));
            }
            frame.extend_from_slice(&unit.to_le_bytes());
        }
    }
    Ok(frame)
}

fn decode(frame: &[u8]) -> Option<Option<PathBuf>> {
    if frame.len() > MAX_FRAME || !frame.len().is_multiple_of(2) {
        return None;
    }
    let body = frame.strip_prefix(MAGIC)?;
    if body.is_empty() {
        return Some(None);
    }
    let path = body
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect::<Vec<_>>();
    if path.contains(&0) {
        return None;
    }
    let path = PathBuf::from(OsString::from_wide(&path));
    path.is_absolute().then_some(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_request_frames_preserve_native_paths_and_reject_bad_messages() {
        let path = PathBuf::from(OsString::from_wide(&[67, 58, 92, 0xdc00]));
        assert_eq!(decode(&encode(Some(&path)).unwrap()), Some(Some(path)));
        assert_eq!(decode(&encode(None).unwrap()), Some(None));
        assert_eq!(decode(b"ALT1\0"), None);
        assert_eq!(decode(b"ALT1\0\0"), None);
        assert_eq!(decode(&vec![0; MAX_FRAME + 2]), None);
        assert!(encode(Some(Path::new("relative"))).is_err());
    }

    #[test]
    fn same_logon_client_delivers_one_native_path_and_receives_window_result() {
        let sid = logon_sid(unsafe { GetCurrentProcess() }).unwrap();
        for accepted in [true, false] {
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
            let path = PathBuf::from(r"C:\A folder\日本語");
            write(raw(&client), &encode(Some(&path)).unwrap()).unwrap();
            let request = requests.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(request.initial, Some(path));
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

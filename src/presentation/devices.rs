use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, atomic::AtomicBool},
};

use windows::{
    Win32::{
        Devices::PortableDevices::{
            GUID_DEVINTERFACE_WPD, IPortableDeviceManager, PortableDeviceManager,
        },
        Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            LibraryLoader::GetModuleHandleW,
            WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_REMOVABLE},
        },
        UI::{
            Shell::SIGDN_DESKTOPABSOLUTEPARSING,
            WindowsAndMessaging::{
                CreateWindowExW, DBT_DEVTYP_DEVICEINTERFACE, DEV_BROADCAST_DEVICEINTERFACE_W,
                DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow, DispatchMessageW,
                GetMessageW, KillTimer, MSG, RegisterClassW, RegisterDeviceNotificationW, SetTimer,
                UnregisterClassW, UnregisterDeviceNotification, WM_DEVICECHANGE, WM_TIMER,
                WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::{PCWSTR, PWSTR, w},
};

use super::{AssetTarget, Place, ShellRow, namespace};

const REFRESH_TIMER: usize = 1;
const WINDOW_CLASS: PCWSTR = w!("AltoveStorageDeviceMonitor");

#[derive(Default)]
struct Devices {
    rows: Arc<[ShellRow]>,
    listeners: Vec<flume::Sender<()>>,
}

static DEVICES: OnceLock<Mutex<Devices>> = OnceLock::new();

fn state() -> &'static Mutex<Devices> {
    DEVICES.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("altove-devices".into())
            .spawn(watch);
        Mutex::new(Devices::default())
    })
}

pub(crate) fn subscribe() -> flume::Receiver<()> {
    let (sender, receiver) = flume::bounded(1);
    let mut devices = state().lock().unwrap();
    devices
        .listeners
        .retain(|listener| !listener.is_disconnected());
    let _ = sender.try_send(());
    devices.listeners.push(sender);
    receiver
}

pub(crate) fn snapshot() -> Arc<[ShellRow]> {
    state().lock().unwrap().rows.clone()
}

fn publish(rows: Vec<ShellRow>) {
    let mut devices = state().lock().unwrap();
    if devices.rows.len() == rows.len()
        && devices
            .rows
            .iter()
            .zip(&rows)
            .all(|(old, new)| old.name == new.name && old.path == new.path && old.pidl == new.pidl)
    {
        return;
    }
    devices.rows = rows.into();
    devices.listeners.retain(|listener| {
        !matches!(
            listener.try_send(()),
            Err(flume::TrySendError::Disconnected(()))
        )
    });
}

fn scan(shell_ready: bool) {
    let mut rows = local_volumes();
    if shell_ready
        && let Ok(items) = namespace::list(&Place::ThisPc, &AtomicBool::new(false), |_| {})
    {
        let portable_ids = portable_ids();
        let mut portable = Vec::new();
        for item in items {
            if let Some(path) = &item.path {
                if let Some(volume) = rows
                    .iter_mut()
                    .find(|volume| volume.path.as_ref() == Some(path))
                {
                    volume.name = item.name;
                }
            } else if item.directory
                && !portable_ids.is_empty()
                && let Ok(shell) = namespace::shell_item(&AssetTarget::Shell(item.pidl.clone()))
                && let Ok(name) = unsafe { shell.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) }
                && is_portable(&namespace::shell_string(name), &portable_ids)
            {
                portable.push(item);
            }
        }
        portable.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.pidl.cmp(&right.pidl))
        });
        rows.extend(portable);
    }
    publish(rows);
}

fn local_volumes() -> Vec<ShellRow> {
    let mask = unsafe { GetLogicalDrives() };
    (b'A'..=b'Z')
        .enumerate()
        .filter_map(|(index, letter)| {
            if mask & (1 << index) == 0 {
                return None;
            }
            let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
            let drive = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
            if !matches!(drive, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM) {
                return None;
            }
            let path = PathBuf::from(format!("{}:\\", char::from(letter)));
            Some(ShellRow {
                name: path.as_os_str().into(),
                path: Some(path),
                pidl: Vec::new(),
                directory: true,
                size: None,
                modified: None,
                original: None,
            })
        })
        .collect()
}

fn portable_ids() -> Vec<OsString> {
    unsafe {
        let Ok(manager): windows::core::Result<IPortableDeviceManager> =
            CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER)
        else {
            return Vec::new();
        };
        let mut count = 0;
        if manager
            .GetDevices(std::ptr::null_mut(), &mut count)
            .is_err()
            || count == 0
        {
            return Vec::new();
        }
        let mut ids = vec![PWSTR::null(); count as usize];
        let result = manager.GetDevices(ids.as_mut_ptr(), &mut count);
        let ids = ids
            .into_iter()
            .map(namespace::shell_string)
            .collect::<Vec<_>>();
        if result.is_err() {
            Vec::new()
        } else {
            ids.into_iter().filter(|id| !id.is_empty()).collect()
        }
    }
}

fn is_portable(parsing_name: &OsStr, ids: &[OsString]) -> bool {
    let parsing_name = parsing_name.to_string_lossy().to_ascii_lowercase();
    ids.iter().any(|id| {
        // Shell parsing names prefix the interface path with the Computer folder.
        let id = id.to_string_lossy().to_ascii_lowercase();
        let id = id.trim_start_matches(['\\', '?']);
        !id.is_empty() && parsing_name.ends_with(id)
    })
}

fn watch() {
    let shell_ready = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
    // Publish accessible drive roots even while the Shell searches for portable devices.
    publish(local_volumes());
    unsafe {
        if let Err(error) = watch_win32(shell_ready) {
            eprintln!("Altove デバイス監視: {error}");
            scan(shell_ready);
        }
        if shell_ready {
            CoUninitialize();
        }
    }
}

unsafe fn watch_win32(shell_ready: bool) -> windows::core::Result<()> {
    let module = unsafe { GetModuleHandleW(None)? };
    let instance = HINSTANCE(module.0);
    let class = WNDCLASSW {
        lpfnWndProc: Some(device_window),
        hInstance: instance,
        lpszClassName: WINDOW_CLASS,
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(windows::core::Error::from_win32());
    }
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            WINDOW_CLASS,
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    };
    if let Ok(window) = &window {
        let window = *window;
        let interface = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
            dbcc_classguid: GUID_DEVINTERFACE_WPD,
            ..Default::default()
        };
        let notification = unsafe {
            RegisterDeviceNotificationW(
                HANDLE(window.0),
                (&raw const interface).cast(),
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        };
        scan(shell_ready);
        let mut message = MSG::default();
        while unsafe { GetMessageW(&mut message, None, 0, 0).0 } > 0 {
            if message.hwnd == window
                && message.message == WM_TIMER
                && message.wParam.0 == REFRESH_TIMER
            {
                let _ = unsafe { KillTimer(Some(window), REFRESH_TIMER) };
                scan(shell_ready);
            } else {
                unsafe { DispatchMessageW(&message) };
            }
        }
        if let Ok(notification) = notification {
            let _ = unsafe { UnregisterDeviceNotification(notification) };
        }
        let _ = unsafe { DestroyWindow(window) };
    }
    let _ = unsafe { UnregisterClassW(WINDOW_CLASS, Some(instance)) };
    window.map(|_| ())
}

unsafe extern "system" fn device_window(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_DEVICECHANGE {
        unsafe { SetTimer(Some(window), REFRESH_TIMER, 250, None) };
        return LRESULT(1);
    }
    unsafe { DefWindowProcW(window, msg, w, l) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_matching_uses_device_identity_and_ignores_virtual_folders() {
        let ids = [OsString::from(
            r"\\?\USB#VID_1234&PID_5678#Device#{6AC27878-A6FA-4155-BA85-F98F491D4F33}",
        )];
        assert!(is_portable(
            OsStr::new(
                r"::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\usb#vid_1234&pid_5678#device#{6ac27878-a6fa-4155-ba85-f98f491d4f33}"
            ),
            &ids,
        ));
        assert!(!is_portable(OsStr::new("Phone"), &ids));
        assert!(!is_portable(OsStr::new(r"Z:\"), &ids));
        assert!(!is_portable(OsStr::new(""), &[OsString::new()]));
    }
}

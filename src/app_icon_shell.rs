use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    thread,
};

use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, HWND, PROPERTYKEY},
        Storage::{
            EnhancedStorage::{
                PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand,
                PKEY_AppUserModel_RelaunchDisplayNameResource,
                PKEY_AppUserModel_RelaunchIconResource,
            },
            FileSystem::{REPLACE_FILE_FLAGS, ReplaceFileW},
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READWRITE,
                StructuredStorage::{PROPVARIANT, PropVariantToBSTR},
            },
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
            Variant::VT_LPWSTR,
        },
        UI::Shell::{
            FOLDERID_Programs, IShellLinkW, KF_FLAG_DONT_VERIFY,
            PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
            SHCNE_UPDATEITEM, SHCNF_FLUSHNOWAIT, SHCNF_PATHW, SHChangeNotify, SHGetKnownFolderPath,
            SHStrDupW, SLGP_RAWPATH, ShellLink,
        },
    },
    core::{Interface, PCWSTR, w},
};

use crate::app_icon_art::{Colors, render_ico};

const APP_ID: &str = "Ki2Neon.Altove";
const WINDOW_PROPERTIES: [PROPERTYKEY; 4] = [
    PKEY_AppUserModel_RelaunchCommand,
    PKEY_AppUserModel_RelaunchDisplayNameResource,
    PKEY_AppUserModel_RelaunchIconResource,
    PKEY_AppUserModel_ID,
];

struct PendingIcon {
    colors: Colors,
    ready: Vec<flume::Sender<PathBuf>>,
}

struct Worker {
    pending: Arc<Mutex<Option<PendingIcon>>>,
    wake: flume::Sender<()>,
}

pub(crate) fn sync(colors: Colors) -> flume::Receiver<PathBuf> {
    static WORKER: OnceLock<Option<Worker>> = OnceLock::new();
    let (ready, result) = flume::bounded(1);
    if let Some(worker) = WORKER.get_or_init(start_worker) {
        let mut pending = worker.pending.lock().unwrap();
        let request = pending.get_or_insert_with(|| PendingIcon {
            colors,
            ready: Vec::new(),
        });
        request.colors = colors;
        request.ready.push(ready);
        drop(pending);
        let _ = worker.wake.try_send(());
    }
    result
}

fn start_worker() -> Option<Worker> {
    let path = PathBuf::from(env::var_os("LOCALAPPDATA")?)
        .join("Altove")
        .join("app-icons")
        .join("taskbar.ico");
    let pending = Arc::new(Mutex::new(None::<PendingIcon>));
    let latest = pending.clone();
    let (wake, receiver) = flume::bounded(1);
    match thread::Builder::new()
        .name("altove-app-icon".into())
        .spawn(move || {
            let com = match Apartment::enter() {
                Ok(apartment) => Some(apartment),
                Err(error) => {
                    eprintln!("Could not initialize the Altove icon worker: {error}");
                    None
                }
            };
            let mut published_colors = None;
            while receiver.recv().is_ok() {
                let Some(request) = latest.lock().unwrap().take() else {
                    continue;
                };
                let icon_changed = if published_colors == Some(request.colors) && path.is_file() {
                    false
                } else {
                    match write_icon(&path, request.colors) {
                        Ok(changed) => {
                            published_colors = Some(request.colors);
                            changed
                        }
                        Err(error) => {
                            eprintln!("Could not update the Altove taskbar icon: {error}");
                            continue;
                        }
                    }
                };
                for ready in request.ready {
                    let _ = ready.try_send(path.clone());
                }
                if com.is_some()
                    && let Err(error) = sync_installed_shortcut(&path, icon_changed)
                {
                    eprintln!("Could not update the Altove Start menu icon: {error}");
                }
            }
        }) {
        Ok(_) => Some(Worker { pending, wake }),
        Err(error) => {
            eprintln!("Could not start the Altove icon worker: {error}");
            None
        }
    }
}

struct Apartment;

impl Apartment {
    fn enter() -> windows::core::Result<Self> {
        // The shortcut worker owns this COM apartment until it stops.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn sync_installed_shortcut(icon_path: &Path, icon_changed: bool) -> Result<(), String> {
    let Some(folder) = read_install_folder().map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let Some(installed) = folder.join("altove.exe").canonicalize().ok() else {
        return Ok(());
    };
    if env::current_exe().and_then(fs::canonicalize).ok().as_ref() != Some(&installed) {
        return Ok(());
    }
    // Windows allocates the result; copy it before releasing the buffer.
    let programs = unsafe {
        let pointer = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DONT_VERIFY, None)
            .map_err(|error| error.to_string())?;
        let path = PathBuf::from(std::ffi::OsString::from_wide(pointer.as_wide()));
        CoTaskMemFree(Some(pointer.0.cast()));
        path
    };
    update_shortcut(
        &programs.join("Altove.lnk"),
        &installed,
        icon_path,
        icon_changed,
    )
}

pub(crate) fn read_install_folder() -> windows::core::Result<Option<PathBuf>> {
    let read = |buffer, size| unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Altove\\Installer"),
            w!("InstallFolder"),
            RRF_RT_REG_SZ,
            None,
            buffer,
            Some(size),
        )
    };
    let mut size = 0;
    let result = read(None, &mut size);
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    result.ok()?;
    if !(2..=65_536).contains(&size) || !size.is_multiple_of(2) {
        return Ok(None);
    }
    let mut path = vec![0_u16; size as usize / 2];
    read(Some(path.as_mut_ptr().cast()), &mut size).ok()?;
    Ok(Some(from_wide(&path)))
}

fn write_icon(path: &Path, colors: Colors) -> Result<bool, String> {
    let data = render_ico(colors)?;
    if fs::read(path).ok().as_ref() == Some(&data) {
        return Ok(false);
    }
    fs::create_dir_all(path.parent().expect("the app icon directory"))
        .map_err(|error| error.to_string())?;
    let staged = staging_path(path);
    let result = fs::write(&staged, data).and_then(|()| fs::rename(&staged, path));
    if let Err(error) = result {
        let _ = fs::remove_file(staged);
        return Err(error.to_string());
    }
    notify_icon_change(path);
    Ok(true)
}

pub(crate) fn set_window_properties(hwnd: HWND, icon: &Path) -> Result<(), String> {
    let exe = env::current_exe().map_err(|error| error.to_string())?;
    let mut command = OsString::from("\"");
    command.push(&exe);
    command.push("\"");
    let mut display_name = OsString::from("@");
    display_name.push(&exe);
    display_name.push(",-101");
    let mut icon_resource = icon.as_os_str().to_os_string();
    icon_resource.push(",0");
    // Setting the ID last tells the taskbar to reread all relaunch properties.
    let values = [
        command.as_os_str(),
        display_name.as_os_str(),
        icon_resource.as_os_str(),
        OsStr::new(APP_ID),
    ];
    let store: IPropertyStore =
        unsafe { SHGetPropertyStoreForWindow(hwnd) }.map_err(|error| error.to_string())?;
    for (key, value) in WINDOW_PROPERTIES.iter().zip(values) {
        if let Err(error) = set_string(&store, key, value) {
            clear_properties(&store);
            return Err(error.to_string());
        }
    }
    Ok(())
}

pub(crate) fn clear_window_properties(hwnd: HWND) {
    if let Ok(store) = unsafe { SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) } {
        clear_properties(&store);
    }
}

fn clear_properties(store: &IPropertyStore) {
    let empty = PROPVARIANT::default();
    for key in WINDOW_PROPERTIES.iter().rev() {
        let _ = unsafe { store.SetValue(key, &empty) };
    }
}

fn set_string(
    store: &IPropertyStore,
    key: &PROPERTYKEY,
    text: &OsStr,
) -> windows::core::Result<()> {
    let wide: Vec<_> = text.encode_wide().chain([0]).collect();
    let mut value = PROPVARIANT::default();
    // SHStrDupW allocates the string that the PROPVARIANT releases on drop.
    unsafe {
        let copy = SHStrDupW(PCWSTR(wide.as_ptr()))?;
        let fields = &mut *value.Anonymous.Anonymous;
        fields.vt = VT_LPWSTR;
        fields.Anonymous.pwszVal = copy;
        store.SetValue(key, &value)
    }
}

fn update_shortcut(
    shortcut: &Path,
    installed: &Path,
    icon_path: &Path,
    icon_changed: bool,
) -> Result<(), String> {
    let original = match fs::read(shortcut) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let shortcut_wide = wide(shortcut);
    // Read the link without resolving or invoking its target.
    let (link, persist, target) = unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|error| error.to_string())?;
        let persist: IPersistFile = link.cast().map_err(|error| error.to_string())?;
        persist
            .Load(PCWSTR(shortcut_wide.as_ptr()), STGM_READWRITE)
            .map_err(|error| error.to_string())?;
        let mut target = vec![0_u16; 32_768];
        link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .map_err(|error| error.to_string())?;
        (link, persist, from_wide(&target))
    };
    if !target.is_absolute() || target.canonicalize().ok().as_deref() != Some(installed) {
        return Ok(());
    }

    let store: IPropertyStore = link.cast().map_err(|error| error.to_string())?;
    let matching_id = unsafe {
        store
            .GetValue(&PKEY_AppUserModel_ID)
            .and_then(|value| PropVariantToBSTR(&value))
    }
    .is_ok_and(|id| id.to_string() == APP_ID);
    let mut current_icon = vec![0_u16; 32_768];
    let mut index = 0;
    if matching_id
        && unsafe { link.GetIconLocation(&mut current_icon, &mut index) }.is_ok()
        && index == 0
        && from_wide(&current_icon) == icon_path
    {
        if icon_changed {
            notify_icon_change(shortcut);
        }
        return Ok(());
    }

    let icon_wide = wide(icon_path);
    let staged = staging_path(shortcut);
    let staged_wide = wide(&staged);
    let result = (|| {
        set_string(&store, &PKEY_AppUserModel_ID, OsStr::new(APP_ID))
            .map_err(|error| error.to_string())?;
        // Save a copy first so a failed write leaves the installed shortcut intact.
        unsafe {
            link.SetIconLocation(PCWSTR(icon_wide.as_ptr()), 0)
                .and_then(|()| persist.Save(PCWSTR(staged_wide.as_ptr()), false))
                .map_err(|error| error.to_string())?;
        }
        drop((store, persist, link));
        if fs::read(shortcut).ok().as_ref() != Some(&original) {
            return Err("The Start menu shortcut changed during the update".to_owned());
        }
        unsafe {
            ReplaceFileW(
                PCWSTR(shortcut_wide.as_ptr()),
                PCWSTR(staged_wide.as_ptr()),
                PCWSTR::null(),
                REPLACE_FILE_FLAGS(0),
                None,
                None,
            )
            .map_err(|error| error.to_string())?;
        }
        notify_icon_change(shortcut);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

fn notify_icon_change(path: &Path) {
    let path = wide(path);
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEITEM,
            SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
            Some(path.as_ptr().cast()),
            None,
        );
    }
}

fn staging_path(path: &Path) -> PathBuf {
    path.with_extension(format!("{}.tmp", std::process::id()))
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn from_wide(buffer: &[u16]) -> PathBuf {
    let end = buffer
        .iter()
        .position(|&item| item == 0)
        .unwrap_or(buffer.len());
    PathBuf::from(std::ffi::OsString::from_wide(&buffer[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows::Win32::System::Com::STGM_READ;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let path = env::temp_dir().join(format!(
                "altove-icon-shortcut-{}-{}",
                std::process::id(),
                stamp.as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn create_link(path: &Path, exe: &Path) {
        let path = wide(path);
        let exe = wide(exe);
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.SetPath(PCWSTR(exe.as_ptr())).unwrap();
            link.SetArguments(w!("\"folder with space\"")).unwrap();
            let persist: IPersistFile = link.cast().unwrap();
            persist.Save(PCWSTR(path.as_ptr()), true).unwrap();
        }
    }

    fn assert_link(path: &Path, icon: &Path) {
        let path = wide(path);
        let mut actual = vec![0_u16; 32_768];
        let mut index = -1;
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            let persist: IPersistFile = link.cast().unwrap();
            persist.Load(PCWSTR(path.as_ptr()), STGM_READ).unwrap();
            link.GetIconLocation(&mut actual, &mut index).unwrap();
            assert_eq!(from_wide(&actual), icon);
            assert_eq!(index, 0);
            let store: IPropertyStore = link.cast().unwrap();
            let app_id = store.GetValue(&PKEY_AppUserModel_ID).unwrap();
            assert_eq!(PropVariantToBSTR(&app_id).unwrap().to_string(), APP_ID);
            let mut arguments = [0_u16; 64];
            link.GetArguments(&mut arguments).unwrap();
            assert_eq!(from_wide(&arguments).as_os_str(), "\"folder with space\"");
        }
    }

    #[test]
    fn app_icon_shortcut_updates_only_the_matching_installed_target() {
        let _com = Apartment::enter().unwrap();
        let root = TestDir::new();
        let installed = root.0.join("altove.exe");
        let other_exe = root.0.join("other.exe");
        fs::write(&installed, b"fixture").unwrap();
        fs::write(&other_exe, b"fixture").unwrap();
        let icon = root.0.join("app-icons").join("taskbar.ico");
        let shortcut = root.0.join("Altove.lnk");
        let colors = Colors {
            fill: 0x000000,
            outline: 0xffffff,
        };

        let canonical = installed.canonicalize().unwrap();
        update_shortcut(&shortcut, &canonical, &icon, false).unwrap();
        assert!(!shortcut.exists());
        create_link(&shortcut, &other_exe);
        let untouched = fs::read(&shortcut).unwrap();
        update_shortcut(&shortcut, &canonical, &icon, true).unwrap();
        assert_eq!(fs::read(&shortcut).unwrap(), untouched);

        assert!(write_icon(&icon, colors).unwrap());
        assert_eq!(fs::read(&icon).unwrap(), render_ico(colors).unwrap());
        create_link(&shortcut, &installed);
        update_shortcut(&shortcut, &canonical, &icon, true).unwrap();
        assert_link(&shortcut, &icon);
        let saved = fs::read(&shortcut).unwrap();
        assert!(!write_icon(&icon, colors).unwrap());
        update_shortcut(&shortcut, &canonical, &icon, false).unwrap();
        assert_eq!(fs::read(&shortcut).unwrap(), saved);

        let next = Colors {
            fill: 0xffffff,
            outline: 0x000000,
        };
        assert!(write_icon(&icon, next).unwrap());
        assert_eq!(fs::read(&icon).unwrap(), render_ico(next).unwrap());
        update_shortcut(&shortcut, &canonical, &icon, true).unwrap();
        assert_eq!(fs::read(&shortcut).unwrap(), saved);
        assert_link(&shortcut, &icon);
    }
}

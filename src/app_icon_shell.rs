use std::{
    env, fs,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    thread,
};

use windows::{
    Win32::{
        Foundation::ERROR_FILE_NOT_FOUND,
        Storage::FileSystem::{REPLACE_FILE_FLAGS, ReplaceFileW},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
            },
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
        },
        UI::Shell::{
            FOLDERID_Programs, IShellLinkW, KF_FLAG_DONT_VERIFY, SHCNE_UPDATEITEM,
            SHCNF_FLUSHNOWAIT, SHCNF_PATHW, SHChangeNotify, SHGetKnownFolderPath, SLGP_RAWPATH,
            ShellLink,
        },
    },
    core::{Interface, PCWSTR, w},
};

use crate::app_icon_art::{Colors, render_ico};

struct Worker {
    pending: Arc<Mutex<Option<Colors>>>,
    wake: flume::Sender<()>,
}

pub(crate) fn sync(colors: Colors) {
    static WORKER: OnceLock<Option<Worker>> = OnceLock::new();
    if let Some(worker) = WORKER.get_or_init(start_worker) {
        *worker.pending.lock().unwrap() = Some(colors);
        let _ = worker.wake.try_send(());
    }
}

fn start_worker() -> Option<Worker> {
    let pending = Arc::new(Mutex::new(None));
    let latest = pending.clone();
    let (wake, receiver) = flume::bounded(1);
    match thread::Builder::new()
        .name("altove-app-icon".into())
        .spawn(move || {
            let _com = match Apartment::enter() {
                Ok(apartment) => apartment,
                Err(error) => {
                    eprintln!("Could not initialize the Altove icon worker: {error}");
                    return;
                }
            };
            while receiver.recv().is_ok() {
                let colors = latest.lock().unwrap().take();
                if let Some(colors) = colors
                    && let Err(error) = sync_installed_shortcut(colors)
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

fn sync_installed_shortcut(colors: Colors) -> Result<(), String> {
    let Some(folder) = read_install_folder().map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let Some(installed) = folder.join("altove.exe").canonicalize().ok() else {
        return Ok(());
    };
    if env::current_exe().and_then(fs::canonicalize).ok().as_ref() != Some(&installed) {
        return Ok(());
    }
    let Some(local_data) = env::var_os("LOCALAPPDATA") else {
        return Ok(());
    };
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
        &PathBuf::from(local_data).join("Altove").join("app-icons"),
        colors,
    )?;
    Ok(())
}

fn read_install_folder() -> windows::core::Result<Option<PathBuf>> {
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

fn update_shortcut(
    shortcut: &Path,
    installed: &Path,
    icon_dir: &Path,
    colors: Colors,
) -> Result<Option<PathBuf>, String> {
    let original = match fs::read(shortcut) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let shortcut_wide = wide(shortcut);
    // Read the link without resolving or invoking its target.
    let (link, persist, target) = unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|error| error.to_string())?;
        let persist: IPersistFile = link.cast().map_err(|error| error.to_string())?;
        persist
            .Load(PCWSTR(shortcut_wide.as_ptr()), STGM_READ)
            .map_err(|error| error.to_string())?;
        let mut target = vec![0_u16; 32_768];
        link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .map_err(|error| error.to_string())?;
        (link, persist, from_wide(&target))
    };
    if !target.is_absolute() || target.canonicalize().ok().as_deref() != Some(installed) {
        return Ok(None);
    }

    let icon_path = icon_dir.join(format!("v1-{:06x}-{:06x}.ico", colors.fill, colors.outline));
    if !icon_path.is_file() {
        fs::create_dir_all(icon_dir).map_err(|error| error.to_string())?;
        let data = render_ico(colors)?;
        let staged = staging_path(&icon_path);
        let result = fs::write(&staged, data).and_then(|()| fs::rename(&staged, &icon_path));
        if let Err(error) = result {
            let _ = fs::remove_file(staged);
            return Err(error.to_string());
        }
    }

    let mut current_icon = vec![0_u16; 32_768];
    let mut index = 0;
    if unsafe { link.GetIconLocation(&mut current_icon, &mut index) }.is_ok()
        && index == 0
        && from_wide(&current_icon) == icon_path
    {
        return Ok(Some(icon_path));
    }

    let icon_wide = wide(&icon_path);
    let staged = staging_path(shortcut);
    let staged_wide = wide(&staged);
    let result = (|| {
        // Save a copy first so a failed write leaves the installed shortcut intact.
        unsafe {
            link.SetIconLocation(PCWSTR(icon_wide.as_ptr()), 0)
                .and_then(|()| persist.Save(PCWSTR(staged_wide.as_ptr()), false))
                .map_err(|error| error.to_string())?;
        }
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
            SHChangeNotify(
                SHCNE_UPDATEITEM,
                SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
                Some(shortcut_wide.as_ptr().cast()),
                None,
            );
        }
        Ok(Some(icon_path))
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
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
        let icon_dir = root.0.join("app-icons");
        let shortcut = root.0.join("Altove.lnk");
        let colors = Colors {
            fill: 0x000000,
            outline: 0xffffff,
        };

        let canonical = installed.canonicalize().unwrap();
        assert_eq!(
            update_shortcut(&shortcut, &canonical, &icon_dir, colors).unwrap(),
            None
        );
        create_link(&shortcut, &other_exe);
        let untouched = fs::read(&shortcut).unwrap();
        assert_eq!(
            update_shortcut(&shortcut, &canonical, &icon_dir, colors).unwrap(),
            None
        );
        assert_eq!(fs::read(&shortcut).unwrap(), untouched);
        assert!(!icon_dir.exists());

        create_link(&shortcut, &installed);
        let icon = update_shortcut(&shortcut, &canonical, &icon_dir, colors)
            .unwrap()
            .unwrap();
        assert_eq!(icon.file_name().unwrap(), "v1-000000-ffffff.ico");
        assert!(icon.is_file());
        assert_link(&shortcut, &icon);
        let saved = fs::read(&shortcut).unwrap();
        assert_eq!(
            update_shortcut(&shortcut, &canonical, &icon_dir, colors).unwrap(),
            Some(icon)
        );
        assert_eq!(fs::read(&shortcut).unwrap(), saved);

        let next = Colors {
            fill: 0xffffff,
            outline: 0x000000,
        };
        let icon = update_shortcut(&shortcut, &canonical, &icon_dir, next)
            .unwrap()
            .unwrap();
        assert_eq!(icon.file_name().unwrap(), "v1-ffffff-000000.ico");
        assert_link(&shortcut, &icon);
    }
}

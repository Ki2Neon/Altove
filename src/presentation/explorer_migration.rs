use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use windows::{
    Win32::{
        Foundation::{ERROR_SUCCESS, VARIANT_FALSE, VARIANT_TRUE},
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            Variant::{VARIANT, VT_BOOL},
        },
        UI::Shell::{
            FolderItem, FolderItem2, IShellDispatch4, REST_DONTSHOWSUPERHIDDEN, SHRestricted,
            SSF_AUTOCHECKSELECT, SSF_DOUBLECLICKINWEBVIEW, SSF_MASK, SSF_SHOWALLOBJECTS,
            SSF_SHOWEXTENSIONS, SSF_SHOWSUPERHIDDEN, Shell,
        },
    },
    core::{BSTR, Interface, PCWSTR, w},
};

use crate::prefs::Startup;

#[derive(Debug, Default)]
#[cfg_attr(feature = "ui-test-visuals", derive(serde::Deserialize))]
pub(crate) struct Options {
    pub(crate) show_extensions: Option<bool>,
    pub(crate) show_hidden: Option<bool>,
    pub(crate) show_system: Option<bool>,
    pub(crate) checkboxes: Option<bool>,
    pub(crate) double_click: Option<bool>,
    pub(crate) show_recents: Option<bool>,
    pub(crate) startup: Option<Startup>,
}

#[derive(Debug, Default)]
pub(crate) struct Pins {
    pub(crate) folders: Vec<PathBuf>,
    pub(crate) skipped: usize,
}

impl Pins {
    fn add_candidate(&mut self, pinned: Option<bool>, path: Option<PathBuf>) {
        match (pinned, path.filter(|path| path.is_absolute())) {
            (Some(true), Some(path)) => {
                if !self.folders.contains(&path) {
                    self.folders.push(path);
                }
            }
            (Some(false), _) => {}
            _ => self.skipped += 1,
        }
    }
}

pub(crate) struct Snapshot {
    pub(crate) options: Options,
    pub(crate) pins: Result<Pins, String>,
}

const EXPLORER: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer");
const ADVANCED: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced");
const QUICK_ACCESS: &str = "shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}";

fn dword(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut value: u32 = 0;
    let mut bytes = size_of::<u32>() as u32;
    // RRF_RT_REG_DWORD rejects values that do not have the expected registry type.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut bytes),
        )
    };
    (result == ERROR_SUCCESS && bytes == size_of::<u32>() as u32).then_some(value)
}

fn switch(value: Option<u32>) -> Option<bool> {
    match value {
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    }
}

fn startup(value: Option<u32>) -> Option<Startup> {
    match value {
        Some(1) => Some(Startup::ThisPc),
        Some(2) => Some(Startup::Home),
        _ => None,
    }
}

fn shell_flag(shell: Option<&IShellDispatch4>, setting: SSF_MASK) -> Option<bool> {
    match unsafe { shell?.GetSetting(setting.0 as i32) }.ok()? {
        VARIANT_TRUE => Some(true),
        VARIANT_FALSE => Some(false),
        _ => None,
    }
}

fn options(shell: Option<&IShellDispatch4>) -> Options {
    let shell_or = |flag, fallback: Option<bool>| shell_flag(shell, flag).or(fallback);
    let show_system = shell_or(
        SSF_SHOWSUPERHIDDEN,
        switch(dword(ADVANCED, w!("ShowSuperHidden"))),
    );
    Options {
        show_extensions: shell_or(
            SSF_SHOWEXTENSIONS,
            switch(dword(ADVANCED, w!("HideFileExt"))).map(|hide| !hide),
        ),
        show_hidden: shell_or(
            SSF_SHOWALLOBJECTS,
            match dword(ADVANCED, w!("Hidden")) {
                Some(1) => Some(true),
                Some(2) => Some(false),
                _ => None,
            },
        ),
        show_system: show_system
            .map(|visible| visible && unsafe { SHRestricted(REST_DONTSHOWSUPERHIDDEN) } == 0),
        checkboxes: shell_or(
            SSF_AUTOCHECKSELECT,
            switch(dword(ADVANCED, w!("AutoCheckSelect"))),
        ),
        double_click: shell_flag(shell, SSF_DOUBLECLICKINWEBVIEW),
        show_recents: switch(dword(EXPLORER, w!("ShowRecent"))),
        startup: startup(dword(ADVANCED, w!("LaunchTo"))),
    }
}

fn pinned(item: &FolderItem) -> Option<bool> {
    let props = item.cast::<FolderItem2>().ok()?;
    let value =
        unsafe { props.ExtendedProperty(&BSTR::from("System.IsPinnedToNameSpaceTree")) }.ok()?;
    // The Shell property is Boolean. Skip missing or differently typed properties.
    if unsafe { value.Anonymous.Anonymous.vt } != VT_BOOL {
        return None;
    }
    bool::try_from(&value).ok()
}

fn folder_path(item: &FolderItem) -> Option<PathBuf> {
    if unsafe { item.IsFileSystem() }.ok()? != VARIANT_TRUE {
        return None;
    }
    let name = unsafe { item.Path() }.ok()?;
    Some(PathBuf::from(OsString::from_wide(&name)))
}

fn pins(shell: &IShellDispatch4, canceled: &AtomicBool) -> windows::core::Result<Pins> {
    let folder = unsafe { shell.NameSpace(&VARIANT::from(QUICK_ACCESS)) }?;
    let items = unsafe { folder.Items() }?;
    let mut pins = Pins::default();
    for index in 0..unsafe { items.Count() }? {
        if canceled.load(Ordering::Relaxed) {
            break;
        }
        let Ok(item) = (unsafe { items.Item(&VARIANT::from(index)) }) else {
            pins.skipped += 1;
            continue;
        };
        if unsafe { item.IsFolder() }.ok() == Some(VARIANT_TRUE) {
            let is_pinned = pinned(&item);
            pins.add_candidate(
                is_pinned,
                (is_pinned == Some(true))
                    .then(|| folder_path(&item))
                    .flatten(),
            );
        }
    }
    Ok(pins)
}

pub(super) fn read(canceled: &AtomicBool) -> Snapshot {
    #[cfg(feature = "ui-test-visuals")]
    if let Some(fixture) = test_fixture() {
        return fixture;
    }

    // The Presentation worker already owns a single-threaded COM apartment.
    let shell: windows::core::Result<IShellDispatch4> =
        unsafe { CoCreateInstance(&Shell, None, CLSCTX_INPROC_SERVER) };
    let options = options(shell.as_ref().ok());
    let pins = shell
        .and_then(|shell| pins(&shell, canceled))
        .map_err(|error| error.to_string());
    Snapshot { options, pins }
}

#[cfg(feature = "ui-test-visuals")]
fn test_fixture() -> Option<Snapshot> {
    #[derive(serde::Deserialize)]
    struct Fixture {
        options: Options,
        candidates: Vec<Candidate>,
    }

    #[derive(serde::Deserialize)]
    struct Candidate {
        pinned: Option<bool>,
        path: Option<PathBuf>,
    }

    let fixture = std::env::var("ALTOVE_EXPLORER_MIGRATION_FIXTURE").ok()?;
    let Fixture {
        options,
        candidates,
    } = match serde_json::from_str(&fixture) {
        Ok(fixture) => fixture,
        Err(error) => {
            return Some(Snapshot {
                options: Options::default(),
                pins: Err(error.to_string()),
            });
        }
    };
    let mut pins = Pins::default();
    for candidate in candidates {
        pins.add_candidate(candidate.pinned, candidate.path);
    }
    Some(Snapshot {
        options,
        pins: Ok(pins),
    })
}

pub(crate) fn folder_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_settings_and_non_pins_are_not_imported() {
        assert_eq!(startup(Some(1)), Some(Startup::ThisPc));
        assert_eq!(startup(Some(2)), Some(Startup::Home));
        assert_eq!(startup(Some(3)), None);
        assert_eq!(switch(Some(2)), None);

        let first = PathBuf::from(r"C:\Pinned");
        let second = PathBuf::from(r"\\server\share\Pinned");
        let mut pins = Pins::default();
        pins.add_candidate(Some(true), Some(first.clone()));
        pins.add_candidate(Some(false), Some(PathBuf::from(r"C:\Frequent")));
        pins.add_candidate(None, Some(PathBuf::from(r"C:\Unknown")));
        pins.add_candidate(Some(true), None);
        pins.add_candidate(Some(true), Some(PathBuf::from("relative")));
        pins.add_candidate(Some(true), Some(first.clone()));
        pins.add_candidate(Some(true), Some(second.clone()));
        assert_eq!(pins.folders, [first, second]);
        assert_eq!(pins.skipped, 3);
    }
}

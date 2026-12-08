use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{FILETIME, HWND, PROPERTYKEY};
use windows::Win32::Storage::EnhancedStorage::{PKEY_DateModified, PKEY_ItemTypeText, PKEY_Size};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY};
use windows::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree, IBindCtx};
use windows::Win32::System::SystemServices::SFGAO_FOLDER;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName;
use windows::Win32::UI::Shell::{
    FOLDERID_ComputerFolder, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads,
    FOLDERID_Music, FOLDERID_NetworkFolder, FOLDERID_Pictures, FOLDERID_RecycleBinFolder,
    FOLDERID_Videos, ILCombine, ILGetSize, IShellFolder, IShellItem, IShellItem2,
    KF_FLAG_DONT_VERIFY, SHCONTF_FOLDERS, SHCONTF_NONFOLDERS, SHCreateItemFromIDList,
    SHCreateItemFromParsingName, SHGetDesktopFolder, SHGetKnownFolderIDList, SHGetKnownFolderPath,
    SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
};
use windows::core::{Interface, PCWSTR, PWSTR, w};

use crate::prefs::KnownLocation;

use super::{AssetTarget, ItemDetails, KnownFolder, Place, ShellRow};

struct Pidl(*mut ITEMIDLIST);

impl Pidl {
    fn new(pidl: *mut ITEMIDLIST) -> Result<Self, String> {
        if pidl.is_null() {
            Err("Shell 識別子の取得に失敗".into())
        } else {
            Ok(Self(pidl))
        }
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if !valid_pidl(bytes) {
            return Err("Shell 識別子が不正".into());
        }
        unsafe {
            let pidl = Self::new(CoTaskMemAlloc(bytes.len()).cast())?;
            ptr::copy_nonoverlapping(bytes.as_ptr(), pidl.0.cast(), bytes.len());
            Ok(pidl)
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        unsafe {
            std::slice::from_raw_parts(self.0.cast(), ILGetSize(Some(self.0)) as usize).to_vec()
        }
    }
}

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

fn valid_pidl(mut bytes: &[u8]) -> bool {
    while let [a, b, ..] = bytes {
        let next = u16::from_le_bytes([*a, *b]) as usize;
        match next {
            0 => return bytes.len() == 2,
            2.. if next <= bytes.len() => bytes = &bytes[next..],
            _ => return false,
        }
    }
    false
}

pub(super) fn shell_string(value: PWSTR) -> OsString {
    if value.is_null() {
        return OsString::new();
    }
    unsafe {
        let string = OsString::from_wide(value.as_wide());
        CoTaskMemFree(Some(value.0.cast()));
        string
    }
}

pub(super) fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

pub(super) fn shell_item(target: &AssetTarget) -> windows::core::Result<IShellItem> {
    unsafe {
        match target {
            AssetTarget::Path(path) => {
                SHCreateItemFromParsingName(PCWSTR(wide_path(path).as_ptr()), None::<&IBindCtx>)
            }
            AssetTarget::Shell(bytes) => {
                let pidl = Pidl::from_bytes(bytes).map_err(|err| {
                    windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, err)
                })?;
                SHCreateItemFromIDList(pidl.0)
            }
            AssetTarget::Place(place) => {
                let pidl = place_pidl(place).map_err(|err| {
                    windows::core::Error::new(windows::Win32::Foundation::E_FAIL, err)
                })?;
                SHCreateItemFromIDList(pidl.0)
            }
        }
    }
}

pub(super) fn known_folders() -> Result<Vec<KnownFolder>, String> {
    let mut result = Vec::with_capacity(KnownLocation::ALL.len());
    let mut last_error = None;
    for kind in KnownLocation::ALL {
        let id = match kind {
            KnownLocation::Desktop => FOLDERID_Desktop,
            KnownLocation::Documents => FOLDERID_Documents,
            KnownLocation::Downloads => FOLDERID_Downloads,
            KnownLocation::Pictures => FOLDERID_Pictures,
            KnownLocation::Music => FOLDERID_Music,
            KnownLocation::Videos => FOLDERID_Videos,
        };
        let wide = match unsafe { SHGetKnownFolderPath(&id, KF_FLAG_DONT_VERIFY, None) } {
            Ok(wide) => wide,
            Err(err) => {
                last_error = Some(err);
                continue;
            }
        };
        let path = PathBuf::from(shell_string(wide));
        // Query the known-folder ID so a redirected UNC path need not be touched here.
        let name = unsafe {
            SHGetKnownFolderIDList(&id, KF_FLAG_DONT_VERIFY.0 as u32, None)
                .ok()
                .and_then(|pidl| Pidl::new(pidl).ok())
                .and_then(|pidl| {
                    windows::Win32::UI::Shell::SHGetNameFromIDList(pidl.0, SIGDN_NORMALDISPLAY).ok()
                })
                .map(shell_string)
        }
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| kind.label().into());
        result.push(KnownFolder { kind, name, path });
    }
    if result.is_empty()
        && let Some(last_error) = last_error
    {
        return Err(last_error.to_string());
    }
    Ok(result)
}

fn place_pidl(place: &Place) -> Result<Pidl, String> {
    let root_id = match place {
        Place::ThisPc => &FOLDERID_ComputerFolder,
        Place::Network => &FOLDERID_NetworkFolder,
        Place::RecycleBin => &FOLDERID_RecycleBinFolder,
        Place::Shell(bytes) => return Pidl::from_bytes(bytes),
    };
    let root =
        unsafe { SHGetKnownFolderIDList(root_id, 0, None) }.map_err(|err| err.to_string())?;
    Pidl::new(root)
}

pub(super) fn list(
    place: &Place,
    canceled: &AtomicBool,
    mut progress: impl FnMut(usize),
) -> Result<Vec<ShellRow>, String> {
    let root = place_pidl(place)?;
    let recycled = matches!(place, Place::RecycleBin);
    let read_properties = recycled || matches!(place, Place::Shell(_));
    unsafe {
        let desktop = SHGetDesktopFolder().map_err(|err| err.to_string())?;
        let folder: IShellFolder = desktop
            .BindToObject(root.0, None::<&IBindCtx>)
            .map_err(|err| err.to_string())?;
        let mut items = None;
        folder
            .EnumObjects(
                HWND::default(),
                (SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0) as u32,
                &mut items,
            )
            .ok()
            .map_err(|err| err.to_string())?;
        let Some(items) = items else {
            return Ok(Vec::new());
        };
        let deleted_from = property_key(w!("System.Recycle.DeletedFrom"));
        let deleted_date = property_key(w!("System.Recycle.DateDeleted"));
        let mut rows = Vec::new();
        while !canceled.load(Ordering::Relaxed) {
            let mut next = [ptr::null_mut()];
            let mut fetched = 0;
            let status = items.Next(&mut next, Some(&mut fetched));
            let child = Pidl::new(next[0]);
            status.ok().map_err(|err| err.to_string())?;
            if fetched == 0 {
                break;
            }
            let child = child?;
            let absolute = Pidl::new(ILCombine(Some(root.0), Some(child.0)))?;
            let Ok(item) = SHCreateItemFromIDList::<IShellItem>(absolute.0) else {
                continue;
            };
            let Ok(name) = item.GetDisplayName(SIGDN_NORMALDISPLAY).map(shell_string) else {
                continue;
            };
            let directory = item
                .GetAttributes(SFGAO_FOLDER)
                .is_ok_and(|attrs| attrs.contains(SFGAO_FOLDER));
            let path = (!recycled)
                .then(|| {
                    item.GetDisplayName(SIGDN_FILESYSPATH)
                        .ok()
                        .map(shell_string)
                        .filter(|value| !value.is_empty())
                        .map(PathBuf::from)
                })
                .flatten();
            let properties = read_properties
                .then(|| item.cast::<IShellItem2>().ok())
                .flatten();
            let size = properties
                .as_ref()
                .and_then(|props| props.GetUInt64(&PKEY_Size).ok());
            let modified = properties.as_ref().and_then(|props| {
                let key = if recycled {
                    deleted_date.as_ref().unwrap_or(&PKEY_DateModified)
                } else {
                    &PKEY_DateModified
                };
                props.GetFileTime(key).ok().and_then(file_time)
            });
            let original = if recycled {
                properties
                    .as_ref()
                    .and_then(|props| props.GetString(deleted_from.as_ref()?).ok())
                    .map(shell_string)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            } else {
                None
            };
            rows.push(ShellRow {
                pidl: absolute.to_bytes(),
                path,
                name,
                directory,
                size,
                modified,
                original,
            });
            progress(rows.len());
        }
        Ok(rows)
    }
}

fn property_key(name: PCWSTR) -> Option<PROPERTYKEY> {
    let mut key = PROPERTYKEY::default();
    unsafe { PSGetPropertyKeyFromName(name, &mut key) }
        .ok()
        .map(|()| key)
}

fn file_time(time: FILETIME) -> Option<SystemTime> {
    const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let ticks = u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
    let nanos = ticks.abs_diff(UNIX_EPOCH_TICKS);
    let duration = Duration::new(nanos / 10_000_000, (nanos % 10_000_000) as u32 * 100);
    if ticks >= UNIX_EPOCH_TICKS {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
    }
}

pub(super) fn details(path: &Path) -> Result<ItemDetails, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|err| err.to_string())?;
    let attrs = meta.file_attributes();
    let type_name = unsafe {
        SHCreateItemFromParsingName::<_, _, IShellItem2>(
            PCWSTR(wide_path(path).as_ptr()),
            None::<&IBindCtx>,
        )
        .and_then(|item| item.GetString(&PKEY_ItemTypeText))
        .ok()
        .map(shell_string)
        .map(|name| name.to_string_lossy().into_owned())
    };
    Ok(ItemDetails {
        size: meta.is_file().then_some(meta.len()),
        modified: meta.modified().ok(),
        created: meta.created().ok(),
        type_name,
        location: path.parent().unwrap_or(path).to_owned(),
        readonly: attrs & FILE_ATTRIBUTE_READONLY.0 != 0,
        hidden: attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::valid_pidl;

    #[test]
    fn pidl_framing_rejects_truncation_and_trailing_bytes() {
        assert!(valid_pidl(&[0, 0]));
        assert!(valid_pidl(&[4, 0, 1, 2, 3, 0, 1, 0, 0]));
        assert!(!valid_pidl(&[4, 0, 2]));
        assert!(!valid_pidl(&[1, 0, 0, 0]));
        assert!(!valid_pidl(&[0, 0, 0]));
        assert!(!valid_pidl(&[2, 0]));
    }
}

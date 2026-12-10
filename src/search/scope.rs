use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub(super) fn cache_dir() -> Option<&'static Path> {
    static CACHE_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHE_DIR
        .get_or_init(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(|base| PathBuf::from(base).join("Altove").join("search-cache"))
        })
        .as_deref()
}

pub(super) fn is_cache_path(path: &Path) -> bool {
    cache_dir().is_some_and(|dir| path.starts_with(dir))
}

#[cfg(windows)]
pub(super) fn fixed_drive(path: &Path) -> bool {
    use windows::{Win32::Storage::FileSystem::GetDriveTypeW, core::PCWSTR};

    crate::browser::drive_letter(path).is_some_and(|letter| {
        let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
        // DRIVE_FIXED
        unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == 3 }
    })
}

#[cfg(not(windows))]
pub(super) fn fixed_drive(_: &Path) -> bool {
    false
}

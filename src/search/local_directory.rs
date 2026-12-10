use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

#[cfg(any(test, not(windows)))]
use crate::browser::REPARSE_POINT;
use crate::browser::{Entry, EntryKind, EntryMetadata};
#[cfg(any(test, not(windows)))]
use std::fs;

#[cfg(windows)]
pub(super) mod profile;

pub(super) enum DirectoryName<'a> {
    #[cfg(windows)]
    Wide(&'a [u16]),
    #[cfg(any(test, not(windows)))]
    Os(&'a OsStr),
}

pub(super) struct DirectoryRow<'a> {
    pub(super) name: DirectoryName<'a>,
    pub(super) kind: EntryKind,
    pub(super) metadata: EntryMetadata,
    pub(super) file_id: Option<u64>,
}

pub(super) struct LocalDirectory(Directory);

enum Directory {
    #[cfg(windows)]
    Native(windows_directory::NativeDirectory),
    #[cfg(any(test, not(windows)))]
    Standard(Box<fs::ReadDir>),
}

#[cfg(any(test, not(windows)))]
pub(super) fn read(path: &Path) -> io::Result<LocalDirectory> {
    open(path, false)
}

#[cfg(any(test, not(windows)))]
pub(super) fn read_identified(path: &Path) -> io::Result<LocalDirectory> {
    open(path, true)
}

#[cfg(all(test, windows))]
pub(super) fn read_mft_candidate(path: &Path) -> io::Result<LocalDirectory> {
    windows_directory::NativeDirectory::open_exact(path, false)
        .map(|directory| LocalDirectory(Directory::Native(directory)))
}

#[cfg(windows)]
pub(super) fn read_mft_candidate_identified(path: &Path) -> io::Result<LocalDirectory> {
    windows_directory::NativeDirectory::open_exact(path, true)
        .map(|directory| LocalDirectory(Directory::Native(directory)))
}

#[cfg(windows)]
pub(super) use windows_directory::{MftScope, mft_scope_binding, mft_search_scope_path};
#[cfg(all(windows, test))]
pub(super) use windows_directory::{file_id, link_parents};
#[cfg(windows)]
pub(super) use windows_directory::{find_mft_candidate, mft_scope_identity};

#[cfg(all(test, not(windows)))]
pub(super) fn file_id(_: &Path) -> Option<u64> {
    None
}

#[cfg(all(test, not(windows)))]
pub(super) fn link_parents(_: &Path, _: &Path, _: u64) -> Option<Vec<PathBuf>> {
    None
}

#[cfg(any(test, not(windows)))]
fn open(path: &Path, with_ids: bool) -> io::Result<LocalDirectory> {
    #[cfg(windows)]
    if !windows_directory::standard_only() {
        if with_ids
            && let Ok(directory) = windows_directory::NativeDirectory::open_with_ids(path, true)
        {
            return Ok(LocalDirectory(Directory::Native(directory)));
        }
        match windows_directory::NativeDirectory::open(path) {
            Ok(directory) => return Ok(LocalDirectory(Directory::Native(directory))),
            Err(error) if !windows_directory::can_retry_with_std(&error) => return Err(error),
            Err(_) => {}
        }
    }
    #[cfg(not(windows))]
    let _ = with_ids;
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;

        metadata.file_attributes() & crate::browser::REPARSE_POINT != 0
    };
    #[cfg(not(windows))]
    let reparse = metadata.file_type().is_symlink();
    if !metadata.is_dir() || reparse {
        return Err(invalid_directory());
    }
    fs::read_dir(path).map(|directory| LocalDirectory(Directory::Standard(Box::new(directory))))
}

impl Iterator for LocalDirectory {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_identified()
            .map(|result| result.map(|(entry, _)| entry))
    }
}

impl LocalDirectory {
    #[cfg(windows)]
    pub(super) fn mft_candidate_directory_identity(&self) -> Option<(u64, u64)> {
        match &self.0 {
            Directory::Native(directory) => directory.directory_identity(),
            #[cfg(test)]
            Directory::Standard(_) => None,
        }
    }

    pub(super) fn map_next<R>(
        &mut self,
        consume: impl FnOnce(DirectoryRow<'_>) -> R,
    ) -> Option<io::Result<R>> {
        match &mut self.0 {
            #[cfg(windows)]
            Directory::Native(directory) => directory.map_next(|row, _| consume(row)),
            #[cfg(any(test, not(windows)))]
            Directory::Standard(directory) => directory
                .next()
                .map(|item| item.and_then(|item| map_std_row(item, consume))),
        }
    }

    pub(super) fn next_identified(&mut self) -> Option<io::Result<(Entry, Option<u64>)>> {
        match &mut self.0 {
            #[cfg(windows)]
            Directory::Native(directory) => directory.next_identified(),
            #[cfg(any(test, not(windows)))]
            Directory::Standard(directory) => directory.next().map(|entry| {
                entry
                    .and_then(|entry| Entry::from_dir_entry(&entry))
                    .map(|entry| (entry, None))
            }),
        }
    }
}

#[cfg(any(test, not(windows)))]
fn map_std_row<R>(
    item: fs::DirEntry,
    consume: impl FnOnce(DirectoryRow<'_>) -> R,
) -> io::Result<R> {
    let file_type = item.file_type()?;
    let is_directory = file_type.is_dir();
    #[cfg(windows)]
    let is_directory = {
        use std::os::windows::fs::FileTypeExt;

        is_directory || file_type.is_symlink_dir()
    };
    let kind = if is_directory {
        EntryKind::Directory
    } else if file_type.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    let info = item.metadata()?;
    #[cfg(windows)]
    let attributes = {
        use std::os::windows::fs::MetadataExt;

        info.file_attributes()
    };
    #[cfg(not(windows))]
    let attributes = 0;
    let attributes = if file_type.is_symlink() {
        attributes | REPARSE_POINT
    } else {
        attributes
    };
    let metadata = EntryMetadata {
        attributes,
        size: (kind == EntryKind::File).then_some(info.len()),
        created: info.created().ok(),
        modified: info.modified().ok(),
    };
    let name = item.file_name();
    Ok(consume(DirectoryRow {
        name: DirectoryName::Os(&name),
        kind,
        metadata,
        file_id: None,
    }))
}

fn invalid_directory() -> io::Error {
    io::Error::other("再解析ポイントは再帰検索の対象外です")
}

pub(in crate::search) enum ChildPaths {
    Prefix(OsString),
    #[cfg(windows)]
    Verbatim(PathBuf),
}

impl ChildPaths {
    pub(in crate::search) fn new(root: &Path) -> Self {
        #[cfg(windows)]
        if matches!(root.components().next(), Some(std::path::Component::Prefix(prefix)) if prefix.kind().is_verbatim())
        {
            // Preserve the standard library's verbatim path normalization.
            return Self::Verbatim(root.to_path_buf());
        }
        let mut prefix = PathBuf::with_capacity(root.as_os_str().len() + 1);
        prefix.as_mut_os_string().push(root.as_os_str());
        // Resolve the separator once, including the drive-relative `C:` case.
        prefix.push("");
        Self::Prefix(prefix.into_os_string())
    }

    /// Joins a validated single relative path component.
    pub(in crate::search) fn join(&self, name: &OsStr) -> PathBuf {
        match self {
            Self::Prefix(prefix) => {
                let mut path = OsString::with_capacity(prefix.len() + name.len());
                path.push(prefix);
                path.push(name);
                path.into()
            }
            #[cfg(windows)]
            Self::Verbatim(root) => root.join(name),
        }
    }
}

#[cfg(windows)]
mod windows_directory {
    use std::{
        borrow::Cow,
        cell::RefCell,
        ffi::{OsStr, OsString},
        fs::{File, OpenOptions},
        io,
        mem::{align_of, offset_of, size_of, size_of_val},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::OpenOptionsExt,
            io::AsRawHandle,
        },
        path::{Component, Path, PathBuf, Prefix},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    #[cfg(feature = "search-perf")]
    use windows::Win32::{
        Foundation::{
            NTSTATUS, RtlNtStatusToDosError, STATUS_NO_MORE_FILES, STATUS_SUCCESS, UNICODE_STRING,
        },
        System::IO::{IO_STATUS_BLOCK, PIO_APC_ROUTINE},
    };
    use windows::{
        Win32::{
            Foundation::{ERROR_NO_MORE_FILES, HANDLE},
            Storage::FileSystem::{
                FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_ID_EXTD_DIR_INFO,
                FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FileAttributeTagInfo,
                FileFullDirectoryInfo, FileIdExtdDirectoryInfo, FileIdInfo,
                GetFileInformationByHandleEx, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
            },
        },
        core::HRESULT,
    };

    #[cfg(test)]
    use std::collections::HashSet;
    #[cfg(test)]
    use windows::{
        Win32::{
            Foundation::{
                ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_HANDLE_EOF,
                ERROR_INVALID_FUNCTION, ERROR_INVALID_LEVEL, ERROR_INVALID_PARAMETER,
                ERROR_NOT_SUPPORTED, ERROR_SHARING_VIOLATION,
            },
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FindClose, FindFirstFileNameW, FindNextFileNameW,
                GetFileInformationByHandle, VOLUME_NAME_NONE,
            },
        },
        core::{PCWSTR, PWSTR},
    };

    use super::{ChildPaths, DirectoryName, DirectoryRow, invalid_directory, profile};
    use crate::browser::{Entry, EntryKind, EntryMetadata, REPARSE_POINT};

    const HEADER_SIZE: usize = offset_of!(FILE_FULL_DIR_INFO, FileName);
    const BUFFER_SIZE: usize = 64 * 1024;
    const NAME_SURROGATE: u32 = 0x2000_0000;
    #[cfg(test)]
    const MAX_LINKS: usize = 1_024;
    const PATH_BUFFER_UNITS: usize = 32_768;
    const BACKSLASH: u16 = b'\\' as u16;
    const VERBATIM_DOS: [u16; 4] = [92, 92, 63, 92];

    #[cfg(test)]
    pub(in crate::search) fn file_id(path: &Path) -> Option<u64> {
        file_identity(&open_without_follow(path)?).map(|(_, id)| id)
    }

    pub(in crate::search) fn find_mft_candidate(
        parent: &Path,
        name: &OsStr,
        identity: Option<(u64, u64)>,
        stop: &impl Fn() -> bool,
    ) -> Option<Entry> {
        let mut directory = NativeDirectory::open_exact(parent, identity.is_some()).ok()?;
        // Both identities come from the same no-follow parent listing. Opening
        // the leaf separately could require rights that enumeration does not.
        if let Some((parent_ref, _)) = identity
            && directory.directory_identity().map(|(_, id)| id) != Some(parent_ref)
        {
            return None;
        }
        let wide_name: Vec<_> = name.encode_wide().collect();
        while !stop() {
            let entry = directory.map_next(|row, root| {
                let name_matches = match &row.name {
                    DirectoryName::Wide(units) => *units == wide_name.as_slice(),
                    #[cfg(test)]
                    DirectoryName::Os(value) => *value == name,
                };
                (name_matches && identity.is_none_or(|(_, id)| row.file_id == Some(id)))
                    .then(|| into_identified_entry(row, root).0)
            })?;
            if let Ok(Some(entry)) = entry {
                return Some(entry);
            }
        }
        None
    }

    #[cfg(test)]
    fn open_without_follow(path: &Path) -> Option<File> {
        let (_, flags) = enumeration_options();
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .custom_flags(flags)
            .open(path)
            .ok()
    }

    fn file_identity(file: &File) -> Option<(u64, u64)> {
        let mut info = FILE_ID_INFO::default();
        // The no-follow handle identifies the same leaf named by the event.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileIdInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        }
        .ok()?;
        Some((info.VolumeSerialNumber, ntfs_id(&info.FileId.Identifier)?))
    }

    fn ntfs_id(identifier: &[u8]) -> Option<u64> {
        let (low, high) = identifier.split_first_chunk::<8>()?;
        let id = u64::from_le_bytes(*low);
        (id != 0 && high == [0; 8]).then_some(id)
    }

    #[derive(PartialEq, Eq)]
    #[cfg(test)]
    struct LinkInfo {
        volume: u64,
        id: u64,
        count: usize,
    }

    #[cfg(test)]
    fn link_info(file: &File) -> Option<LinkInfo> {
        let (volume, id) = file_identity(file)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // The Rust file owns this live no-follow handle throughout the call.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.ok()?;
        let count = info.nNumberOfLinks as usize;
        (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | REPARSE_POINT) == 0
            && (1..=MAX_LINKS).contains(&count))
        .then_some(LinkInfo { volume, id, count })
    }

    #[cfg(test)]
    struct LinkSearch(HANDLE);

    #[cfg(test)]
    impl Drop for LinkSearch {
        fn drop(&mut self) {
            // Only a successful FindFirstFileNameW creates this search handle.
            let _ = unsafe { FindClose(self.0) };
        }
    }

    #[cfg(test)]
    pub(in crate::search) fn link_parents(
        scope: &Path,
        known_path: &Path,
        expected_id: u64,
    ) -> Option<Vec<PathBuf>> {
        let drive = absolute_disk(scope)?;
        if absolute_disk(known_path)? != drive || !known_path.parent()?.starts_with(scope) {
            return None;
        }
        let root = PathBuf::from(OsString::from_wide(&[
            u16::from(drive),
            b':' as u16,
            BACKSLASH,
        ]));
        let representative = open_without_follow(known_path)?;
        let expected = link_info(&representative)?;
        if expected.id != expected_id {
            return None;
        }
        let mut buffer = vec![0; PATH_BUFFER_UNITS];
        let volume_root = open_without_follow(&root)?;
        if file_identity(&volume_root)?.0 != expected.volume
            || !matches_volume_path(&volume_root, &root, &root, &mut buffer)
            || !matches_volume_path(&representative, &root, known_path, &mut buffer)
        {
            return None;
        }
        if scope != root.as_path() {
            let scoped = open_without_follow(scope)?;
            if file_identity(&scoped)?.0 != expected.volume
                || !matches_volume_path(&scoped, &root, scope, &mut buffer)
            {
                return None;
            }
        }

        let mut name = vec![BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH];
        name.extend(
            known_path
                .as_os_str()
                .encode_wide()
                .map(|unit| if unit == b'/' as u16 { BACKSLASH } else { unit }),
        );
        if name.contains(&0) || name.len() >= PATH_BUFFER_UNITS {
            return None;
        }
        name.push(0);
        let mut length = buffer.len() as u32;
        buffer[0] = 0;
        // Both UTF-16 buffers remain live, and length is the writable buffer capacity.
        let search = LinkSearch(
            unsafe {
                FindFirstFileNameW(
                    PCWSTR(name.as_ptr()),
                    0,
                    &mut length,
                    PWSTR(buffer.as_mut_ptr()),
                )
            }
            .ok()?,
        );
        let mut seen = HashSet::with_capacity(expected.count);
        let mut parents = HashSet::new();
        loop {
            if length as usize > buffer.len() {
                return None;
            }
            let end = buffer.iter().position(|&unit| unit == 0)?;
            let path = volume_member(&root, &buffer[..end])?;
            let parent = path.parent()?;
            if seen.len() == expected.count || !seen.insert(path.clone()) {
                return None;
            }
            if parent.starts_with(scope) {
                if path.as_path() != known_path {
                    let file = open_without_follow(&path)?;
                    if link_info(&file)? != expected
                        || !matches_volume_path(&file, &root, &path, &mut buffer)
                    {
                        return None;
                    }
                }
                parents.insert(parent.to_owned());
            } else if possibly_within_scope(parent, scope) {
                return None;
            }
            length = buffer.len() as u32;
            buffer[0] = 0;
            // The search owns a live handle, and the UTF-16 buffer is writable.
            match unsafe { FindNextFileNameW(search.0, &mut length, PWSTR(buffer.as_mut_ptr())) } {
                Ok(()) => {}
                Err(error) if error.code() == HRESULT::from_win32(ERROR_HANDLE_EOF.0) => break,
                Err(_) => return None,
            }
        }
        let reopened = open_without_follow(known_path)?;
        if seen.len() != expected.count
            || !seen.contains(known_path)
            || link_info(&representative)? != expected
            || link_info(&reopened)? != expected
            || !matches_volume_path(&reopened, &root, known_path, &mut buffer)
        {
            return None;
        }
        let mut parents: Vec<_> = parents.into_iter().collect();
        parents.sort_unstable();
        Some(parents)
    }

    #[cfg(test)]
    fn absolute_disk(path: &Path) -> Option<u8> {
        let mut components = path.components();
        let Component::Prefix(prefix) = components.next()? else {
            return None;
        };
        let Prefix::Disk(drive) = prefix.kind() else {
            return None;
        };
        (components.next() == Some(Component::RootDir)
            && components.all(|part| matches!(part, Component::Normal(_))))
        .then_some(drive)
    }

    #[cfg(test)]
    fn matches_volume_path(file: &File, root: &Path, path: &Path, buffer: &mut [u16]) -> bool {
        // VOLUME_NAME_NONE provides the actual volume-relative name, independent of its mount.
        let length = unsafe {
            GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), buffer, VOLUME_NAME_NONE)
        } as usize;
        length != 0
            && length < buffer.len()
            && volume_member(root, &buffer[..length]).as_deref() == Some(path)
    }

    #[cfg(test)]
    fn volume_member(root: &Path, name: &[u16]) -> Option<PathBuf> {
        let relative = name.strip_prefix(&[BACKSLASH])?;
        if relative.is_empty() {
            return Some(root.to_owned());
        }
        let valid = relative.split(|&unit| unit == BACKSLASH).all(|part| {
            !part.is_empty()
                && part != [b'.' as u16]
                && part != [b'.' as u16, b'.' as u16]
                && !part
                    .iter()
                    .any(|&unit| unit == 0 || unit == b':' as u16 || unit == b'/' as u16)
        });
        valid.then(|| root.join(OsString::from_wide(relative)))
    }

    #[cfg(test)]
    fn possibly_within_scope(path: &Path, scope: &Path) -> bool {
        let mut path = path.components();
        scope.components().all(|part| {
            let Some(candidate) = path.next() else {
                return false;
            };
            if candidate == part {
                return true;
            }
            let (Component::Normal(candidate), Component::Normal(part)) = (candidate, part) else {
                return false;
            };
            let candidate = candidate.as_encoded_bytes();
            let part = part.as_encoded_bytes();
            !candidate.is_ascii() || !part.is_ascii() || candidate.eq_ignore_ascii_case(part)
        })
    }

    thread_local! {
        static SPARE_BUFFER: RefCell<Option<Box<[u64]>>> = const { RefCell::new(None) };
    }

    struct BatchBuffer {
        words: Box<[u64]>,
        filled: usize,
    }

    impl BatchBuffer {
        fn new(bytes: usize) -> Self {
            let count = bytes / size_of::<u64>();
            let words = SPARE_BUFFER
                .with(|spare| spare.borrow_mut().take())
                .filter(|words| words.len() == count);
            Self {
                words: words.unwrap_or_else(|| vec![0; count].into_boxed_slice()),
                filled: 0,
            }
        }

        fn bytes(&self) -> &[u8] {
            // The buffer is initialized and its u64 elements have no padding.
            unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast(), self.filled) }
        }
    }

    impl Drop for BatchBuffer {
        fn drop(&mut self) {
            let words = std::mem::take(&mut self.words);
            let _ = SPARE_BUFFER.try_with(|spare| {
                spare.borrow_mut().get_or_insert(words);
            });
        }
    }

    #[cfg(test)]
    pub(super) fn standard_only() -> bool {
        #[cfg(test)]
        {
            static STANDARD: std::sync::LazyLock<bool> =
                std::sync::LazyLock::new(|| std::env::var_os("ALTOVE_TEST_STD_READ_DIR").is_some());
            *STANDARD
        }
        #[cfg(not(test))]
        false
    }

    fn enumeration_options() -> (usize, u32) {
        const OPEN_FLAGS: u32 = FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0;
        #[cfg(test)]
        {
            use std::sync::LazyLock;
            use windows::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN;

            static OPTIONS: LazyLock<(usize, u32)> = LazyLock::new(|| {
                let bytes = std::env::var("ALTOVE_TEST_DIR_BUFFER_KIB")
                    .ok()
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|size| matches!(*size, 16 | 32 | 64 | 128 | 256))
                    .map_or(BUFFER_SIZE, |size| size * 1024);
                let sequential = if std::env::var_os("ALTOVE_TEST_DIR_SEQUENTIAL").is_some() {
                    FILE_FLAG_SEQUENTIAL_SCAN.0
                } else {
                    0
                };
                (bytes, OPEN_FLAGS | sequential)
            });
            *OPTIONS
        }
        #[cfg(not(test))]
        (BUFFER_SIZE, OPEN_FLAGS)
    }

    #[cfg(test)]
    pub(super) fn can_retry_with_std(error: &io::Error) -> bool {
        error.raw_os_error().is_some_and(|code| {
            [
                ERROR_ACCESS_DENIED,
                ERROR_FILE_NOT_FOUND,
                ERROR_INVALID_FUNCTION,
                ERROR_INVALID_LEVEL,
                ERROR_INVALID_PARAMETER,
                ERROR_NOT_SUPPORTED,
                ERROR_SHARING_VIOLATION,
            ]
            .into_iter()
            .any(|expected| code as u32 == expected.0)
        })
    }

    pub(super) struct NativeDirectory {
        root: ChildPaths,
        file: Option<File>,
        buffer: BatchBuffer,
        next: Option<usize>,
        with_ids: bool,
        reader: DirectoryReader,
    }

    impl NativeDirectory {
        #[cfg(test)]
        pub(super) fn open(path: &Path) -> io::Result<Self> {
            Self::open_with_ids(path, false)
        }

        #[cfg(test)]
        pub(super) fn open_with_ids(path: &Path, with_ids: bool) -> io::Result<Self> {
            Self::open_path(path, with_ids, false)
        }

        pub(super) fn open_exact(path: &Path, with_ids: bool) -> io::Result<Self> {
            Self::open_path(path, with_ids, true)
        }

        pub(super) fn directory_identity(&self) -> Option<(u64, u64)> {
            self.file.as_ref().and_then(file_identity)
        }

        fn open_path(path: &Path, with_ids: bool, exact: bool) -> io::Result<Self> {
            Self::open_with_reader(path, with_ids, exact, DirectoryReader::selected())
        }

        fn open_with_reader(
            path: &Path,
            with_ids: bool,
            exact: bool,
            reader: DirectoryReader,
        ) -> io::Result<Self> {
            let (buffer_size, flags) = enumeration_options();
            let file = open_listable(path, flags, exact)?;

            let mut directory = Self {
                root: ChildPaths::new(path),
                file: Some(file),
                buffer: BatchBuffer::new(buffer_size),
                next: None,
                with_ids,
                reader,
            };
            // Probe the information class before returning any rows, so a
            // caller can use the standard reader if the filesystem declines it.
            let initial = directory.fetch();
            #[cfg(feature = "search-perf")]
            if let (DirectoryReader::Nt, Err(_)) = (reader, &initial) {
                // An unsuccessful NT query can move the directory cursor. Start
                // the Win32 retry from a fresh no-follow handle before publishing.
                static FIRST_RETRY: std::sync::Once = std::sync::Once::new();
                FIRST_RETRY.call_once(|| {
                    if crate::search::search_performance_trace() {
                        eprintln!("altove_perf search_directory_reader nt_retry_win32");
                    }
                });
                directory.file = Some(open_listable(path, flags, exact)?);
                directory.reader = DirectoryReader::Win32;
                directory.fetch()?;
                return Ok(directory);
            }
            initial?;
            Ok(directory)
        }

        fn fetch(&mut self) -> io::Result<()> {
            let Some(file) = &self.file else {
                return Ok(());
            };
            match self.reader.read(file, &mut self.buffer, self.with_ids) {
                Ok(Some(bytes)) => {
                    self.buffer.filled = bytes;
                    self.next = Some(0);
                    Ok(())
                }
                terminal => {
                    profile::measure(profile::Api::Close, || self.file = None);
                    terminal.map(|_| ())
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    enum DirectoryReader {
        Win32,
        #[cfg(feature = "search-perf")]
        Nt,
    }

    impl DirectoryReader {
        fn selected() -> Self {
            #[cfg(feature = "search-perf")]
            {
                static NT: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
                    let enabled = std::env::var_os("ALTOVE_TEST_NT_DIRECTORY")
                        .is_some_and(|value| value == "1");
                    if enabled && crate::search::search_performance_trace() {
                        eprintln!("altove_perf search_directory_reader nt");
                    }
                    enabled
                });
                if *NT {
                    return Self::Nt;
                }
            }
            Self::Win32
        }

        fn read(
            self,
            file: &File,
            buffer: &mut BatchBuffer,
            with_ids: bool,
        ) -> io::Result<Option<usize>> {
            #[cfg(feature = "search-perf")]
            if let Self::Nt = self {
                return read_nt(file, buffer, with_ids);
            }
            let words = &mut buffer.words;
            let capacity = size_of_val(words.as_ref());
            // The initialized buffer is 8-byte aligned and lives through this
            // synchronous call. Entries are linked by offsets inside it.
            let result = profile::measure(profile::Api::Read, || unsafe {
                GetFileInformationByHandleEx(
                    HANDLE(file.as_raw_handle()),
                    if with_ids {
                        FileIdExtdDirectoryInfo
                    } else {
                        FileFullDirectoryInfo
                    },
                    words.as_mut_ptr().cast(),
                    capacity as u32,
                )
            });
            match result {
                Ok(()) => Ok(Some(capacity)),
                Err(error) => {
                    let error = io_error(error);
                    if error.raw_os_error() == Some(ERROR_NO_MORE_FILES.0 as i32) {
                        Ok(None)
                    } else {
                        Err(error)
                    }
                }
            }
        }
    }

    #[cfg(feature = "search-perf")]
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryDirectoryFileEx(
            file: HANDLE,
            event: HANDLE,
            apc: PIO_APC_ROUTINE,
            apc_context: *const std::ffi::c_void,
            status: *mut IO_STATUS_BLOCK,
            information: *mut std::ffi::c_void,
            length: u32,
            class: i32,
            flags: u32,
            name: *const UNICODE_STRING,
        ) -> NTSTATUS;
    }

    #[cfg(feature = "search-perf")]
    fn read_nt(file: &File, buffer: &mut BatchBuffer, with_ids: bool) -> io::Result<Option<usize>> {
        // Values of FILE_INFORMATION_CLASS, distinct from Win32's FILE_INFO_BY_HANDLE_CLASS.
        const FULL_DIRECTORY_INFORMATION: i32 = 2;
        const ID_EXTD_DIRECTORY_INFORMATION: i32 = 60;
        let mut status = IO_STATUS_BLOCK::default();
        let capacity = size_of_val(buffer.words.as_ref());
        // open_listable uses a synchronous handle. The aligned output and status
        // block remain live throughout the call.
        let result = profile::measure(profile::Api::Read, || unsafe {
            NtQueryDirectoryFileEx(
                HANDLE(file.as_raw_handle()),
                HANDLE::default(),
                None,
                std::ptr::null(),
                &mut status,
                buffer.words.as_mut_ptr().cast(),
                capacity as u32,
                if with_ids {
                    ID_EXTD_DIRECTORY_INFORMATION
                } else {
                    FULL_DIRECTORY_INFORMATION
                },
                0,
                std::ptr::null(),
            )
        });
        nt_read_length(result, status.Information, capacity, with_ids)
    }

    #[cfg(feature = "search-perf")]
    fn nt_read_length(
        status: NTSTATUS,
        written: usize,
        capacity: usize,
        with_ids: bool,
    ) -> io::Result<Option<usize>> {
        match status {
            STATUS_NO_MORE_FILES if written == 0 => Ok(None),
            STATUS_SUCCESS => {
                let header = if with_ids {
                    offset_of!(FILE_ID_EXTD_DIR_INFO, FileName)
                } else {
                    HEADER_SIZE
                };
                if (header + size_of::<u16>()..=capacity).contains(&written) {
                    Ok(Some(written))
                } else {
                    // NT can return STATUS_SUCCESS with zero bytes when the
                    // remaining entry cannot fit. This is never a complete read.
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "NT の列挙結果サイズが不正です",
                    ))
                }
            }
            // SAFETY: the status is a value from a completed system call.
            other => Err(io::Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(other) } as i32,
            )),
        }
    }

    pub(in crate::search) fn mft_scope_identity(path: &Path) -> Option<(u64, u64)> {
        // The caller's normal token must be able to list the exact directory,
        // independently of the privileges used to enumerate the volume.
        let (_, flags) = enumeration_options();
        let file = open_listable(path, flags, true).ok()?;
        file_identity(&file)
    }

    pub(in crate::search) fn mft_search_scope_path(path: &Path) -> Option<Cow<'_, Path>> {
        let mut components = path.components();
        let Component::Prefix(prefix) = components.next()? else {
            return None;
        };
        let drive = match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                char::from(drive.to_ascii_uppercase())
            }
            _ => return None,
        };
        if components.next() != Some(Component::RootDir)
            || components
                .clone()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return None;
        }
        let (_, flags) = enumeration_options();
        if open_listable(path, flags, true).is_ok() {
            return Some(Cow::Borrowed(path));
        }

        let mut resolved = if matches!(prefix.kind(), Prefix::VerbatimDisk(_)) {
            PathBuf::from(format!(r"\\?\{drive}:\"))
        } else {
            PathBuf::from(format!(r"{drive}:\"))
        };
        for part in components {
            resolved.push(part.as_os_str());
            // Resolve spelling one directory at a time. Opening every component
            // without following reparse points also rejects case-only junctions.
            let file = open_directory(&resolved, flags, FILE_READ_ATTRIBUTES.0).ok()?;
            let name = final_dos_path(HANDLE(file.as_raw_handle()))?;
            let actual = PathBuf::from(OsString::from_wide(name.strip_prefix(&VERBATIM_DOS)?));
            resolved.pop();
            let parent: Vec<_> = resolved.as_os_str().encode_wide().collect();
            let parent = parent.strip_prefix(&VERBATIM_DOS).unwrap_or(&parent);
            if !actual
                .parent()?
                .as_os_str()
                .encode_wide()
                .eq(parent.iter().copied())
            {
                return None;
            }
            resolved.push(actual.file_name()?);
        }
        open_listable(&resolved, flags, true).ok()?;
        Some(Cow::Owned(resolved))
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(in crate::search) struct MftScope {
        pub(in crate::search) identity: (u64, u64),
        pub(in crate::search) volume_device: [u16; 49],
    }

    pub(in crate::search) fn mft_scope_binding(path: &Path) -> Option<MftScope> {
        use windows::Win32::Storage::FileSystem::VOLUME_NAME_GUID;

        let (_, flags) = enumeration_options();
        let file = open_listable(path, flags, true).ok()?;
        let identity = file_identity(&file)?;
        let handle = HANDLE(file.as_raw_handle());
        let mut name = vec![0; 512];
        let volume_device = loop {
            let length =
                unsafe { GetFinalPathNameByHandleW(handle, &mut name, VOLUME_NAME_GUID) } as usize;
            if length == 0 || length >= PATH_BUFFER_UNITS {
                return None;
            }
            if length < name.len() {
                // Open the volume device itself by omitting the trailing slash.
                let mut device: [u16; 49] = name.get(..length)?.get(..49)?.try_into().ok()?;
                if !device[..11]
                    .iter()
                    .copied()
                    .eq(r"\\?\Volume{".encode_utf16())
                    || device[47] != u16::from(b'}')
                    || device[48] != BACKSLASH
                {
                    return None;
                }
                device[48] = 0;
                break device;
            }
            name.resize(length + 1, 0);
        };
        Some(MftScope {
            identity,
            volume_device,
        })
    }

    fn open_listable(path: &Path, flags: u32, exact: bool) -> io::Result<File> {
        let file = open_directory(path, flags, FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0)?;
        if exact && !exact_handle_path(HANDLE(file.as_raw_handle()), path) {
            return Err(invalid_directory());
        }
        Ok(file)
    }

    fn open_directory(path: &Path, flags: u32, access: u32) -> io::Result<File> {
        let file = profile::measure(profile::Api::Open, || {
            OpenOptions::new()
                .access_mode(access)
                .custom_flags(flags)
                .open(path)
        })?;
        let handle = HANDLE(file.as_raw_handle());
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        // Check the object on the no-follow handle that will be enumerated.
        profile::measure(profile::Api::Tag, || unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                (&raw mut tag).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        })
        .map_err(io_error)?;
        if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
            || tag.FileAttributes & REPARSE_POINT != 0
        {
            return Err(invalid_directory());
        }
        Ok(file)
    }

    fn exact_handle_path(handle: HANDLE, expected: &Path) -> bool {
        // Check the normalized name on the same handle used for enumeration.
        // A junction inserted into a previously checked ancestor can redirect a
        // later path-based open even when its final component is not a junction.
        let Some(name) = final_dos_path(handle) else {
            return false;
        };
        let Some(actual) = name.strip_prefix(&VERBATIM_DOS) else {
            return false;
        };
        let requested: Vec<_> = expected.as_os_str().encode_wide().collect();
        actual == requested.strip_prefix(&VERBATIM_DOS).unwrap_or(&requested)
    }

    fn final_dos_path(handle: HANDLE) -> Option<Vec<u16>> {
        let mut name = vec![0; 512];
        loop {
            let size =
                unsafe { GetFinalPathNameByHandleW(handle, &mut name, VOLUME_NAME_DOS) } as usize;
            if size == 0 || size >= PATH_BUFFER_UNITS {
                return None;
            }
            if size < name.len() {
                name.truncate(size);
                return Some(name);
            }
            name.resize(size + 1, 0);
        }
    }

    #[cfg(test)]
    impl Iterator for NativeDirectory {
        type Item = io::Result<Entry>;

        fn next(&mut self) -> Option<Self::Item> {
            self.next_identified()
                .map(|result| result.map(|(entry, _)| entry))
        }
    }

    impl NativeDirectory {
        pub(super) fn next_identified(&mut self) -> Option<io::Result<(Entry, Option<u64>)>> {
            self.map_next(into_identified_entry)
        }

        pub(super) fn map_next<R>(
            &mut self,
            consume: impl FnOnce(DirectoryRow<'_>, &ChildPaths) -> R,
        ) -> Option<io::Result<R>> {
            loop {
                if self.next.is_none()
                    && let Err(error) = self.fetch()
                {
                    return Some(Err(error));
                }
                let offset = self.next.take()?;
                let record = match Record::parse_format(self.buffer.bytes(), offset, self.with_ids)
                {
                    Ok(record) => record,
                    Err(error) => {
                        self.file = None;
                        return Some(Err(error));
                    }
                };
                self.next = record.next;
                if matches!(record.name, [46] | [46, 46]) {
                    continue;
                }
                return Some(record.row().map(|row| consume(row, &self.root)));
            }
        }
    }

    fn into_identified_entry(row: DirectoryRow<'_>, root: &ChildPaths) -> (Entry, Option<u64>) {
        let name = match row.name {
            DirectoryName::Wide(name) => OsString::from_wide(name),
            #[cfg(test)]
            DirectoryName::Os(name) => name.to_owned(),
        };
        let entry = Entry {
            path: root.join(&name),
            name,
            kind: row.kind,
            metadata: row.metadata,
        };
        (entry, row.file_id)
    }

    fn io_error(error: windows::core::Error) -> io::Error {
        let code = error.code();
        let raw = (code.0 & 0xffff) as u32;
        if code == HRESULT::from_win32(raw) {
            io::Error::from_raw_os_error(raw as i32)
        } else {
            io::Error::other(error)
        }
    }

    struct Record<'a> {
        next: Option<usize>,
        name: &'a [u16],
        attributes: u32,
        tag: u32,
        size: i64,
        creation: i64,
        write: i64,
        id: Option<u64>,
    }

    impl<'a> Record<'a> {
        #[cfg(test)]
        fn parse(bytes: &'a [u8], offset: usize) -> io::Result<Self> {
            Self::parse_format(bytes, offset, false)
        }

        fn parse_format(bytes: &'a [u8], offset: usize, with_ids: bool) -> io::Result<Self> {
            let invalid = || {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ディレクトリの項目情報が正しくありません",
                )
            };
            let bytes = bytes.get(offset..).ok_or_else(invalid)?;
            let header_size = if with_ids {
                offset_of!(FILE_ID_EXTD_DIR_INFO, FileName)
            } else {
                HEADER_SIZE
            };
            let header = bytes.get(..header_size).ok_or_else(invalid)?;
            let u32_at = |at| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
            let i64_at = |at| i64::from_le_bytes(header[at..at + 8].try_into().unwrap());
            let next = u32_at(offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset)) as usize;
            let name_len = u32_at(offset_of!(FILE_FULL_DIR_INFO, FileNameLength)) as usize;
            let name_end = header_size.checked_add(name_len).ok_or_else(invalid)?;
            if name_len == 0
                || !name_len.is_multiple_of(size_of::<u16>())
                || (next != 0
                    && (!next.is_multiple_of(size_of::<u64>())
                        || next < name_end
                        || next > bytes.len().saturating_sub(header_size)))
            {
                return Err(invalid());
            }
            let name = bytes.get(header_size..name_end).ok_or_else(invalid)?;
            if name.as_ptr().align_offset(align_of::<u16>()) != 0 {
                return Err(invalid());
            }
            // The nonempty slice is aligned and has a whole number of UTF-16
            // units. All u16 bit patterns are valid, including lone surrogates.
            let name = unsafe { std::slice::from_raw_parts(name.as_ptr().cast(), name_len / 2) };
            Ok(Self {
                next: (next != 0).then_some(offset + next),
                name,
                attributes: u32_at(offset_of!(FILE_FULL_DIR_INFO, FileAttributes)),
                // FileFullDirectoryInformation repurposes EaSize for the
                // reparse tag when FILE_ATTRIBUTE_REPARSE_POINT is present.
                tag: if with_ids {
                    u32_at(offset_of!(FILE_ID_EXTD_DIR_INFO, ReparsePointTag))
                } else {
                    u32_at(offset_of!(FILE_FULL_DIR_INFO, EaSize))
                },
                size: i64_at(offset_of!(FILE_FULL_DIR_INFO, EndOfFile)),
                creation: i64_at(offset_of!(FILE_FULL_DIR_INFO, CreationTime)),
                write: i64_at(offset_of!(FILE_FULL_DIR_INFO, LastWriteTime)),
                id: with_ids
                    .then(|| {
                        let offset = offset_of!(FILE_ID_EXTD_DIR_INFO, FileId);
                        ntfs_id(&header[offset..offset + 16])
                    })
                    .flatten(),
            })
        }

        #[cfg(test)]
        fn entry(self, root: &ChildPaths) -> io::Result<Entry> {
            self.row().map(|row| into_identified_entry(row, root).0)
        }

        fn row(self) -> io::Result<DirectoryRow<'a>> {
            if self
                .name
                .iter()
                .any(|&unit| matches!(unit, 0 | 47 | 58 | 92))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ディレクトリの項目名が正しくありません",
                ));
            }
            let kind = if self.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                EntryKind::Directory
            } else if self.attributes & REPARSE_POINT != 0 && self.tag & NAME_SURROGATE != 0 {
                EntryKind::Other
            } else {
                EntryKind::File
            };
            Ok(DirectoryRow {
                name: DirectoryName::Wide(self.name),
                kind,
                metadata: EntryMetadata {
                    attributes: self.attributes,
                    size: (kind == EntryKind::File).then_some(self.size as u64),
                    created: file_time(self.creation),
                    modified: file_time(self.write),
                },
                file_id: self.id,
            })
        }
    }

    fn file_time(ticks: i64) -> Option<SystemTime> {
        const UNIX_TICKS: i64 = 116_444_736_000_000_000;
        const TICKS_PER_SECOND: u64 = 10_000_000;
        let distance = ticks.abs_diff(UNIX_TICKS);
        let duration = Duration::new(
            distance / TICKS_PER_SECOND,
            ((distance % TICKS_PER_SECOND) * 100) as u32,
        );
        if ticks >= UNIX_TICKS {
            UNIX_EPOCH.checked_add(duration)
        } else {
            UNIX_EPOCH.checked_sub(duration)
        }
    }

    #[cfg(test)]
    mod tests {
        use std::{
            fs,
            path::PathBuf,
            sync::atomic::{AtomicUsize, Ordering},
        };

        use super::*;

        fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }

        fn record_bytes(words: &mut [u64]) -> &mut [u8] {
            // u64 storage is initialized and has no padding.
            unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), size_of_val(words)) }
        }

        #[test]
        fn bounds_checked_records_reject_truncated_names_and_invalid_next_offsets() {
            let mut words = [0_u64; 24];
            let bytes = record_bytes(&mut words);
            write_u32(bytes, offset_of!(FILE_FULL_DIR_INFO, FileNameLength), 2);
            bytes[HEADER_SIZE..HEADER_SIZE + 2].copy_from_slice(&65_u16.to_le_bytes());
            assert!(Record::parse(&bytes[..HEADER_SIZE - 1], 0).is_err());
            assert!(Record::parse(&bytes[..HEADER_SIZE + 1], 0).is_err());
            assert_eq!(
                Record::parse(&bytes[..HEADER_SIZE + 2], 0).unwrap().name,
                [65]
            );
            let next_field = offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset);
            for invalid in [1, 64, 73, 136, 192] {
                write_u32(bytes, next_field, invalid);
                assert!(Record::parse(bytes, 0).is_err(), "{invalid}");
            }
            write_u32(bytes, next_field, 72);
            assert_eq!(Record::parse(bytes, 0).unwrap().next, Some(72));
        }

        #[test]
        fn record_preserves_utf16_and_distinguishes_symlink_files_from_folders() {
            let mut words = [0_u64; 16];
            let bytes = record_bytes(&mut words);
            write_u32(bytes, offset_of!(FILE_FULL_DIR_INFO, FileNameLength), 2);
            bytes[HEADER_SIZE..HEADER_SIZE + 2].copy_from_slice(&0xd800_u16.to_le_bytes());
            let attrs = offset_of!(FILE_FULL_DIR_INFO, FileAttributes);
            let tag = offset_of!(FILE_FULL_DIR_INFO, EaSize);
            write_u32(bytes, attrs, REPARSE_POINT);
            write_u32(bytes, tag, 0xa000_000c);
            let root = ChildPaths::new(Path::new(r"C:\"));
            let entry = || Record::parse(bytes, 0).unwrap().entry(&root).unwrap();
            assert_eq!(entry().name, OsString::from_wide(&[0xd800]));
            for root in [
                "",
                "C:",
                r"C:\",
                r"C:\ディレクトリ",
                r"C:/folder/",
                r"\\server\share",
                r"\\?\C:\root\folder\..",
            ] {
                let root = Path::new(root);
                let entry = Record::parse(bytes, 0)
                    .unwrap()
                    .entry(&ChildPaths::new(root))
                    .unwrap();
                assert_eq!(entry.path.as_os_str(), root.join(entry.name).as_os_str());
            }
            assert_eq!(entry().kind, EntryKind::Other);
            write_u32(bytes, attrs, REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY.0);
            let folder = Record::parse(bytes, 0).unwrap().entry(&root).unwrap();
            assert_eq!(folder.kind, EntryKind::Directory);
            assert!(folder.metadata.is_reparse_point());
            write_u32(bytes, attrs, REPARSE_POINT);
            write_u32(bytes, tag, 0x8000_0013);
            let file = Record::parse(bytes, 0).unwrap().entry(&root).unwrap();
            assert_eq!(file.kind, EntryKind::File);
        }

        struct Fixture(PathBuf);

        impl Fixture {
            fn new() -> Self {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                let root = std::env::temp_dir().join(format!(
                    "altove-native-dir-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                fs::create_dir(&root).unwrap();
                Self(root)
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn mft_search_scope_resolves_path_spelling_before_identity_checks() {
            let fixture = Fixture::new();
            let root = fs::canonicalize(&fixture.0).unwrap();
            let exact = root.join("MixedCase").join("Leaf");
            fs::create_dir_all(&exact).unwrap();
            let alias = root.join("mixedcase").join("LEAF");

            assert!(matches!(
                mft_search_scope_path(&exact),
                Some(Cow::Borrowed(_))
            ));
            let resolved = mft_search_scope_path(&alias).unwrap();
            assert_eq!(resolved.as_ref(), exact.as_path());
            assert!(mft_scope_binding(&exact) == mft_scope_binding(&resolved));
            assert!(mft_scope_binding(&resolved).is_some());
            assert!(mft_search_scope_path(&root.join("missing")).is_none());
            let mut traversal = root.into_os_string();
            traversal.push(r"\MixedCase\..\MixedCase");
            assert!(mft_search_scope_path(Path::new(&traversal)).is_none());
        }

        #[test]
        fn hard_link_parents_require_current_file_identity_and_scope() {
            let fixture = Fixture::new();
            let left = fixture.0.join("left");
            let right = fixture.0.join("right");
            fs::create_dir(&left).unwrap();
            fs::create_dir(&right).unwrap();
            #[cfg(feature = "search-perf")]
            {
                let left_scope = mft_scope_binding(&left).unwrap();
                let right_scope = mft_scope_binding(&right).unwrap();
                assert_eq!(Some(left_scope.identity), mft_scope_identity(&left));
                assert_eq!(left_scope.volume_device, right_scope.volume_device);
                assert_ne!(left_scope.identity.1, right_scope.identity.1);
                assert_eq!(left_scope.volume_device[48], 0);
            }
            let representative = left.join("source.txt");
            fs::write(&representative, b"linked").unwrap();
            fs::hard_link(&representative, right.join("alias.txt")).unwrap();
            let expected = file_id(&representative).unwrap();
            #[cfg(feature = "search-perf")]
            for (parent, name) in [(&left, "source.txt"), (&right, "alias.txt")] {
                let mut listing = super::super::read_mft_candidate_identified(parent).unwrap();
                assert_eq!(
                    listing.mft_candidate_directory_identity(),
                    mft_scope_identity(parent)
                );
                let alias = std::iter::from_fn(|| listing.next_identified())
                    .map(Result::unwrap)
                    .find(|(entry, _)| entry.name == name)
                    .expect("find the hard-link entry in its own parent");
                assert_eq!(alias.1, Some(expected));
            }
            assert_eq!(
                link_parents(&fixture.0, &representative, expected),
                Some(vec![left.clone(), right])
            );
            assert_eq!(
                link_parents(&left, &representative, expected),
                Some(vec![left.clone()])
            );

            fs::rename(&representative, left.join("old.txt")).unwrap();
            fs::write(&representative, b"replacement").unwrap();
            assert!(link_parents(&fixture.0, &representative, expected).is_none());
        }

        #[test]
        fn native_entries_match_std_order_metadata_and_empty_directory() {
            let fixture = Fixture::new();
            let root = &fixture.0;
            assert_eq!(NativeDirectory::open(root).unwrap().count(), 0);
            fs::create_dir(root.join("folder")).unwrap();
            fs::write(root.join("z-文書.txt"), b"xyz").unwrap();
            fs::write(root.join("a.txt"), b"a").unwrap();
            let expected: Vec<_> = fs::read_dir(root)
                .unwrap()
                .map(|entry| Entry::from_dir_entry(&entry.unwrap()).unwrap())
                .collect();
            let actual = NativeDirectory::open(root)
                .unwrap()
                .collect::<io::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(actual, expected);
        }

        #[test]
        fn borrowed_directory_rows_preserve_native_and_standard_entries() {
            use super::super::{Directory, LocalDirectory};

            let fixture = Fixture::new();
            let root = &fixture.0;
            fs::create_dir(root.join("folder")).unwrap();
            fs::write(root.join("a-文書.txt"), b"abc").unwrap();
            fs::write(root.join("z.txt"), b"z").unwrap();
            let parent = ChildPaths::new(root);
            for native in [true, false] {
                let open = || {
                    LocalDirectory(if native {
                        Directory::Native(NativeDirectory::open_with_ids(root, true).unwrap())
                    } else {
                        Directory::Standard(Box::new(fs::read_dir(root).unwrap()))
                    })
                };
                let mut owned = open();
                let expected = std::iter::from_fn(|| owned.next_identified())
                    .collect::<io::Result<Vec<_>>>()
                    .unwrap();
                let mut mapped = open();
                let actual = std::iter::from_fn(|| {
                    mapped.map_next(|row| {
                        assert_eq!(matches!(&row.name, DirectoryName::Wide(_)), native);
                        assert_eq!(row.file_id.is_some(), native);
                        into_identified_entry(row, &parent)
                    })
                })
                .collect::<io::Result<Vec<_>>>()
                .unwrap();
                assert_eq!(actual, expected);
                assert_eq!(actual.len(), 3);
            }
        }

        #[cfg(feature = "search-perf")]
        #[test]
        fn nt_directory_length_never_treats_incomplete_batches_as_eof() {
            use windows::Win32::Foundation::{
                STATUS_ACCESS_DENIED, STATUS_BUFFER_OVERFLOW, STATUS_NO_SUCH_FILE,
            };

            for with_ids in [false, true] {
                let header = if with_ids {
                    offset_of!(FILE_ID_EXTD_DIR_INFO, FileName)
                } else {
                    HEADER_SIZE
                };
                let enough = header + size_of::<u16>();
                let read = |status, bytes| nt_read_length(status, bytes, BUFFER_SIZE, with_ids);
                assert_eq!(read(STATUS_SUCCESS, enough).unwrap(), Some(enough));
                assert!(read(STATUS_SUCCESS, 0).is_err());
                assert!(read(STATUS_SUCCESS, enough - 1).is_err());
                assert!(read(STATUS_SUCCESS, BUFFER_SIZE + 1).is_err());
                assert!(read(STATUS_BUFFER_OVERFLOW, enough).is_err());
                assert_eq!(read(STATUS_NO_MORE_FILES, 0).unwrap(), None);
                assert!(read(STATUS_NO_MORE_FILES, enough).is_err());
                assert!(read(STATUS_NO_SUCH_FILE, 0).is_err());
                assert_eq!(
                    read(STATUS_ACCESS_DENIED, 0).unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied
                );
            }
        }

        #[cfg(feature = "search-perf")]
        #[test]
        fn nt_directory_preserves_win32_order_metadata_ids_and_eof() {
            let fixture = Fixture::new();
            let root = &fixture.0;
            let read = |reader, ids| {
                let mut directory =
                    NativeDirectory::open_with_reader(root, ids, false, reader).unwrap();
                if matches!(reader, DirectoryReader::Nt) {
                    assert!(matches!(directory.reader, DirectoryReader::Nt));
                }
                let entries = std::iter::from_fn(|| directory.next_identified())
                    .collect::<io::Result<Vec<_>>>()
                    .unwrap();
                assert!(directory.next_identified().is_none());
                entries
            };
            for ids in [false, true] {
                assert!(read(DirectoryReader::Nt, ids).is_empty());
            }

            fs::create_dir(root.join("folder")).unwrap();
            let first = root.join("小さい名前.txt");
            fs::write(&first, b"content").unwrap();
            fs::hard_link(&first, root.join("hardlink.txt")).unwrap();
            // Long names put the listing across more than one 64 KiB batch.
            let long = "あ".repeat(240);
            for index in 0..128 {
                fs::write(root.join(format!("{index:03}-{long}.txt")), []).unwrap();
            }

            for ids in [false, true] {
                let actual = read(DirectoryReader::Nt, ids);
                assert_eq!(actual.len(), 131);
                assert_eq!(actual, read(DirectoryReader::Win32, ids));
                assert!(actual.iter().all(|(_, id)| id.is_some() == ids));
            }
        }
    }
}

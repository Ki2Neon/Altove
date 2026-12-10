//! The local NTFS posting engine proposes record numbers. Every returned link
//! is verified against the current tree under the original Windows token.

use std::{
    ffi::OsString,
    iter::Peekable,
    path::{Path, PathBuf},
};

#[cfg(not(windows))]
use crate::browser::ListingOptions;

#[cfg(all(windows, feature = "search-perf"))]
use std::time::Duration;
#[cfg(all(windows, feature = "search-perf"))]
pub(super) mod audit;
#[cfg(windows)]
mod broker;
#[cfg(all(windows, feature = "search-perf"))]
mod exact;
#[cfg(windows)]
mod fence;
#[cfg(windows)]
mod indexed;
#[cfg(windows)]
mod indexed_path;
#[cfg(windows)]
mod indexed_query;
#[cfg(windows)]
mod layout;
#[cfg(all(windows, any(test, feature = "search-perf")))]
mod matcher;
#[cfg(all(windows, any(test, feature = "search-perf")))]
mod namespace;
#[cfg(windows)]
mod posting_runs;
#[cfg(windows)]
mod posting_store;
#[cfg(windows)]
mod postings;
#[cfg(windows)]
mod protected;
#[cfg(all(windows, feature = "search-perf"))]
mod ranges;
#[cfg(all(windows, any(test, feature = "search-perf")))]
mod resident;
#[cfg(windows)]
mod verification;
#[cfg(all(windows, test))]
mod warm;

#[cfg(windows)]
pub(super) use broker::{available, request_access};

#[cfg(windows)]
pub(super) use indexed::{clear_index, indexed_search, prepare_indexed};

#[derive(Clone, Copy)]
pub(super) struct SearchRequest<'a> {
    pub(super) text: &'a str,
    pub(super) options: super::Options,
    pub(super) spec: &'a super::Spec,
    pub(super) nested: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SearchFailure {
    Scope,
    Prepare(PrepareError),
    Query,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrepareError {
    Interrupted,
    Busy,
    Scope,
    Volume,
    Watch,
    Journal,
    Layout,
    Storage,
    Memory,
    Transport,
}

pub(super) struct SearchResults {
    pub(super) entries: Vec<crate::browser::Entry>,
    pub(super) unverified: usize,
    pub(super) changed: bool,
}

#[cfg(not(windows))]
pub(super) fn indexed_search(
    _: &Path,
    _: ListingOptions,
    _: SearchRequest<'_>,
    _: &dyn Fn() -> bool,
) -> Result<SearchResults, SearchFailure> {
    Err(SearchFailure::Scope)
}

#[cfg(not(windows))]
pub(super) fn clear_index() -> Result<(), String> {
    Ok(())
}

pub(super) fn supports_scope(path: &Path) -> bool {
    #[cfg(windows)]
    {
        native::supports_scope(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

#[cfg(not(windows))]
pub(super) fn prepare_indexed(_: PathBuf, _: ListingOptions) {}

#[cfg(not(windows))]
pub(super) fn request_access(_: isize) -> bool {
    false
}

#[cfg(not(windows))]
pub(super) fn available() -> bool {
    false
}

pub(super) fn release_access() {
    #[cfg(windows)]
    {
        clear_resident();
        broker::release_access();
    }
}

pub(super) fn clear_resident() {
    #[cfg(windows)]
    {
        indexed::clear();
    }
    #[cfg(all(windows, feature = "search-perf"))]
    exact::clear_prepared();
}

pub(crate) fn run_worker(arguments: &mut Peekable<impl Iterator<Item = OsString>>) -> bool {
    #[cfg(windows)]
    {
        broker::run_worker(arguments)
    }
    #[cfg(not(windows))]
    {
        let _ = arguments;
        false
    }
}

#[cfg(all(windows, feature = "search-perf"))]
use native::{AuditInventory, audit_names, capture_resident, query_resident, replay_paths};

#[cfg(all(windows, feature = "search-perf"))]
use verification::VerifiedName as AuditName;

#[cfg(all(windows, feature = "search-perf"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuditMode {
    Stream,
    Parallel,
    Ranges,
    Resident,
    Namespace,
}

#[cfg(all(windows, feature = "search-perf"))]
const PREPARED_LIFETIME: Duration = Duration::from_secs(30);

#[cfg(windows)]
mod native {
    use std::{
        ffi::OsString,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::{Component, Prefix},
        sync::LazyLock,
    };

    use windows::{
        Win32::{
            Foundation::{GENERIC_READ, HANDLE},
            Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
                FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
                FILE_ID_DESCRIPTOR, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, FileAttributeTagInfo, FileIdType, GetDriveTypeW,
                GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetVolumeInformationW,
                OPEN_EXISTING, OpenFileById, VOLUME_NAME_NONE,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
        core::PCWSTR,
    };

    #[cfg(any(test, feature = "search-perf"))]
    use super::matcher::Needle;
    use super::{Path, PathBuf, layout};
    #[cfg(feature = "search-perf")]
    use super::{
        resident::{Builder, Resident},
        verification::VerifiedName as AuditName,
    };
    use crate::browser::REPARSE_POINT;
    #[cfg(feature = "search-perf")]
    use std::time::Instant;

    const MAX_PATH_UNITS: usize = 32_768;
    const SEPARATOR: u16 = b'\\' as u16;
    #[cfg(test)]
    const USN_V2_HEADER: usize = 60;

    pub(in crate::search) fn is_elevated() -> bool {
        static ELEVATED: LazyLock<bool> = LazyLock::new(|| token_elevation().unwrap_or(false));
        *ELEVATED
    }

    fn token_elevation() -> Option<bool> {
        let mut raw = HANDLE::default();
        // GetCurrentProcess returns a pseudo-handle. The successful call
        // supplies a separate token handle that we own below.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) }.ok()?;
        let token = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let mut elevation = TOKEN_ELEVATION::default();
        let mut written = 0;
        unsafe {
            GetTokenInformation(
                HANDLE(token.as_raw_handle()),
                TokenElevation,
                Some((&raw mut elevation).cast()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut written,
            )
        }
        .ok()?;
        Some(written as usize == size_of::<TOKEN_ELEVATION>() && elevation.TokenIsElevated != 0)
    }

    #[cfg(feature = "search-perf")]
    #[derive(Default)]
    pub(in crate::search) struct AuditInventory {
        pub(in crate::search) complete: bool,
        pub(in crate::search) visited: u64,
        pub(in crate::search) matched: u64,
        pub(in crate::search) unresolved: u64,
        pub(in crate::search) resident: Option<ResidentTiming>,
        pub(in crate::search) namespace: Option<NamespaceTiming>,
        pub(in crate::search) ranges: Option<super::ranges::Timing>,
    }

    #[cfg(feature = "search-perf")]
    #[derive(serde::Serialize)]
    pub(in crate::search) struct ResidentTiming {
        bytes: usize,
        build_ms: f64,
        query_ms: f64,
    }

    #[cfg(feature = "search-perf")]
    #[derive(serde::Serialize)]
    pub(in crate::search) struct NamespaceTiming {
        directories: usize,
        bytes: usize,
        build_ms: f64,
        resolve_ms: f64,
    }

    /// Inventory all matching long names with the process's existing token.
    /// A completed walk is evidence for comparison with a separate live scan.
    #[cfg(feature = "search-perf")]
    pub(super) fn audit_names(
        root: &Path,
        scope_binding: &crate::search::local_directory::MftScope,
        needle: &Needle,
        mode: super::AuditMode,
        stop: impl Fn() -> bool,
        mut visit: impl FnMut(AuditName) -> bool,
    ) -> Result<AuditInventory, String> {
        use super::{AuditMode, namespace, ranges};
        use crate::search::{index_memory_limits, local_directory::mft_scope_binding};

        if !is_elevated() {
            return Err("MFT audit requires an already elevated process".into());
        }
        let mut inventory = AuditInventory::default();
        if stop() {
            return Ok(inventory);
        }
        if mode == AuditMode::Resident {
            let build_started = Instant::now();
            let resident = capture_resident(
                root,
                scope_binding,
                index_memory_limits().candidate_build,
                &stop,
            )
            .ok_or("the resident MFT inventory could not retain all names")?;
            let build_ms = build_started.elapsed().as_secs_f64() * 1_000.0;
            let query_started = Instant::now();
            let mut result =
                query_resident(root, scope_binding, &resident, needle, &[], &stop, visit)
                    .ok_or("the bound MFT scope is unavailable")?;
            result.resident = Some(ResidentTiming {
                bytes: resident.memory(),
                build_ms,
                query_ms: query_started.elapsed().as_secs_f64() * 1_000.0,
            });
            return Ok(result);
        }
        let (drive, scope) =
            split_scope(root).ok_or("MFT audit requires an absolute drive path")?;
        if mft_scope_binding(root).as_ref() != Some(scope_binding) {
            return Err("MFT audit scope or its volume differs between access tokens".into());
        }
        let volume = open_ntfs_volume_at(drive, Some(&scope_binding.volume_device))
            .ok_or("could not open the bound fixed NTFS volume")?;
        let volume_handle = HANDLE(volume.handle.as_raw_handle());
        let mut parent_buffer = vec![0_u16; 512];
        let mut name_buffer = Vec::new();
        let mut resolve =
            |file_ref, parent_ref, attributes, name: &[u8], parent: Option<PathBuf>| {
                if stop() {
                    return false;
                }
                inventory.matched += 1;
                match audit_name(
                    &scope,
                    file_ref,
                    parent_ref,
                    attributes,
                    name,
                    parent,
                    &mut name_buffer,
                ) {
                    Ok(Some(name)) => !stop() && visit(name),
                    Ok(None) => true,
                    Err(()) => {
                        inventory.unresolved += 1;
                        true
                    }
                }
            };
        let mut resolve_live = |file, parent, attrs, name: &[u8]| {
            let path = if parent == 0 {
                None
            } else {
                relative_parent(
                    volume_handle,
                    parent,
                    &mut parent_buffer,
                    FILE_READ_ATTRIBUTES.0,
                )
            };
            resolve(file, parent, attrs, name, path)
        };
        if mode == AuditMode::Namespace {
            let volume_root = volume_root_ref(drive).ok_or("the volume root ID is unavailable")?;
            let build_started = Instant::now();
            let memory = index_memory_limits().candidate_build;
            let match_limit = memory / 4;
            let mut graph = namespace::Builder::new(memory - match_limit);
            let mut matches = Builder::new(match_limit);
            let mut exhausted = false;
            let outcome = layout::scan(&volume.handle, &stop, |record| {
                inventory.visited += 1;
                let accepted = graph.push(&record)
                    && (!needle.matches(record.name_bytes()) || matches.push(record));
                exhausted |= !accepted;
                accepted
            })
            .map_err(|error| error.to_string())?;
            if exhausted {
                return Err(
                    "the MFT directory graph could not retain all required links or matches".into(),
                );
            }
            if outcome != layout::ScanOutcome::Complete || stop() {
                return Ok(inventory);
            }
            let graph = graph.finish();
            let matches = matches.finish();
            let build_ms = build_started.elapsed().as_secs_f64() * 1_000.0;
            let resolve_started = Instant::now();
            inventory.complete = matches.visit(needle, &stop, &mut |file, parent, attrs, name| {
                resolve(
                    file,
                    parent,
                    attrs,
                    name,
                    graph.directory_path(parent, volume_root),
                )
            });
            inventory.namespace = Some(NamespaceTiming {
                directories: graph.len(),
                bytes: graph.memory().saturating_add(matches.memory()),
                build_ms,
                resolve_ms: resolve_started.elapsed().as_secs_f64() * 1_000.0,
            });
        } else if mode == AuditMode::Ranges {
            let pool = crate::search::search_pool(crate::search::PARALLEL_THRESHOLD)
                .ok_or("parallel MFT layout requires more than one search thread")?;
            let Some(audit) = ranges::compare(
                &volume.handle,
                || {
                    open_ntfs_volume_at(drive, Some(&scope_binding.volume_device))
                        .map(|volume| volume.handle)
                },
                pool,
                needle,
                // This mode is a CLI diagnostic. Its runner cancels the
                // process, including the independently opened volume handles.
                || false,
            )?
            else {
                return Ok(inventory);
            };
            inventory.visited = audit.names;
            inventory.complete = !stop()
                && audit.timing.inventory_match
                && audit.matches.into_iter().all(|record| {
                    resolve_live(
                        record.file_ref,
                        record.parent_ref,
                        record.attributes,
                        &record.name,
                    )
                });
            inventory.ranges = Some(audit.timing);
        } else if mode == AuditMode::Parallel {
            let pool = crate::search::search_pool(crate::search::PARALLEL_THRESHOLD)
                .ok_or("parallel MFT layout requires more than one search thread")?;
            let (outcome, visited) = layout::scan_matching_parallel(
                &volume.handle,
                pool,
                &stop,
                |name| needle.matches(name),
                |record| {
                    resolve_live(
                        record.file_ref,
                        record.parent_ref,
                        record.attributes,
                        record.name_bytes(),
                    )
                },
            )
            .map_err(|error| error.to_string())?;
            inventory.complete = outcome == layout::ScanOutcome::Complete;
            inventory.visited = visited;
        } else {
            let outcome = layout::scan(&volume.handle, &stop, |record| {
                inventory.visited += 1;
                !needle.matches(record.name_bytes())
                    || resolve_live(
                        record.file_ref,
                        record.parent_ref,
                        record.attributes,
                        record.name_bytes(),
                    )
            })
            .map_err(|error| error.to_string())?;
            inventory.complete = outcome == layout::ScanOutcome::Complete;
        }
        if inventory.complete && mft_scope_binding(root).as_ref() != Some(scope_binding) {
            return Err("MFT audit scope changed during enumeration".into());
        }
        Ok(inventory)
    }

    #[cfg(feature = "search-perf")]
    fn audit_name(
        scope: &Path,
        file_ref: u64,
        parent_ref: u64,
        attributes: u32,
        name: &[u8],
        parent: Option<PathBuf>,
        buffer: &mut Vec<u16>,
    ) -> Result<Option<AuditName>, ()> {
        let parent = parent.ok_or(())?;
        let Ok(parent) = parent.strip_prefix(scope) else {
            return Ok(None);
        };
        let units = || wide_units(name);
        if file_ref == 0 || !ordinary_name(units()) {
            return Err(());
        }
        buffer.clear();
        buffer.extend(units());
        Ok(Some(AuditName {
            relative: parent.join(OsString::from_wide(buffer)),
            file_ref,
            parent_ref,
            attributes,
        }))
    }

    #[cfg(feature = "search-perf")]
    pub(super) fn capture_resident(
        root: &Path,
        scope: &crate::search::local_directory::MftScope,
        limit: usize,
        stop: &dyn Fn() -> bool,
    ) -> Option<Resident> {
        use crate::search::local_directory::mft_scope_binding;

        if limit == 0 || stop() || !is_elevated() || mft_scope_binding(root).as_ref() != Some(scope)
        {
            return None;
        }
        let (drive, relative) = split_scope(root)?;
        let volume = open_ntfs_volume_at(drive, Some(&scope.volume_device))?;
        let mut builder = Builder::new(limit);
        let outcome = layout::scan(&volume.handle, stop, |record| builder.push(record)).ok()?;
        if outcome != layout::ScanOutcome::Complete || stop() {
            return None;
        }
        let mut resident = builder.finish();
        let root_id = if relative.as_os_str().is_empty() {
            Some(scope.identity.1)
        } else {
            volume_root_ref(drive)
        };
        if let Some(root_id) = root_id {
            resident.index_directories(root_id, limit, stop);
        }
        resident.index_names(limit, stop);
        (!resident.is_empty()
            && resident.memory() <= limit
            && !stop()
            && mft_scope_binding(root).as_ref() == Some(scope))
        .then_some(resident)
    }

    #[cfg(feature = "search-perf")]
    pub(super) fn query_resident(
        root: &Path,
        scope: &crate::search::local_directory::MftScope,
        resident: &Resident,
        needle: &Needle,
        replayed_parents: &[u64],
        stop: &dyn Fn() -> bool,
        mut visit: impl FnMut(AuditName) -> bool,
    ) -> Option<AuditInventory> {
        use crate::search::local_directory::mft_scope_binding;

        if stop() || mft_scope_binding(root).as_ref() != Some(scope) {
            return None;
        }
        let (drive, relative) = split_scope(root)?;
        let volume = std::cell::OnceCell::new();
        let mut parent_buffer = Vec::new();
        let mut name_buffer = Vec::new();
        let mut inventory = AuditInventory {
            visited: resident.len() as u64,
            ..Default::default()
        };
        inventory.complete = resident.visit(needle, stop, &mut |file, parent, attributes, name| {
            if replayed_parents.binary_search(&parent).is_ok() {
                return true;
            }
            inventory.matched += 1;
            let path = resident.directory_path(parent).or_else(|| {
                if parent == 0 || stop() {
                    return None;
                }
                let volume = volume
                    .get_or_init(|| open_ntfs_volume_at(drive, Some(&scope.volume_device)))
                    .as_ref()?;
                if parent_buffer.is_empty() {
                    parent_buffer.resize(512, 0);
                }
                relative_parent(
                    HANDLE(volume.handle.as_raw_handle()),
                    parent,
                    &mut parent_buffer,
                    FILE_READ_ATTRIBUTES.0,
                )
            });
            match audit_name(
                &relative,
                file,
                parent,
                attributes,
                name,
                path,
                &mut name_buffer,
            ) {
                Ok(Some(name)) => !stop() && visit(name),
                Ok(None) => true,
                Err(()) => {
                    inventory.unresolved += 1;
                    true
                }
            }
        });
        (!stop() && mft_scope_binding(root).as_ref() == Some(scope)).then_some(inventory)
    }

    #[cfg(feature = "search-perf")]
    fn volume_root_ref(drive: u8) -> Option<u64> {
        let path = PathBuf::from(format!("{}:\\", char::from(drive.to_ascii_uppercase())));
        crate::search::local_directory::mft_scope_identity(&path).map(|(_, file)| file)
    }

    #[cfg(feature = "search-perf")]
    pub(super) fn replay_paths(
        root: &Path,
        scope: &crate::search::local_directory::MftScope,
        resident: &Resident,
        parents: &[u64],
        stop: &dyn Fn() -> bool,
    ) -> Option<Vec<(u64, PathBuf)>> {
        let (drive, relative) = split_scope(root)?;
        if !relative.as_os_str().is_empty() {
            return None;
        }
        let volume = std::cell::OnceCell::new();
        let mut buffer = vec![0_u16; 512];
        parents
            .iter()
            .map(|&parent| {
                if stop() || parent == 0 {
                    return None;
                }
                let relative = resident.directory_path(parent).or_else(|| {
                    let volume = volume
                        .get_or_init(|| open_ntfs_volume_at(drive, Some(&scope.volume_device)))
                        .as_ref()?;
                    relative_parent(
                        HANDLE(volume.handle.as_raw_handle()),
                        parent,
                        &mut buffer,
                        FILE_READ_ATTRIBUTES.0,
                    )
                })?;
                Some((parent, relative))
            })
            .collect()
    }

    fn split_scope(root: &Path) -> Option<(u8, PathBuf)> {
        let mut components = root.components();
        let Component::Prefix(prefix) = components.next()? else {
            return None;
        };
        let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
            return None;
        };
        if components.next() != Some(Component::RootDir) {
            return None;
        }
        let mut relative = PathBuf::new();
        for component in components {
            let Component::Normal(name) = component else {
                return None;
            };
            if !ordinary_name(name.encode_wide()) {
                return None;
            }
            relative.push(name);
        }
        Some((drive, relative))
    }

    struct Volume {
        handle: OwnedHandle,
    }

    pub(super) struct IndexedVolume {
        volume: Volume,
        scope_path: PathBuf,
        scope_reference: u64,
    }

    impl IndexedVolume {
        pub(super) fn open(
            root: &Path,
            scope: &crate::search::local_directory::MftScope,
        ) -> Option<Self> {
            let (drive, scope_path) = split_scope(root)?;
            if crate::search::local_directory::mft_scope_binding(root).as_ref() != Some(scope) {
                return None;
            }
            Some(Self {
                volume: open_ntfs_volume_at(drive, Some(&scope.volume_device))?,
                scope_path,
                scope_reference: scope.identity.1,
            })
        }

        pub(super) fn scan(
            &self,
            ranges: &[(u64, u64)],
            stop: &dyn Fn() -> bool,
            visit: impl FnMut(layout::LayoutName<'_>) -> bool,
        ) -> bool {
            use windows::Win32::System::Ioctl::FILE_REFERENCE_RANGE;

            let result = if ranges.is_empty() {
                layout::scan(&self.volume.handle, stop, visit)
            } else {
                let ranges = ranges
                    .iter()
                    .map(|&(first, last)| FILE_REFERENCE_RANGE {
                        StartingFileReferenceNumber: first,
                        EndingFileReferenceNumber: last,
                    })
                    .collect::<Vec<_>>();
                layout::scan_ranges(&self.volume.handle, &ranges, stop, visit)
            };
            matches!(result, Ok(layout::ScanOutcome::Complete))
        }

        pub(super) fn relative_name(
            &self,
            record: &layout::LayoutName<'_>,
            scratch: &mut Vec<u16>,
        ) -> Option<Option<PathBuf>> {
            let units = || wide_units(record.name_bytes());
            if !ordinary_name(units()) {
                return Some(None);
            }
            let mut path = PathBuf::new();
            if record.parent_ref != self.scope_reference {
                let Some(parent) = checked_relative_parent(
                    HANDLE(self.volume.handle.as_raw_handle()),
                    record.parent_ref,
                    scratch,
                    FILE_READ_ATTRIBUTES.0,
                )?
                else {
                    return Some(None);
                };
                let Ok(parent) = parent.strip_prefix(&self.scope_path) else {
                    return Some(None);
                };
                path.push(parent);
            }
            scratch.clear();
            scratch.extend(units());
            path.push(OsString::from_wide(scratch));
            Some(Some(path))
        }
    }

    pub(super) fn supports_scope(root: &Path) -> bool {
        split_scope(root).is_some_and(|(drive, _)| volume_serial(drive).is_some())
    }

    fn volume_serial(drive: u8) -> Option<u32> {
        let drive = u16::from(drive);
        let base = [drive, b':' as u16, SEPARATOR, 0];
        if unsafe { GetDriveTypeW(PCWSTR(base.as_ptr())) } != 3 {
            return None;
        }
        let mut file_system = [0_u16; 16];
        let mut serial = 0_u32;
        // Both buffers remain valid throughout this synchronous query.
        unsafe {
            GetVolumeInformationW(
                PCWSTR(base.as_ptr()),
                None,
                Some(&mut serial),
                None,
                None,
                Some(&mut file_system),
            )
        }
        .ok()?;
        (file_system[..5] == [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0])
            .then_some(serial)
    }

    fn open_ntfs_volume_at(drive: u8, device: Option<&[u16]>) -> Option<Volume> {
        volume_serial(drive)?;
        let drive = u16::from(drive);
        let path = [
            SEPARATOR,
            SEPARATOR,
            b'.' as u16,
            SEPARATOR,
            drive,
            b':' as u16,
            0,
        ];
        let path = device.unwrap_or(&path);
        // This volume handle requests read access only. Enumeration runs
        // under the elevated helper; path verification uses the GUI token.
        let volume = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .ok()?;
        Some(Volume {
            handle: unsafe { OwnedHandle::from_raw_handle(volume.0) },
        })
    }

    #[cfg(feature = "search-perf")]
    fn relative_parent(
        volume: HANDLE,
        parent: u64,
        buffer: &mut Vec<u16>,
        access: u32,
    ) -> Option<PathBuf> {
        checked_relative_parent(volume, parent, buffer, access).flatten()
    }

    /// None is an I/O failure. Some(None) is a confirmed non-traversable name.
    fn checked_relative_parent(
        volume: HANDLE,
        parent: u64,
        buffer: &mut Vec<u16>,
        access: u32,
    ) -> Option<Option<PathBuf>> {
        let mut id = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            ..Default::default()
        };
        id.Anonymous.FileId = parent as i64;
        // Open the referenced object directly, without following a final
        // reparse point, and check that same handle before asking for its name.
        let handle = unsafe {
            OpenFileById(
                volume,
                &id,
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            )
        }
        .ok()?;
        let owner = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        let handle = HANDLE(owner.as_raw_handle());
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                (&raw mut tag).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        }
        .ok()?;
        if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0
            || tag.FileAttributes & REPARSE_POINT != 0
        {
            return Some(None);
        }
        for _ in 0..2 {
            let length =
                unsafe { GetFinalPathNameByHandleW(handle, buffer, VOLUME_NAME_NONE) } as usize;
            if length == 0 || length > MAX_PATH_UNITS {
                return None;
            }
            if length < buffer.len() {
                return Some(volume_relative_path(&buffer[..length]));
            }
            let needed = length.max(buffer.len() + 1);
            if needed > MAX_PATH_UNITS {
                return None;
            }
            buffer.resize(needed, 0);
        }
        None
    }

    fn volume_relative_path(name: &[u16]) -> Option<PathBuf> {
        let relative = name.strip_prefix(&[SEPARATOR])?;
        if relative.is_empty() {
            return Some(PathBuf::new());
        }
        relative
            .split(|&unit| unit == SEPARATOR)
            .all(|part| ordinary_name(part.iter().copied()))
            .then(|| PathBuf::from(OsString::from_wide(relative)))
    }

    fn ordinary_name(mut units: impl Iterator<Item = u16> + Clone) -> bool {
        let Some(first) = units.next() else {
            return false;
        };
        if first == b'.' as u16
            && matches!(
                (units.clone().next(), units.clone().nth(1)),
                (None, None) | (Some(46), None)
            )
        {
            return false;
        }
        std::iter::once(first)
            .chain(units)
            .all(|unit| !matches!(unit, 0 | 47 | 58 | 92))
    }

    #[cfg(test)]
    struct Record<'a> {
        parent: u64,
        name: &'a [u8],
    }

    #[cfg(test)]
    impl<'a> Record<'a> {
        fn parse(bytes: &'a [u8]) -> Option<(Self, &'a [u8])> {
            let length = u32::from_le_bytes(field(bytes, 0)?) as usize;
            if length < USN_V2_HEADER || !length.is_multiple_of(8) {
                return None;
            }
            let (record, remaining) = bytes.split_at_checked(length)?;
            if u16::from_le_bytes(field(record, 4)?) != 2 {
                return None;
            }
            let name_bytes = usize::from(u16::from_le_bytes(field(record, 56)?));
            let start = usize::from(u16::from_le_bytes(field(record, 58)?));
            if start < USN_V2_HEADER || !start.is_multiple_of(2) || !name_bytes.is_multiple_of(2) {
                return None;
            }
            let name = record.get(start..start.checked_add(name_bytes)?)?;
            let parent = u64::from_le_bytes(field(record, 16)?);
            Some((Self { parent, name }, remaining))
        }
    }

    fn wide_units(bytes: &[u8]) -> impl Iterator<Item = u16> + Clone + '_ {
        bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
    }

    #[cfg(test)]
    fn field<const N: usize>(bytes: &[u8], offset: usize) -> Option<[u8; N]> {
        bytes.get(offset..offset.checked_add(N)?)?.try_into().ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn usn_record(name: &[u16]) -> Vec<u8> {
            let bytes = (USN_V2_HEADER + name.len() * 2).next_multiple_of(8);
            let mut record = vec![0; bytes];
            record[..4].copy_from_slice(&(bytes as u32).to_le_bytes());
            record[4..6].copy_from_slice(&2_u16.to_le_bytes());
            record[16..24].copy_from_slice(&42_u64.to_le_bytes());
            record[56..58].copy_from_slice(&((name.len() * 2) as u16).to_le_bytes());
            record[58..60].copy_from_slice(&(USN_V2_HEADER as u16).to_le_bytes());
            for (offset, unit) in name.iter().enumerate() {
                let start = USN_V2_HEADER + offset * 2;
                record[start..start + 2].copy_from_slice(&unit.to_le_bytes());
            }
            record
        }

        #[test]
        fn mft_decoder_checks_record_and_name_bounds() {
            let mut bytes = usn_record(&[0xd800, b'x' as u16]);
            let (record, remaining) = Record::parse(&bytes).unwrap();
            assert!(remaining.is_empty());
            assert_eq!(record.parent, 42);
            assert!(wide_units(record.name).eq([0xd800, b'x' as u16]));
            assert!(Record::parse(&bytes[..bytes.len() - 1]).is_none());

            bytes[56..58].copy_from_slice(&3_u16.to_le_bytes());
            assert!(Record::parse(&bytes).is_none());
            bytes[56..58].copy_from_slice(&16_u16.to_le_bytes());
            assert!(Record::parse(&bytes).is_none());
            bytes[56..58].copy_from_slice(&4_u16.to_le_bytes());
            bytes[58..60].copy_from_slice(&58_u16.to_le_bytes());
            assert!(Record::parse(&bytes).is_none());
            bytes[58..60].copy_from_slice(&60_u16.to_le_bytes());
            bytes[4..6].copy_from_slice(&3_u16.to_le_bytes());
            assert!(Record::parse(&bytes).is_none());
        }

        #[test]
        fn mft_volume_paths_require_ordinary_components() {
            for invalid in [
                "",
                r"foo",
                r"\\absolute",
                r"\a\..\b",
                r"\a\.\b",
                r"\a\\b",
                r"\d:x",
            ] {
                assert!(
                    volume_relative_path(&invalid.encode_utf16().collect::<Vec<_>>()).is_none()
                );
            }
            for invalid in ["", ".", "..", r"a\b", "n\0x"] {
                let bytes = usn_record(&invalid.encode_utf16().collect::<Vec<_>>());
                let (record, _) = Record::parse(&bytes).unwrap();
                assert!(!ordinary_name(wide_units(record.name)));
            }
            assert_eq!(volume_relative_path(&[SEPARATOR]), Some(PathBuf::new()));
            assert_eq!(
                volume_relative_path(&r"\資料\2026".encode_utf16().collect::<Vec<_>>()),
                Some(PathBuf::from(r"資料\2026")),
            );
        }

        #[test]
        fn mft_basename_prefilter_handles_overlap_and_case_folding() {
            let name = usn_record(&"AAaAbA-İ-報告.txt".encode_utf16().collect::<Vec<_>>());
            let (record, _) = Record::parse(&name).unwrap();
            assert!(Needle::new("aaaba", true).matches(record.name));
            assert!(!Needle::new("aaaba", false).matches(record.name));
            assert!(Needle::new("i\u{307}", true).matches(record.name));
            assert!(Needle::new("報告", false).matches(record.name));
            assert!(!Needle::new("報告.csv", true).matches(record.name));
        }
    }
}

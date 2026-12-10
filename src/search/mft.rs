//! NTFS volume enumeration supplies preview candidates only. The caller checks
//! each returned path against the current tree before displaying it.

use std::{
    ffi::OsString,
    iter::Peekable,
    path::{Path, PathBuf},
};

use crate::browser::ListingOptions;

#[cfg(all(windows, feature = "search-perf"))]
use std::{
    os::windows::io::OwnedHandle,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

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
mod layout;
#[cfg(windows)]
mod matcher;
#[cfg(windows)]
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
#[cfg(windows)]
mod resident;
#[cfg(windows)]
mod verification;
#[cfg(windows)]
mod warm;

#[cfg(windows)]
pub(super) use broker::{available, request_access};

#[cfg(windows)]
pub(super) use indexed::{indexed_exact, indexed_path, prepare_indexed};

#[cfg(not(windows))]
pub(super) fn indexed_exact(
    _: &Path,
    _: ListingOptions,
    _: &str,
    _: bool,
    _: Instant,
    _: &dyn Fn() -> bool,
) -> Option<Vec<crate::browser::Entry>> {
    None
}

#[cfg(not(windows))]
pub(super) use indexed_exact as indexed_path;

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
        native::clear_resident();
        indexed::clear();
    }
    #[cfg(all(windows, feature = "search-perf"))]
    {
        let mut current = EXPERIMENT_PREPARATION.lock().unwrap();
        if let Some(preparation) = current.take() {
            preparation.cancelled.store(true, Ordering::Release);
        }
        exact::clear_prepared();
    }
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

#[cfg(not(windows))]
pub(super) fn is_elevated() -> bool {
    false
}

#[cfg(not(windows))]
pub(super) fn candidates(
    _: &Path,
    _: ListingOptions,
    _: &str,
    _: bool,
    _: impl Fn() -> bool,
    _: impl FnMut(PathBuf, Option<(u64, u64)>) -> bool,
) -> bool {
    false
}

#[cfg(windows)]
pub(super) use native::is_elevated;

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
const PREPARE_RETRY_DELAY: Duration = Duration::from_secs(1);
#[cfg(all(windows, feature = "search-perf"))]
const PREPARED_LIFETIME: Duration = Duration::from_secs(30);

#[cfg(all(windows, feature = "search-perf"))]
#[derive(Debug)]
enum PreparationOutcome {
    Ready,
    Unavailable { retry_at: Instant },
}

#[cfg(all(windows, feature = "search-perf"))]
struct ExperimentPreparation {
    root: PathBuf,
    started: Instant,
    cancelled: AtomicBool,
    outcome: OnceLock<PreparationOutcome>,
}

#[cfg(all(windows, feature = "search-perf"))]
impl ExperimentPreparation {
    fn new(root: PathBuf, started: Instant) -> Self {
        Self {
            root,
            started,
            cancelled: AtomicBool::new(false),
            outcome: OnceLock::new(),
        }
    }

    fn fresh(&self, now: Instant) -> bool {
        // Use the start rather than the arrival of the helper's reply to bound
        // how long the frontend assumes the captured data might be valid.
        now.saturating_duration_since(self.started) < PREPARED_LIFETIME
    }

    fn ready(&self, root: &Path, now: Instant) -> bool {
        self.root == root
            && !self.cancelled.load(Ordering::Acquire)
            && self.fresh(now)
            && matches!(self.outcome.get(), Some(PreparationOutcome::Ready))
    }

    fn coalesces(&self, root: &Path, now: Instant) -> bool {
        self.root == root
            && !self.cancelled.load(Ordering::Acquire)
            && match self.outcome.get() {
                None => true,
                Some(PreparationOutcome::Ready) => self.fresh(now),
                Some(PreparationOutcome::Unavailable { retry_at }) => now < *retry_at,
            }
    }

    fn finish(self: &Arc<Self>, ready: bool, elapsed: Duration) {
        let current = EXPERIMENT_PREPARATION.lock().unwrap();
        if !super::mft_preview_enabled()
            || !current
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, self))
        {
            return;
        }
        let now = Instant::now();
        let (outcome, label) = if ready && self.fresh(now) {
            (PreparationOutcome::Ready, "ready")
        } else {
            (
                PreparationOutcome::Unavailable {
                    retry_at: now + PREPARE_RETRY_DELAY,
                },
                "unavailable",
            )
        };
        if self.outcome.set(outcome).is_ok() {
            eprintln!(
                "altove_perf search_mft_prepare {label} {:.3}",
                elapsed.as_secs_f64() * 1_000.0
            );
        }
    }
}

#[cfg(all(test, windows, feature = "search-perf"))]
mod preparation_tests {
    use super::*;

    #[test]
    fn preparation_coalesces_same_root_until_ready_expires() {
        let root = Path::new(r"C:\work");
        let started = Instant::now();
        let preparation = ExperimentPreparation::new(root.into(), started);
        assert!(preparation.coalesces(root, started));
        assert!(!preparation.ready(root, started));
        assert!(!preparation.coalesces(Path::new(r"C:\other"), started));

        preparation.outcome.set(PreparationOutcome::Ready).unwrap();
        let expiry = started + PREPARED_LIFETIME;
        assert!(preparation.ready(root, expiry - Duration::from_nanos(1)));
        assert!(preparation.coalesces(root, expiry - Duration::from_nanos(1)));
        assert!(!preparation.ready(root, expiry));
        assert!(!preparation.coalesces(root, expiry));
    }

    #[test]
    fn preparation_retries_failure_at_backoff_boundary() {
        let root = Path::new(r"C:\work");
        let started = Instant::now();
        let preparation = ExperimentPreparation::new(root.into(), started);
        let retry_at = started + Duration::from_secs(10) + PREPARE_RETRY_DELAY;
        preparation
            .outcome
            .set(PreparationOutcome::Unavailable { retry_at })
            .unwrap();
        let before = retry_at - Duration::from_nanos(1);
        assert!(preparation.coalesces(root, before));
        assert!(!preparation.ready(root, before));
        assert!(!preparation.coalesces(root, retry_at));
        preparation.cancelled.store(true, Ordering::Release);
        assert!(!preparation.coalesces(root, before));
    }
}

#[cfg(all(windows, feature = "search-perf"))]
static EXPERIMENT_PREPARATION: Mutex<Option<Arc<ExperimentPreparation>>> = Mutex::new(None);

#[cfg(all(windows, feature = "search-perf"))]
fn direct_experiment_token() -> Option<&'static OwnedHandle> {
    static TOKEN: LazyLock<Option<OwnedHandle>> = LazyLock::new(|| broker::audit_token().ok());
    TOKEN.as_ref()
}

#[cfg(all(windows, feature = "search-perf"))]
pub(super) fn prepare_experimental(root: PathBuf, options: ListingOptions) {
    let preparation = {
        let mut current = EXPERIMENT_PREPARATION.lock().unwrap();
        if !super::mft_preview_enabled() {
            return;
        }
        let now = Instant::now();
        if current
            .as_ref()
            .is_some_and(|previous| previous.coalesces(&root, now))
        {
            return;
        }
        if let Some(previous) = current.take() {
            previous.cancelled.store(true, Ordering::Release);
        }
        let preparation = Arc::new(ExperimentPreparation::new(root, now));
        *current = Some(Arc::clone(&preparation));
        preparation
    };
    if !available() {
        preparation.finish(false, Duration::ZERO);
        return;
    }
    let pending = Arc::clone(&preparation);
    let worker = std::thread::Builder::new()
        .name("altove-mft-exact-prepare".into())
        .spawn(move || {
            let started = Instant::now();
            let stop =
                || pending.cancelled.load(Ordering::Acquire) || !pending.fresh(Instant::now());
            let ready = if native::is_elevated() {
                let budget =
                    broker::resident_budget_bytes(crate::search::mft_resident_budget_mib())
                        .unwrap_or(0);
                direct_experiment_token()
                    .is_some_and(|token| exact::prepare(&pending.root, budget, &stop, token))
            } else {
                broker::prepare_exact(&pending.root, options, stop)
            } && !stop();
            pending.finish(ready, started.elapsed());
        });
    if worker.is_err() {
        preparation.finish(false, Duration::ZERO);
    }
}

#[cfg(all(windows, feature = "search-perf"))]
pub(super) fn experimental_exact(
    root: &Path,
    options: ListingOptions,
    term: &str,
    ignore_case: bool,
    prepared: bool,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
) -> Option<Vec<crate::browser::Entry>> {
    use super::{local_directory::mft_scope_binding, preview_index::verify_mft_identified};

    if prepared {
        let ready = EXPERIMENT_PREPARATION
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|preparation| preparation.ready(root, Instant::now()));
        if !ready {
            if !stop() && available() {
                prepare_experimental(root.to_path_buf(), options);
            }
            return None;
        }
    }

    let read_entries = |matches: Vec<exact::ExactMatch>, root_identity| {
        if matches.len() > super::RESULT_LIMIT
            || stop()
            || mft_scope_binding(root)? != root_identity
        {
            return None;
        }
        let entries = matches
            .iter()
            .map(|hit| {
                verify_mft_identified(
                    root,
                    &hit.relative,
                    options,
                    &stop,
                    Some((hit.parent_ref, hit.file_ref)),
                )
            })
            .collect::<Option<Vec<_>>>()?;
        (!stop() && mft_scope_binding(root) == Some(root_identity)).then_some(entries)
    };
    if native::is_elevated() {
        // Reuse the same linked token that opened the prepared scope's watch.
        let token = direct_experiment_token()?;
        let root_identity = broker::with_audit_token(token, || mft_scope_binding(root)).ok()??;
        let relative = if prepared {
            exact::complete_prepared(root, options, term, ignore_case, stop, token)
        } else {
            exact::complete(root, options, term, ignore_case, stop, token)
        }?;
        broker::with_audit_token(token, || read_entries(relative, root_identity)).ok()?
    } else {
        let root_identity = mft_scope_binding(root)?;
        let relative = if prepared {
            broker::prepared_exact_candidate(root, options, term, ignore_case, deadline, stop)
        } else {
            broker::exact_candidate(root, options, term, ignore_case, deadline, stop)
        }?;
        read_entries(relative, root_identity)
    }
}

#[cfg(windows)]
pub(super) fn candidates(
    root: &Path,
    options: ListingOptions,
    literal: &str,
    ignore_case: bool,
    stop: impl Fn() -> bool,
    mut visit: impl FnMut(PathBuf, Option<(u64, u64)>) -> bool,
) -> bool {
    use super::local_directory::mft_scope_identity;

    let Some(scope_identity) = mft_scope_identity(root) else {
        return true;
    };
    let available = if native::is_elevated() {
        let budget =
            broker::resident_budget_bytes(crate::search::mft_resident_budget_mib()).unwrap_or(0);
        native::candidates(root, options, literal, ignore_case, budget, stop, visit);
        true
    } else {
        // The broker has already checked any supplied identities under this
        // process's token before transmitting the path.
        broker::candidates(root, options, literal, ignore_case, stop, |relative| {
            visit(relative, None)
        })
    };
    #[cfg(feature = "search-perf")]
    if super::search_performance_trace() {
        let scope = match mft_scope_identity(root) {
            Some(after) if after == scope_identity => "same",
            Some(_) => "changed",
            None => "unavailable",
        };
        eprintln!("altove_perf search_mft_scope {scope}");
    }
    #[cfg(not(feature = "search-perf"))]
    let _ = scope_identity;
    available
}

#[cfg(windows)]
mod native {
    use std::{
        cell::Cell,
        ffi::OsString,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::{Component, Prefix},
        sync::LazyLock,
        time::{Duration, Instant},
    };

    use windows::{
        Win32::{
            Foundation::{GENERIC_READ, HANDLE},
            Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
                FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
                FILE_ID_DESCRIPTOR, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
                FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo, FileIdType,
                GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetVolumeInformationW,
                OPEN_EXISTING, OpenFileById, VOLUME_NAME_NONE,
            },
            System::{
                IO::DeviceIoControl,
                Ioctl::{FSCTL_ENUM_USN_DATA, MFT_ENUM_DATA_V0},
                Threading::{GetCurrentProcess, OpenProcessToken},
            },
        },
        core::PCWSTR,
    };

    #[cfg(feature = "search-perf")]
    use super::verification::VerifiedName as AuditName;
    use super::{
        ListingOptions, Path, PathBuf, layout,
        matcher::Needle,
        resident::{Builder, Resident},
        warm::WarmCache,
    };
    use crate::browser::REPARSE_POINT;

    const BATCH_BYTES: usize = 1024 * 1024;
    const MAX_PATH_UNITS: usize = 32_768;
    const MAX_PARENT_LOOKUPS: usize = 256;
    const WARM_PARENT_LOOKUPS: usize = 8;
    const WARM_PREVIEW_TIME: Duration = Duration::from_millis(30);
    const USN_V2_HEADER: usize = 60;
    const SEPARATOR: u16 = b'\\' as u16;
    static RESIDENT: WarmCache = WarmCache::new();

    pub(super) fn clear_resident() {
        RESIDENT.clear();
    }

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
        let volume = open_ntfs_volume_at(root, drive, Some(&scope_binding.volume_device))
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
                    open_ntfs_volume_at(root, drive, Some(&scope_binding.volume_device))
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
        let volume = open_ntfs_volume_at(root, drive, Some(&scope.volume_device))?;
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
                    .get_or_init(|| open_ntfs_volume_at(root, drive, Some(&scope.volume_device)))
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
                        .get_or_init(|| {
                            open_ntfs_volume_at(root, drive, Some(&scope.volume_device))
                        })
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

    pub(in crate::search) fn candidates(
        root: &Path,
        options: ListingOptions,
        literal: &str,
        ignore_case: bool,
        resident_budget: usize,
        stop: impl Fn() -> bool,
        mut visit: impl FnMut(PathBuf, Option<(u64, u64)>) -> bool,
    ) {
        if literal.is_empty() || stop() || !is_elevated() {
            return;
        }
        let Some((drive, relative_scope)) = split_scope(root) else {
            return;
        };
        let Some(volume) = open_ntfs_volume(root, drive) else {
            return;
        };
        let volume_handle = HANDLE(volume.handle.as_raw_handle());
        let (resident, ticket) = RESIDENT.get(volume.key, resident_budget);
        let needle = Needle::new(literal, ignore_case);
        let mut parent_name = vec![0_u16; 512];
        let mut name = Vec::new();
        let lookups = Cell::new(0);
        let declined = Cell::new(false);
        #[cfg(feature = "search-perf")]
        let unresolved = Cell::new(0_u64);
        let mut resolve =
            |parent_ref, bytes: &[u8], file_ref: Option<u64>, cached_parent: Option<PathBuf>| {
                let units = || wide_units(bytes);
                if parent_ref == 0 || file_ref == Some(0) || !ordinary_name(units()) {
                    #[cfg(feature = "search-perf")]
                    unresolved.set(unresolved.get() + 1);
                    return true;
                }
                if lookups.get() >= MAX_PARENT_LOOKUPS || stop() {
                    return false;
                }
                lookups.set(lookups.get() + 1);
                let Some(parent) = cached_parent.or_else(|| {
                    relative_parent(
                        volume_handle,
                        parent_ref,
                        &mut parent_name,
                        FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0,
                    )
                }) else {
                    #[cfg(feature = "search-perf")]
                    unresolved.set(unresolved.get() + 1);
                    return true;
                };
                let Ok(parent) = parent.strip_prefix(&relative_scope) else {
                    return true;
                };
                name.clear();
                name.extend(units());
                let relative = parent.join(OsString::from_wide(&name));
                if stop() {
                    return false;
                }
                let more = visit(relative, file_ref.map(|file| (parent_ref, file)));
                declined.set(!more);
                more
            };

        if let Some(resident) = resident {
            let started = Instant::now();
            let stop_resident = || {
                stop()
                    || lookups.get() >= WARM_PARENT_LOOKUPS
                    || started.elapsed() >= WARM_PREVIEW_TIME
            };
            resident.visit(
                &needle,
                &stop_resident,
                &mut |file, parent, attributes, name| {
                    !options.is_visible_attributes(attributes)
                        || resolve(parent, name, Some(file), resident.directory_path(parent))
                },
            );
            #[cfg(feature = "search-perf")]
            if crate::search::search_performance_trace() {
                let elapsed = started.elapsed().as_secs_f64() * 1_000.0;
                eprintln!(
                    "altove_perf search_mft_resident_query {:.3} {}",
                    elapsed,
                    lookups.get()
                );
            }
            // The names could have changed during or after the cached walk.
            // Only a live-confirmed hit can end the provisional search early.
            if declined.get() || stop() {
                return;
            }
            lookups.set(0);
        }

        #[cfg(feature = "search-perf")]
        let started = crate::search::search_performance_trace().then(std::time::Instant::now);
        #[cfg(feature = "search-perf")]
        let before = started.and_then(|_| crate::search::journal::position(root));
        #[cfg(feature = "search-perf")]
        let mut visited = 0_u64;
        let layout = layout::scan(&volume.handle, &stop, |name| {
            #[cfg(feature = "search-perf")]
            if started.is_some() {
                visited += 1;
            }
            !options.is_visible_attributes(name.attributes)
                || !needle.matches(name.name_bytes())
                || resolve(
                    name.parent_ref,
                    name.name_bytes(),
                    Some(name.file_ref),
                    None,
                )
        });
        #[cfg(feature = "search-perf")]
        if let Some(started) = started {
            use crate::search::journal::{self, NameStability};

            let elapsed = started.elapsed().as_secs_f64() * 1_000.0;
            let after = journal::position(root);
            let positions = match (before, after) {
                (Some(before), Some(after)) if before == after => "journal_same",
                (Some(_), Some(_)) => "journal_changed",
                _ => "journal_unavailable",
            };
            let status = match &layout {
                Ok(layout::ScanOutcome::Complete) => "eof",
                Ok(layout::ScanOutcome::Stopped) => "stopped",
                Err(_) => "error",
            };
            eprintln!("altove_perf search_mft_layout {status} {elapsed:.3} {visited} {positions}");
            if matches!(&layout, Ok(layout::ScanOutcome::Complete)) {
                let checking = std::time::Instant::now();
                let stability = before
                    .zip(after)
                    .map_or(NameStability::Unavailable, |(before, after)| {
                        journal::name_stability(root, before, after, &stop)
                    });
                let stability = match stability {
                    NameStability::Stable => "stable",
                    NameStability::Changed => "changed",
                    NameStability::Unavailable => "unavailable",
                };
                eprintln!(
                    "altove_perf search_mft_name_stability {stability} {:.3} {}",
                    checking.elapsed().as_secs_f64() * 1_000.0,
                    unresolved.get(),
                );
            }
        }
        if layout.is_err() && !stop() {
            usn_candidates(volume_handle, &stop, |parent, bytes| {
                !needle.matches(bytes) || resolve(parent, bytes, None, None)
            });
        }
        if let Some(ticket) = ticket {
            let root = root.to_owned();
            RESIDENT.prepare(ticket, move |cancelled| {
                build_resident(&root, drive, volume.key, resident_budget, cancelled)
            });
        }
    }

    fn build_resident(
        root: &Path,
        drive: u8,
        key: u64,
        limit: usize,
        stop: &dyn Fn() -> bool,
    ) -> Option<Resident> {
        if stop() {
            return None;
        }
        #[cfg(feature = "search-perf")]
        let started = crate::search::search_performance_trace().then(Instant::now);
        let volume = open_ntfs_volume(root, drive).filter(|volume| volume.key == key)?;
        let mut builder = Builder::new(limit);
        let outcome =
            layout::scan_background(&volume.handle, stop, |record| builder.push(record)).ok()?;
        if outcome != layout::ScanOutcome::Complete || stop() {
            return None;
        }
        let mut resident = builder.finish();
        if let Some(volume_root) = volume_root_ref(drive) {
            resident.index_directories(volume_root, limit, stop);
        }
        if stop() {
            return None;
        }
        #[cfg(feature = "search-perf")]
        if let Some(started) = started {
            let elapsed = started.elapsed().as_secs_f64() * 1_000.0;
            eprintln!(
                "altove_perf search_mft_resident_built {:.3} {} {}",
                elapsed,
                resident.len(),
                resident.memory(),
            );
        }
        (!resident.is_empty()).then_some(resident)
    }

    fn usn_candidates(
        volume: HANDLE,
        stop: impl Fn() -> bool,
        mut resolve: impl FnMut(u64, &[u8]) -> bool,
    ) {
        let mut output = vec![0_u64; BATCH_BYTES / size_of::<u64>()];
        let mut cursor = 0;
        while !stop() {
            let Some(batch) = read_batch(volume, cursor, &mut output) else {
                return;
            };
            let Some((next, mut records)) = batch.split_first_chunk::<8>() else {
                return;
            };
            let next = u64::from_le_bytes(*next);
            if records.is_empty() || next <= cursor {
                return;
            }
            cursor = next;
            let mut processed = 0_usize;
            while !records.is_empty() {
                if processed.is_multiple_of(64) && stop() {
                    return;
                }
                let Some((record, remaining)) = Record::parse(records) else {
                    return;
                };
                records = remaining;
                processed += 1;
                if !resolve(record.parent, record.name) {
                    return;
                }
            }
        }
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
        key: u64,
    }

    pub(super) struct IndexedVolume {
        volume: Volume,
        scope_path: PathBuf,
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
                volume: open_ntfs_volume_at(root, drive, Some(&scope.volume_device))?,
                scope_path,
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
            let parent = relative_parent(
                HANDLE(self.volume.handle.as_raw_handle()),
                record.parent_ref,
                scratch,
                FILE_READ_ATTRIBUTES.0,
            )?;
            let Ok(parent) = parent.strip_prefix(&self.scope_path) else {
                return Some(None);
            };
            let units = || wide_units(record.name_bytes());
            ordinary_name(units()).then(|| {
                scratch.clear();
                scratch.extend(units());
                Some(parent.join(OsString::from_wide(scratch)))
            })
        }
    }

    fn open_ntfs_volume(root: &Path, drive: u8) -> Option<Volume> {
        open_ntfs_volume_at(root, drive, None)
    }

    fn open_ntfs_volume_at(root: &Path, drive: u8, device: Option<&[u16]>) -> Option<Volume> {
        if !super::super::catalogue::fixed_drive(root) {
            return None;
        }
        let drive = u16::from(drive);
        let base = [drive, b':' as u16, SEPARATOR, 0];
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
        if file_system[..5] != [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0] {
            return None;
        }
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
        // This volume handle requests read access only. Access denial leaves
        // the regular search worker responsible for the entire result.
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
            key: (u64::from(drive) << 32) | u64::from(serial),
        })
    }

    fn read_batch(volume: HANDLE, cursor: u64, output: &mut [u64]) -> Option<&[u8]> {
        let input = MFT_ENUM_DATA_V0 {
            StartFileReferenceNumber: cursor,
            LowUsn: 0,
            HighUsn: i64::MAX,
        };
        let capacity = size_of_val(output);
        let mut written = 0;
        // This synchronous call cannot outlive either buffer.
        unsafe {
            DeviceIoControl(
                volume,
                FSCTL_ENUM_USN_DATA,
                Some((&raw const input).cast()),
                size_of::<MFT_ENUM_DATA_V0>() as u32,
                Some(output.as_mut_ptr().cast()),
                capacity as u32,
                Some(&mut written),
                None,
            )
        }
        .ok()?;
        let written = written as usize;
        if written > capacity {
            return None;
        }
        // Every byte belongs to the initialized, aligned output buffer. The
        // parser borrows only the prefix the kernel reported as written.
        Some(unsafe { std::slice::from_raw_parts(output.as_ptr().cast(), written) })
    }

    fn relative_parent(
        volume: HANDLE,
        parent: u64,
        buffer: &mut Vec<u16>,
        access: u32,
    ) -> Option<PathBuf> {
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
            return None;
        }
        for _ in 0..2 {
            let length =
                unsafe { GetFinalPathNameByHandleW(handle, buffer, VOLUME_NAME_NONE) } as usize;
            if length == 0 || length > MAX_PATH_UNITS {
                return None;
            }
            if length < buffer.len() {
                return volume_relative_path(&buffer[..length]);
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

    struct Record<'a> {
        parent: u64,
        name: &'a [u8],
    }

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

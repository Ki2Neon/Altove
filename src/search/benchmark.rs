use super::{
    Event, Filter, Finished, Options, Search, Spec, Target, catalogue, flush_disk_index,
    index_memory_limits, name_index, rows::Rows, set_disk_index_gib, set_resident_watch, start,
};
use crate::browser::{EntryKind, ListingOptions, RequestKey};
use serde::{Deserialize, Serialize};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{FILETIME, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    EVENT_MODIFY_STATE, GetCurrentProcess, GetProcessTimes, OpenEventW,
    SYNCHRONIZATION_ACCESS_RIGHTS, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};
use windows::core::HSTRING;

#[derive(Deserialize)]
struct Run {
    root: PathBuf,
    repetitions: usize,
    warmups: usize,
    #[serde(default)]
    live: bool,
    #[serde(default)]
    index_settle_seconds: u64,
    #[serde(default)]
    resident_watch: bool,
    controlled_updates: Option<ControlledUpdates>,
    restart: Option<RestartRun>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct RestartRun {
    phase: RestartPhase,
    disk_index_gib: u32,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RestartPhase {
    Prime,
    Measure,
}

#[derive(Deserialize)]
struct ControlledUpdates {
    start_event: String,
    first_update_event: String,
    stop_event: String,
    round_interval_ms: u64,
}

struct StopUpdates(OwnedHandle);

impl Drop for StopUpdates {
    fn drop(&mut self) {
        // The open event stays alive through the signal, including on a failed assertion.
        let _ = unsafe { SetEvent(HANDLE(self.0.as_raw_handle())) };
    }
}

impl ControlledUpdates {
    fn begin(&self) -> StopUpdates {
        let stop = StopUpdates(open_update_event(&self.stop_event, EVENT_MODIFY_STATE));
        let start = open_update_event(&self.start_event, EVENT_MODIFY_STATE);
        let first = open_update_event(&self.first_update_event, SYNCHRONIZATION_SYNCHRONIZE);
        // The parent owns the writer; its first completed mutation acknowledges readiness.
        unsafe {
            SetEvent(HANDLE(start.as_raw_handle())).expect("signal benchmark update writer");
            assert_eq!(
                WaitForSingleObject(HANDLE(first.as_raw_handle()), 5_000),
                WAIT_OBJECT_0,
                "benchmark update writer did not complete its first update"
            );
        }
        stop
    }
}

fn open_update_event(name: &str, access: SYNCHRONIZATION_ACCESS_RIGHTS) -> OwnedHandle {
    let name = HSTRING::from(name);
    // OpenEventW returns a new handle that is owned by this process.
    unsafe {
        let handle = OpenEventW(access, false, &name).expect("open benchmark update event");
        OwnedHandle::from_raw_handle(handle.0)
    }
}

#[derive(Deserialize)]
struct Case {
    id: String,
    query: String,
    path: bool,
    #[serde(default)]
    directory: bool,
    #[serde(default)]
    regex: bool,
    expected: Option<Vec<PathBuf>>,
}

#[derive(Serialize)]
struct Timing {
    first_ms: f64,
    first_nonempty: Option<VisibleResult>,
    first_disk: Option<DiskPreview>,
    disk_batches: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    ordered_relative_paths: Option<Vec<String>>,
    finished_ms: f64,
    count: usize,
    warning: Option<String>,
    cpu_ms: f64,
}

#[derive(Serialize)]
struct VisibleResult {
    ms: f64,
    source: ResultSource,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResultSource {
    DiskBatch,
    LiveBatch,
    Finished,
}

#[derive(Serialize)]
struct DiskPreview {
    ms: f64,
    count: usize,
    matches_everything: Option<bool>,
}

#[derive(Serialize)]
struct RestartResult {
    phase: RestartPhase,
    disk_index_gib: u32,
    disk_flush_ms: Option<f64>,
}

#[derive(Serialize)]
struct Results<'a> {
    cold: Timing,
    cold_cpu_ms: f64,
    preparation_ms: f64,
    name_index_ready: Option<bool>,
    unlimited_index_memory: bool,
    restart: Option<RestartResult>,
    warm: Vec<CaseResults<'a>>,
}

fn wait_for_name_index(root: &Path, duration: Duration) -> bool {
    let options = ListingOptions::default();
    let deadline = Instant::now() + duration;
    loop {
        if let Some(entries) = catalogue::ready_entries(root, options)
            && name_index::lookup(&Rows::Tree(entries.clone()), None).is_some()
            && catalogue::ready_entries(root, options)
                .is_some_and(|current| Arc::ptr_eq(&entries, &current))
        {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

#[derive(Serialize)]
struct CaseResults<'a> {
    id: &'a str,
    timings: Vec<Timing>,
}

fn process_cpu_ms() -> f64 {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // The current process pseudo-handle and the four output pointers remain valid for the call.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }
    .expect("read process CPU time");
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks(kernel) + ticks(user)) as f64 / 10_000.0
}

pub(super) struct PhaseTiming {
    wall: Instant,
    cpu_ms: f64,
}

impl PhaseTiming {
    pub(super) fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu_ms: process_cpu_ms(),
        }
    }

    pub(super) fn report(&mut self, phase: &str) {
        let previous = std::mem::replace(self, Self::start());
        let wall_ms = (self.wall - previous.wall).as_secs_f64() * 1_000.0;
        let cpu_ms = self.cpu_ms - previous.cpu_ms;
        eprintln!("search phase {phase}: {wall_ms:.3} ms wall, {cpu_ms:.3} ms CPU");
    }
}

fn relative_paths<'a>(result: &'a Finished, root: &Path) -> Vec<&'a Path> {
    result
        .entries
        .iter()
        .map(|entry| {
            entry
                .path
                .strip_prefix(root)
                .expect("result escaped benchmark scope")
        })
        .collect()
}

fn paths_match(result: &Finished, root: &Path, expected: &[PathBuf], live: bool) -> bool {
    let mut actual = relative_paths(result, root);
    let mut expected: Vec<_> = expected.iter().map(PathBuf::as_path).collect();
    if live {
        let normalized = |paths: Vec<&Path>| {
            let mut paths: Vec<_> = paths
                .into_iter()
                .map(|path| path.to_string_lossy().to_ascii_lowercase())
                .collect();
            paths.sort_unstable();
            paths
        };
        normalized(actual) == normalized(expected)
    } else {
        actual.sort_unstable();
        expected.sort_unstable();
        actual == expected
    }
}

fn search_case(
    search: &Search,
    events: &flume::Receiver<Event>,
    root: &Path,
    generation: u64,
    case: &Case,
    live: bool,
    record_order: bool,
) -> Timing {
    let key = RequestKey {
        view: 1,
        generation,
    };
    let spec = Spec {
        target: if case.path {
            Target::Path
        } else {
            Target::Name
        },
        filter: Filter {
            kind: Some(if case.directory {
                EntryKind::Directory
            } else {
                EntryKind::File
            }),
            ..Filter::default()
        },
        ..Spec::default()
    };
    let cpu_started = process_cpu_ms();
    let started = Instant::now();
    search.request_with_spec(
        key,
        generation,
        case.query.clone(),
        Options {
            regex: case.regex,
            ..Options::default()
        },
        spec,
        root.to_path_buf(),
        true,
        Arc::from([]),
        ListingOptions::default(),
    );
    let deadline = started + Duration::from_secs(180);
    let mut first_nonempty = None;
    let mut first_disk = None;
    let mut disk_batches = 0;
    loop {
        match events
            .recv_deadline(deadline)
            .expect("Altove did not finish benchmark query")
        {
            Event::DiskBatch(batch) if batch.key == key && batch.query_generation == generation => {
                let ms = started.elapsed().as_secs_f64() * 1_000.0;
                disk_batches += 1;
                if !batch.entries.is_empty() {
                    first_nonempty.get_or_insert(VisibleResult {
                        ms,
                        source: ResultSource::DiskBatch,
                    });
                    first_disk.get_or_insert_with(|| DiskPreview {
                        ms,
                        count: batch.entries.len(),
                        matches_everything: case
                            .expected
                            .as_ref()
                            .map(|expected| paths_match(&batch, root, expected, live)),
                    });
                }
            }
            Event::Batch(batch) if batch.key == key && batch.query_generation == generation => {
                if !batch.entries.is_empty() {
                    first_nonempty.get_or_insert_with(|| VisibleResult {
                        ms: started.elapsed().as_secs_f64() * 1_000.0,
                        source: ResultSource::LiveBatch,
                    });
                }
            }
            Event::Finished(result)
                if result.key == key && result.query_generation == generation =>
            {
                let finished_ms = started.elapsed().as_secs_f64() * 1_000.0;
                assert!(result.invalid_pattern.is_none(), "invalid benchmark query");
                let cpu_ms = process_cpu_ms() - cpu_started;
                if let Some(expected) = &case.expected {
                    assert!(
                        live || !result.coverage.is_partial(),
                        "{}: {:?}",
                        case.id,
                        result.coverage
                    );
                    assert!(
                        paths_match(&result, root, expected, live),
                        "{} returned a different path set (Altove {}, Everything {})",
                        case.id,
                        result.entries.len(),
                        expected.len()
                    );
                }
                let ordered_relative_paths = record_order.then(|| {
                    relative_paths(&result, root)
                        .into_iter()
                        .map(|path| path.to_string_lossy().to_ascii_lowercase())
                        .collect()
                });
                let denied = result.coverage.denied;
                let mut warning = if live && case.expected.is_some() {
                    result
                        .coverage
                        .warning
                        .map(|_| "Incomplete live scope".into())
                } else {
                    result.coverage.warning
                };
                if denied > 0 {
                    let denied = format!("{denied} unreadable scopes");
                    warning = Some(match warning {
                        Some(warning) => format!("{denied} · {warning}"),
                        None => denied,
                    });
                }
                if !result.entries.is_empty() {
                    first_nonempty.get_or_insert(VisibleResult {
                        ms: finished_ms,
                        source: ResultSource::Finished,
                    });
                }
                let timing = Timing {
                    first_ms: first_nonempty
                        .as_ref()
                        .map_or(finished_ms, |first| first.ms),
                    first_nonempty,
                    first_disk,
                    disk_batches,
                    ordered_relative_paths,
                    finished_ms,
                    count: result.entries.len(),
                    warning,
                    cpu_ms,
                };
                if case.expected.is_none() {
                    eprintln!(
                        "live search {} {}",
                        case.id,
                        serde_json::to_string(&timing).unwrap()
                    );
                }
                return timing;
            }
            _ => {}
        }
    }
}

#[test]
#[ignore = "run through tests/perf/Compare-Everything.ps1"]
fn everything_comparison() {
    let input = std::env::var_os("ALTOVE_SEARCH_BENCH_INPUT").expect("benchmark input path");
    let output = std::env::var_os("ALTOVE_SEARCH_BENCH_OUTPUT").expect("benchmark output path");
    let run: Run = serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
    assert!(run.live || run.cases.iter().all(|case| case.expected.is_some()));
    if let Some(restart) = &run.restart {
        assert_eq!(run.cases.len(), 1, "restart phase runs one query only");
        assert_eq!(
            run.warmups + run.repetitions,
            0,
            "restart phase has no warm requests"
        );
        set_disk_index_gib(restart.disk_index_gib);
    }
    if run.resident_watch {
        assert!(
            run.restart
                .as_ref()
                .is_some_and(|restart| restart.disk_index_gib > 0),
            "resident benchmark must use a restart phase with the disk index enabled"
        );
        assert!(
            std::env::var_os("ALTOVE_TEST_RESIDENT_WATCH").is_some(),
            "resident benchmark must point to the app executable that runs the watcher"
        );
        set_resident_watch(true);
    }
    // Production warms the catalogue and prepared search data through ordinary requests.
    let (search, events) = start();
    let record_order = run
        .restart
        .as_ref()
        .is_some_and(|restart| restart.phase == RestartPhase::Measure);
    let mut generation = 0;
    let mut search_case = |case: &Case| {
        generation += 1;
        search_case(
            &search,
            &events,
            &run.root,
            generation,
            case,
            run.live,
            record_order,
        )
    };
    let cpu_started = process_cpu_ms();
    let cold = search_case(&run.cases[0]);
    let cold_cpu_ms = process_cpu_ms() - cpu_started;
    let restart = run.restart.as_ref().map(|restart| {
        if restart.disk_index_gib == 0 || restart.phase == RestartPhase::Prime {
            assert_eq!(
                cold.disk_batches, 0,
                "unexpected disk batch in an empty or disabled profile"
            );
        }
        let disk_flush_ms = (restart.phase == RestartPhase::Prime && restart.disk_index_gib != 0)
            .then(|| {
                let started = Instant::now();
                assert!(
                    flush_disk_index(Duration::from_secs(180)),
                    "disk index did not flush"
                );
                started.elapsed().as_secs_f64() * 1_000.0
            });
        RestartResult {
            phase: restart.phase,
            disk_index_gib: restart.disk_index_gib,
            disk_flush_ms,
        }
    });
    let preparation_started = Instant::now();
    for _ in 0..run.warmups {
        for case in &run.cases {
            search_case(case);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let settle = Duration::from_secs(run.index_settle_seconds);
    let name_index_ready =
        if restart.is_none() && run.live && run.cases.iter().any(|case| !case.path) {
            Some(wait_for_name_index(&run.root, settle))
        } else {
            std::thread::sleep(settle);
            None
        };
    let preparation_ms = preparation_started.elapsed().as_secs_f64() * 1_000.0;
    let mut warm = run
        .cases
        .iter()
        .map(|case| CaseResults {
            id: &case.id,
            timings: Vec::with_capacity(run.repetitions),
        })
        .collect::<Vec<_>>();
    let update_guard = run
        .controlled_updates
        .as_ref()
        .map(ControlledUpdates::begin);
    for _ in 0..run.repetitions {
        let round_started = Instant::now();
        for (case, results) in run.cases.iter().zip(&mut warm) {
            results.timings.push(search_case(case));
        }
        if let Some(updates) = &run.controlled_updates {
            let round_interval = Duration::from_millis(updates.round_interval_ms);
            std::thread::sleep(round_interval.saturating_sub(round_started.elapsed()));
        }
    }
    drop(update_guard);
    let bytes = serde_json::to_vec(&Results {
        cold,
        cold_cpu_ms,
        preparation_ms,
        name_index_ready,
        unlimited_index_memory: index_memory_limits().catalogue == usize::MAX,
        restart,
        warm,
    })
    .unwrap();
    std::fs::write(output, bytes).unwrap();
}

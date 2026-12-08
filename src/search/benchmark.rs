use super::{Event, Filter, Options, Search, Spec, Target, index_memory_limits, start};
use crate::browser::{EntryKind, ListingOptions, RequestKey};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

#[derive(Deserialize)]
struct Run {
    root: PathBuf,
    repetitions: usize,
    warmups: usize,
    #[serde(default)]
    live: bool,
    #[serde(default)]
    index_settle_seconds: u64,
    cases: Vec<Case>,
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
    finished_ms: f64,
    count: usize,
    warning: Option<String>,
    cpu_ms: f64,
}

#[derive(Serialize)]
struct Results<'a> {
    cold: Timing,
    cold_cpu_ms: f64,
    preparation_ms: f64,
    unlimited_index_memory: bool,
    warm: Vec<CaseResults<'a>>,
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

fn search_case(
    search: &Search,
    events: &flume::Receiver<Event>,
    root: &Path,
    generation: u64,
    case: &Case,
    live: bool,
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
    let mut first = None;
    loop {
        match events
            .recv_deadline(deadline)
            .expect("Altove did not finish benchmark query")
        {
            Event::Batch(batch) if batch.key == key && batch.query_generation == generation => {
                if !batch.entries.is_empty() {
                    first.get_or_insert_with(|| started.elapsed());
                }
            }
            Event::Finished(result)
                if result.key == key && result.query_generation == generation =>
            {
                let finished = started.elapsed();
                assert!(result.invalid_pattern.is_none(), "invalid benchmark query");
                let cpu_ms = process_cpu_ms() - cpu_started;
                if let Some(expected) = &case.expected {
                    assert!(
                        live || result.warning.is_none(),
                        "{}: {:?}",
                        case.id,
                        result.warning
                    );
                    let mut actual: Vec<_> = result
                        .entries
                        .iter()
                        .map(|entry| {
                            entry
                                .path
                                .strip_prefix(root)
                                .expect("result escaped benchmark scope")
                        })
                        .collect();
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
                        let actual = normalized(actual);
                        let expected = normalized(expected);
                        assert!(
                            actual == expected,
                            "{} returned a different path set (Altove {}, Everything {})",
                            case.id,
                            actual.len(),
                            expected.len()
                        );
                    } else {
                        actual.sort_unstable();
                        expected.sort_unstable();
                        assert_eq!(actual, expected, "Altove result paths for {}", case.id);
                    }
                }
                let warning = result.warning.map(|warning| {
                    if live && case.expected.is_some() {
                        if let Some(count) = warning.split_whitespace().next()
                            && let Ok(count) = count.parse::<usize>()
                        {
                            format!("{count} unreadable scopes")
                        } else {
                            "Incomplete live scope".into()
                        }
                    } else {
                        warning
                    }
                });
                let timing = Timing {
                    first_ms: first.unwrap_or(finished).as_secs_f64() * 1_000.0,
                    finished_ms: finished.as_secs_f64() * 1_000.0,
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
    // Production warms the catalogue and prepared search data through ordinary requests.
    let (search, events) = start();
    let mut generation = 0;
    let mut search_case = |case: &Case| {
        generation += 1;
        search_case(&search, &events, &run.root, generation, case, run.live)
    };
    let cpu_started = process_cpu_ms();
    let cold = search_case(&run.cases[0]);
    let cold_cpu_ms = process_cpu_ms() - cpu_started;
    let preparation_started = Instant::now();
    for _ in 0..run.warmups {
        for case in &run.cases {
            search_case(case);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(run.index_settle_seconds));
    let preparation_ms = preparation_started.elapsed().as_secs_f64() * 1_000.0;
    let mut warm = run
        .cases
        .iter()
        .map(|case| CaseResults {
            id: &case.id,
            timings: Vec::with_capacity(run.repetitions),
        })
        .collect::<Vec<_>>();
    for _ in 0..run.repetitions {
        for (case, results) in run.cases.iter().zip(&mut warm) {
            results.timings.push(search_case(case));
        }
    }
    let bytes = serde_json::to_vec(&Results {
        cold,
        cold_cpu_ms,
        preparation_ms,
        unlimited_index_memory: index_memory_limits().catalogue == usize::MAX,
        warm,
    })
    .unwrap();
    std::fs::write(output, bytes).unwrap();
}

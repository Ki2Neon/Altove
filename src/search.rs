use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use crate::browser::REPARSE_POINT;
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};
use regex::{Regex, RegexBuilder};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

use crate::browser::{self, Entry, EntryKind, ListingOptions, RequestKey};

const RESULT_LIMIT: usize = 100;
const QUEUE_CAPACITY: usize = 16;
const DELIVERY_INTERVAL: Duration = Duration::from_millis(25);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

pub enum Event {
    Progress {
        key: RequestKey,
        query_generation: u64,
        processed: usize,
    },
    Finished(Finished),
}

pub struct Finished {
    pub key: RequestKey,
    pub query_generation: u64,
    pub entries: Arc<[Entry]>,
    pub warning: Option<String>,
    pub invalid_pattern: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub match_case: bool,
    pub whole_word: bool,
    pub regex: bool,
}

impl Options {
    pub fn pattern(self, query: &str) -> &str {
        if self.regex { query } else { query.trim() }
    }
}

struct Request {
    key: RequestKey,
    query_generation: u64,
    query: String,
    options: Options,
    source: Source,
    cancelled: Arc<AtomicBool>,
}

enum Source {
    Listing(Arc<[Entry]>),
    Tree {
        root: PathBuf,
        options: ListingOptions,
    },
}

#[derive(Clone, Copy)]
enum Lane {
    Listing,
    Classify,
    Local,
    Remote,
}

impl From<browser::Lane> for Lane {
    fn from(lane: browser::Lane) -> Self {
        match lane {
            browser::Lane::Classify => Self::Classify,
            browser::Lane::Local => Self::Local,
            browser::Lane::Remote => Self::Remote,
        }
    }
}

#[derive(Default)]
struct SearchState {
    // The view limit bounds the queue, with at most one pending search per view.
    listing: VecDeque<Request>,
    classify: VecDeque<Request>,
    local: VecDeque<Request>,
    remote: VecDeque<Request>,
    active: HashMap<u64, Arc<AtomicBool>>,
    shutdown: bool,
}

impl SearchState {
    fn queue(&mut self, lane: Lane) -> &mut VecDeque<Request> {
        match lane {
            Lane::Listing => &mut self.listing,
            Lane::Classify => &mut self.classify,
            Lane::Local => &mut self.local,
            Lane::Remote => &mut self.remote,
        }
    }

    fn cancel(&mut self, view: u64) {
        if let Some(request) = self.active.remove(&view) {
            request.store(true, Ordering::Relaxed);
        }
        for lane in [Lane::Listing, Lane::Classify, Lane::Local, Lane::Remote] {
            self.queue(lane).retain(|request| request.key.view != view);
        }
    }
}

struct Shared {
    state: Mutex<SearchState>,
    available: Condvar,
}

pub struct Search {
    shared: Arc<Shared>,
    system_drive: Option<u8>,
}

pub fn start() -> (Search, flume::Receiver<Event>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(SearchState::default()),
        available: Condvar::new(),
    });
    let (send, receive) = flume::bounded(QUEUE_CAPACITY);
    for lane in [Lane::Listing, Lane::Local, Lane::Remote] {
        let worker = shared.clone();
        let sender = send.clone();
        thread::spawn(move || work(&worker, &sender, lane));
    }
    let classifier = shared.clone();
    thread::spawn(move || classify(&classifier));
    let system_drive = std::env::var_os("SystemDrive")
        .as_deref()
        .and_then(|name| browser::drive_letter(Path::new(name)));
    (
        Search {
            shared,
            system_drive,
        },
        receive,
    )
}

impl Search {
    pub fn request(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        options: Options,
        entries: Arc<[Entry]>,
    ) {
        self.enqueue(
            key,
            query_generation,
            query,
            options,
            Source::Listing(entries),
            Lane::Listing,
        );
    }

    #[cfg(test)]
    pub fn request_recursive(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        root: PathBuf,
    ) {
        self.request_recursive_filtered(
            key,
            query_generation,
            query,
            Options::default(),
            root,
            ListingOptions::default(),
        );
    }

    pub fn request_recursive_filtered(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        search_options: Options,
        root: PathBuf,
        options: ListingOptions,
    ) {
        let lane = browser::route(&root, self.system_drive).into();
        self.enqueue(
            key,
            query_generation,
            query,
            search_options,
            Source::Tree { root, options },
            lane,
        );
    }

    fn enqueue(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        options: Options,
        source: Source,
        lane: Lane,
    ) {
        let mut state = self.shared.state.lock().unwrap();
        state.cancel(key.view);
        let cancelled = Arc::new(AtomicBool::new(false));
        state.active.insert(key.view, cancelled.clone());
        state.queue(lane).push_back(Request {
            key,
            query_generation,
            query,
            options,
            source,
            cancelled,
        });
        self.shared.available.notify_all();
    }

    pub fn cancel(&self, view: u64) {
        self.shared.state.lock().unwrap().cancel(view);
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        state.shutdown = true;
        for cancelled in state.active.values() {
            cancelled.store(true, Ordering::Relaxed);
        }
        self.shared.available.notify_all();
    }
}

fn next(shared: &Shared, lane: Lane) -> Option<Request> {
    let mut state = shared.state.lock().unwrap();
    while !state.shutdown {
        if let Some(request) = state.queue(lane).pop_front() {
            return Some(request);
        }
        state = shared.available.wait(state).unwrap();
    }
    None
}

fn classify(shared: &Shared) {
    while let Some(request) = next(shared, Lane::Classify) {
        let Source::Tree { root, .. } = &request.source else {
            continue;
        };
        if request.cancelled.load(Ordering::Relaxed) {
            continue;
        }
        let lane = browser::classify_path(root).into();
        let mut state = shared.state.lock().unwrap();
        if !state.shutdown && !request.cancelled.load(Ordering::Relaxed) {
            state.queue(lane).push_back(request);
            shared.available.notify_all();
        }
    }
}

fn work(shared: &Shared, sender: &flume::Sender<Event>, lane: Lane) {
    let mut matcher = Matcher::new(Config::DEFAULT);
    while let Some(request) = next(shared, lane) {
        let mut last_progress = Instant::now();
        #[cfg(feature = "ui-test-visuals")]
        let mut pause_after = match &request.source {
            Source::Listing(entries) if crate::loading_test::pause_search(&request.query) => {
                Some((entries.len() / 2).max(1))
            }
            _ => None,
        };
        let Some(outcome) = perform(&request, &mut matcher, |processed| {
            let now = Instant::now();
            let report = now.duration_since(last_progress) >= PROGRESS_INTERVAL;
            #[cfg(feature = "ui-test-visuals")]
            let pause = pause_after == Some(processed);
            #[cfg(feature = "ui-test-visuals")]
            let report = report || pause;
            if report {
                let _ = sender.try_send(Event::Progress {
                    key: request.key,
                    query_generation: request.query_generation,
                    processed,
                });
                last_progress = now;
            }
            #[cfg(feature = "ui-test-visuals")]
            if pause {
                pause_after = None;
                thread::sleep(crate::loading_test::DELAY);
            }
        }) else {
            continue;
        };
        let mut event = Event::Finished(Finished {
            key: request.key,
            query_generation: request.query_generation,
            entries: outcome.entries.into(),
            warning: outcome.warning,
            invalid_pattern: outcome.invalid_pattern,
        });
        while !request.cancelled.load(Ordering::Relaxed) {
            match sender.send_timeout(event, DELIVERY_INTERVAL) {
                Ok(()) => break,
                Err(flume::SendTimeoutError::Timeout(pending)) => event = pending,
                Err(flume::SendTimeoutError::Disconnected(_)) => return,
            }
        }
    }
}

#[derive(Default)]
struct Outcome {
    entries: Vec<Entry>,
    warning: Option<String>,
    invalid_pattern: Option<String>,
}

fn perform(
    request: &Request,
    matcher: &mut Matcher,
    mut progress: impl FnMut(usize),
) -> Option<Outcome> {
    if request.cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let query = request.options.pattern(&request.query);
    if query.is_empty() {
        return Some(Outcome::default());
    }

    let mode = match MatchMode::new(query, request.options, matcher) {
        Ok(mode) => mode,
        Err(error) => {
            let details = error.to_string();
            return Some(Outcome {
                invalid_pattern: Some(
                    details
                        .lines()
                        .last()
                        .unwrap_or(&details)
                        .trim_start_matches("error: ")
                        .to_owned(),
                ),
                ..Outcome::default()
            });
        }
    };
    let (entries, warning) = match &request.source {
        Source::Listing(entries) => (
            rank_listing(entries, mode, &request.cancelled, &mut progress)?,
            None,
        ),
        Source::Tree { root, options } => {
            walk_tree(root, *options, mode, &request.cancelled, &mut progress)?
        }
    };
    (!request.cancelled.load(Ordering::Relaxed)).then_some(Outcome {
        entries,
        warning,
        invalid_pattern: None,
    })
}

fn rank_listing(
    entries: &[Entry],
    mode: MatchMode<'_>,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(usize),
) -> Option<Vec<Entry>> {
    let mut ranking = Ranking::<usize>::new(mode);
    for (index, entry) in entries.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(rank) = ranking.score(index, &entry.name.to_string_lossy()) {
            ranking.insert(rank, index);
        }
        progress(index + 1);
    }
    Some(
        ranking
            .finish()
            .map(|index| entries[index].clone())
            .collect(),
    )
}

fn walk_tree(
    root: &Path,
    options: ListingOptions,
    mode: MatchMode<'_>,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(usize),
) -> Option<(Vec<Entry>, Option<String>)> {
    let open_root = || {
        let metadata = fs::symlink_metadata(root)?;
        #[cfg(windows)]
        let is_reparse_point = metadata.file_attributes() & REPARSE_POINT != 0;
        #[cfg(not(windows))]
        let is_reparse_point = metadata.is_symlink();
        if is_reparse_point {
            return Err(io::Error::other("再解析ポイントは再帰検索の対象外です"));
        }
        fs::read_dir(root)
    };
    let first = match open_root() {
        Ok(directory) => directory,
        Err(error) => return Some((Vec::new(), Some(format!("{}: {error}", root.display())))),
    };
    let mut directories = vec![first];
    let mut ranking = Ranking::<Entry>::new(mode);
    let mut order = 0;
    let mut failures = 0;
    let mut first_error = None;

    // Keep only ancestor iterators, so a wide tree does not queue every directory path.
    while let Some(directory) = directories.last_mut() {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let item = match directory.next() {
            Some(Ok(item)) => item,
            Some(Err(error)) => {
                record_error(&mut failures, &mut first_error, error);
                directories.pop();
                continue;
            }
            None => {
                directories.pop();
                continue;
            }
        };
        let entry = match Entry::from_dir_entry(&item) {
            Ok(entry) => entry,
            Err(error) => {
                record_error(&mut failures, &mut first_error, error);
                continue;
            }
        };
        if !options.is_visible(&entry) {
            continue;
        }
        if entry.kind == EntryKind::Directory && !entry.metadata.is_reparse_point() {
            match fs::read_dir(&entry.path) {
                Ok(directory) => directories.push(directory),
                Err(error) => record_error(&mut failures, &mut first_error, error),
            }
        }
        if let Some(rank) = ranking.score(order, &entry.name.to_string_lossy()) {
            ranking.insert(rank, entry);
        }
        order += 1;
        progress(order);
    }
    let warning =
        first_error.map(|error| format!("{failures} 件の項目を検索できませんでした: {error}"));
    Some((ranking.finish().collect(), warning))
}

fn record_error(failures: &mut usize, first_error: &mut Option<io::Error>, error: io::Error) {
    *failures += 1;
    first_error.get_or_insert(error);
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    tier: u8,
    score: u32,
    // Ties follow the traversal's order.
    index: Reverse<usize>,
}

struct Ranked<T> {
    rank: Rank,
    value: T,
}

impl<T> PartialEq for Ranked<T> {
    fn eq(&self, other: &Self) -> bool {
        self.rank == other.rank
    }
}

impl<T> Eq for Ranked<T> {}

impl<T> PartialOrd for Ranked<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for Ranked<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank.cmp(&other.rank)
    }
}

enum MatchMode<'a> {
    Fuzzy {
        query: String,
        pattern: Pattern,
        match_case: bool,
        matcher: &'a mut Matcher,
        folded_name: String,
        utf32: Vec<char>,
    },
    Spans {
        pattern: Regex,
        whole_word: bool,
    },
}

impl<'a> MatchMode<'a> {
    fn new(query: &str, options: Options, matcher: &'a mut Matcher) -> Result<Self, regex::Error> {
        if options.regex || options.whole_word {
            let literal;
            let pattern = if options.regex {
                query
            } else {
                literal = regex::escape(query);
                &literal
            };
            return Ok(Self::Spans {
                pattern: RegexBuilder::new(pattern)
                    .case_insensitive(!options.match_case)
                    .build()?,
                whole_word: options.whole_word,
            });
        }
        Ok(Self::Fuzzy {
            query: if options.match_case {
                query.to_owned()
            } else {
                query.chars().flat_map(char::to_lowercase).collect()
            },
            pattern: Pattern::new(
                query,
                if options.match_case {
                    CaseMatching::Respect
                } else {
                    CaseMatching::Ignore
                },
                Normalization::Smart,
                AtomKind::Fuzzy,
            ),
            match_case: options.match_case,
            matcher,
            folded_name: String::new(),
            utf32: Vec::new(),
        })
    }

    fn score(&mut self, name: &str) -> Option<(u8, u32)> {
        let (query, pattern, match_case, matcher, folded_name, utf32) = match self {
            Self::Spans {
                pattern,
                whole_word,
            } => {
                let first = pattern
                    .find_iter(name)
                    .find(|span| !*whole_word || is_whole_word(name, span.start(), span.end()))?;
                let tier = if first.start() == 0 && first.end() == name.len() {
                    3
                } else {
                    2
                };
                return Some((tier, 0));
            }
            Self::Fuzzy {
                query,
                pattern,
                match_case,
                matcher,
                folded_name,
                utf32,
            } => (query, pattern, match_case, matcher, folded_name, utf32),
        };
        let comparable = if *match_case
            || name
                .bytes()
                .all(|c| c.is_ascii() && !c.is_ascii_uppercase())
        {
            name
        } else {
            folded_name.clear();
            folded_name.extend(name.chars().flat_map(char::to_lowercase));
            folded_name
        };
        if comparable == query.as_str() {
            Some((3, 0))
        } else if comparable.contains(query.as_str()) {
            Some((2, 0))
        } else {
            Some((1, pattern.score(Utf32Str::new(name, utf32), matcher)?))
        }
    }
}

fn is_whole_word(name: &str, start: usize, end: usize) -> bool {
    static WORD_CHAR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\w").expect("Unicode word character"));
    let word_char = |character: char| {
        if character.is_ascii() {
            character.is_ascii_alphanumeric() || character == '_'
        } else {
            WORD_CHAR.is_match(character.encode_utf8(&mut [0; 4]))
        }
    };
    start != end
        && !name[..start].chars().next_back().is_some_and(word_char)
        && !name[end..].chars().next().is_some_and(word_char)
}

struct Ranking<'a, T> {
    mode: MatchMode<'a>,
    best: BinaryHeap<Reverse<Ranked<T>>>,
}

impl<'a, T> Ranking<'a, T> {
    fn new(mode: MatchMode<'a>) -> Self {
        Self {
            mode,
            best: BinaryHeap::with_capacity(RESULT_LIMIT + 1),
        }
    }

    fn score(&mut self, index: usize, name: &str) -> Option<Rank> {
        let (tier, score) = self.mode.score(name)?;
        Some(Rank {
            tier,
            score,
            index: Reverse(index),
        })
    }

    fn insert(&mut self, rank: Rank, value: T) {
        if self.best.len() < RESULT_LIMIT {
            self.best.push(Reverse(Ranked { rank, value }));
        } else if self.best.peek().is_some_and(|worst| worst.0.rank < rank) {
            *self.best.peek_mut().unwrap() = Reverse(Ranked { rank, value });
        }
    }

    fn finish(self) -> impl Iterator<Item = T> {
        self.best
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse(item)| item.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(ranking: &mut Ranking<'_, usize>, index: usize, name: &str) {
        let rank = ranking.score(index, name).unwrap();
        ranking.insert(rank, index);
    }

    #[test]
    fn filename_search_combines_word_boundaries_regex_and_case() {
        let mut matcher = Matcher::new(Config::DEFAULT);
        let options = Options {
            whole_word: true,
            ..Options::default()
        };
        let mut word = MatchMode::new("cat", options, &mut matcher).unwrap();
        assert_eq!(word.score("cat"), Some((3, 0)));
        for hit in ["cat.txt", "CAT.txt", "a-cat.txt", "catalog-cat.txt"] {
            assert!(word.score(hit).is_some(), "{hit}");
        }
        for miss in [
            "catalog",
            "bobcat.txt",
            "other_cat.txt",
            "猫cat.txt",
            "cat\u{0301}.txt",
        ] {
            assert!(word.score(miss).is_none(), "{miss}");
        }
        let regex_options = Options {
            match_case: true,
            regex: true,
            ..options
        };
        let mut regex = MatchMode::new("ca[tr]", regex_options, &mut matcher).unwrap();
        assert!(regex.score("car.txt").is_some());
        assert!(regex.score("CAR.txt").is_none());
        assert!(regex.score("carts.txt").is_none());

        let mut case = MatchMode::new(
            "AbC",
            Options {
                match_case: true,
                ..Options::default()
            },
            &mut matcher,
        )
        .unwrap();
        assert_eq!(case.score("AbC"), Some((3, 0)));
        assert!(case.score("abc").is_none());
    }

    #[test]
    fn invalid_regex_is_rejected_before_listing_the_root() {
        let mut matcher = Matcher::new(Config::DEFAULT);
        let request = Request {
            key: RequestKey {
                view: 1,
                generation: 1,
            },
            query_generation: 1,
            query: "[".into(),
            options: Options {
                regex: true,
                ..Options::default()
            },
            source: Source::Tree {
                root: PathBuf::new(),
                options: ListingOptions::default(),
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let outcome = perform(&request, &mut matcher, |_| {}).unwrap();
        assert!(outcome.invalid_pattern.is_some());
        assert!(outcome.warning.is_none());
        assert!(outcome.entries.is_empty());
    }

    #[test]
    fn exact_precedes_substring_then_fuzzy_and_results_are_bounded() {
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut ranking =
            Ranking::new(MatchMode::new("ABC", Options::default(), &mut matcher).unwrap());
        add(&mut ranking, 1, "a-b-c");
        for id in 2..250 {
            add(&mut ranking, id, "outside_abc");
        }
        add(&mut ranking, 1000, "abc");
        let ranks: Vec<_> = ranking.finish().collect();
        assert_eq!(ranks.len(), RESULT_LIMIT);
        assert_eq!(&ranks[..3], [1000, 2, 3]);
        assert!(!ranks.contains(&1));
        let mut ranking =
            Ranking::new(MatchMode::new("ABC", Options::default(), &mut matcher).unwrap());
        add(&mut ranking, 1, "a-b-c");
        add(&mut ranking, 2, "outside_abc");
        add(&mut ranking, 3, "abc");
        assert_eq!(ranking.finish().collect::<Vec<_>>(), [3, 2, 1]);
    }

    #[test]
    fn folder_search_returns_matching_entry_with_request_generation() {
        let (search, results) = start();
        let key = RequestKey {
            view: 2,
            generation: 7,
        };
        let report = PathBuf::from("current/Report.txt");
        search.request(
            key,
            12,
            "REPORT".into(),
            Options::default(),
            Arc::new([
                Entry::new(report.clone(), "Report.txt".into(), EntryKind::File),
                Entry::new("current/Notes".into(), "Notes".into(), EntryKind::Directory),
            ]),
        );
        let event = finished(&results);
        assert_eq!(event.key, key);
        assert_eq!(event.query_generation, 12);
        assert_eq!(event.entries.len(), 1);
        assert_eq!(event.entries[0].path, report);
        assert!(event.warning.is_none());
    }

    #[test]
    fn recursive_search_reads_children_without_persisting_index_data() {
        let root =
            std::env::temp_dir().join(format!("altove-recursive-search-{}", std::process::id()));
        let child = root.join("child");
        let nested = child.join("Report.txt");
        fs::create_dir_all(&child).unwrap();
        fs::write(&nested, b"report").unwrap();
        let (search, results) = start();
        let key = RequestKey {
            view: 3,
            generation: 1,
        };
        let request = Request {
            key,
            query_generation: 5,
            query: "report".into(),
            options: Options::default(),
            source: Source::Tree {
                root: root.clone(),
                options: ListingOptions::default(),
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut processed = Vec::new();
        perform(&request, &mut matcher, |count| processed.push(count)).unwrap();
        search.request_recursive(key, 5, "report".into(), root.clone());
        let event = finished(&results);
        assert_eq!(event.key, key);
        assert_eq!(event.query_generation, 5);
        assert!(event.warning.is_none());
        assert_eq!(event.entries[0].path, nested);
        assert_eq!(event.entries.len(), 1);
        search.request_recursive(key, 6, "report".into(), child.join("missing"));
        let event = finished(&results);
        fs::remove_file(nested).unwrap();
        fs::remove_dir(child).unwrap();
        fs::remove_dir(root).unwrap();
        assert_eq!(processed, [1, 2]);
        assert_eq!(event.query_generation, 6);
        assert!(event.warning.is_some());
        assert!(event.entries.is_empty());
    }

    #[test]
    fn cancelled_search_does_not_return_matches() {
        let mut matcher = Matcher::new(Config::DEFAULT);
        let request = Request {
            key: RequestKey {
                view: 1,
                generation: 1,
            },
            query_generation: 1,
            query: "file".into(),
            options: Options::default(),
            source: Source::Listing(Arc::new([Entry::new(
                "file".into(),
                "file".into(),
                EntryKind::File,
            )])),
            cancelled: Arc::new(AtomicBool::new(true)),
        };
        assert!(
            perform(&request, &mut matcher, |_| panic!(
                "canceled search must not report progress"
            ))
            .is_none()
        );
    }

    fn finished(events: &flume::Receiver<Event>) -> Finished {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match events
                .recv_deadline(deadline)
                .expect("the worker must return a result")
            {
                Event::Finished(result) => return result,
                Event::Progress { .. } => continue,
            }
        }
    }

    #[test]
    fn listing_progress_counts_processed_entries_including_nonmatches() {
        let entries = [
            Entry::new("match.txt".into(), "match.txt".into(), EntryKind::File),
            Entry::new("other.txt".into(), "other.txt".into(), EntryKind::File),
        ];
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mode = MatchMode::new("match", Options::default(), &mut matcher).unwrap();
        let mut processed = Vec::new();
        let matches = rank_listing(&entries, mode, &AtomicBool::new(false), &mut |count| {
            processed.push(count);
        })
        .unwrap();
        assert_eq!(processed, [1, 2]);
        assert_eq!(matches.len(), 1);
    }
}

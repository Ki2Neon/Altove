use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

#[cfg(windows)]
use crate::browser::REPARSE_POINT;
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

use crate::browser::{self, Entry, EntryKind, ListingOptions, RequestKey};

const RESULT_LIMIT: usize = 100;
const QUEUE_CAPACITY: usize = 16;
const DELIVERY_INTERVAL: Duration = Duration::from_millis(25);
pub struct Event {
    pub key: RequestKey,
    pub query_generation: u64,
    pub entries: Arc<[Entry]>,
    pub warning: Option<String>,
}

struct Request {
    key: RequestKey,
    query_generation: u64,
    query: String,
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
        entries: Arc<[Entry]>,
    ) {
        self.enqueue(
            key,
            query_generation,
            query,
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
            root,
            ListingOptions::default(),
        );
    }

    pub fn request_recursive_filtered(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        root: PathBuf,
        options: ListingOptions,
    ) {
        let lane = browser::route(&root, self.system_drive).into();
        self.enqueue(
            key,
            query_generation,
            query,
            Source::Tree { root, options },
            lane,
        );
    }

    fn enqueue(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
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
        let Some((entries, warning)) = perform(&request, &mut matcher) else {
            continue;
        };
        let mut event = Event {
            key: request.key,
            query_generation: request.query_generation,
            entries: entries.into(),
            warning,
        };
        while !request.cancelled.load(Ordering::Relaxed) {
            match sender.send_timeout(event, DELIVERY_INTERVAL) {
                Ok(()) => break,
                Err(flume::SendTimeoutError::Timeout(pending)) => event = pending,
                Err(flume::SendTimeoutError::Disconnected(_)) => return,
            }
        }
    }
}

fn perform(request: &Request, matcher: &mut Matcher) -> Option<(Vec<Entry>, Option<String>)> {
    if request.cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let query = request.query.trim();
    if query.is_empty() {
        return Some((Vec::new(), None));
    }

    let result = match &request.source {
        Source::Listing(entries) => (
            rank_listing(entries, query, matcher, &request.cancelled)?,
            None,
        ),
        Source::Tree { root, options } => {
            walk_tree(root, *options, query, matcher, &request.cancelled)?
        }
    };
    (!request.cancelled.load(Ordering::Relaxed)).then_some(result)
}

fn rank_listing(
    entries: &[Entry],
    query: &str,
    matcher: &mut Matcher,
    cancelled: &AtomicBool,
) -> Option<Vec<Entry>> {
    let mut ranking = Ranking::<usize>::new(query, matcher);
    for (index, entry) in entries.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(rank) = ranking.score(index, &entry.name.to_string_lossy()) {
            ranking.insert(rank, index);
        }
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
    query: &str,
    matcher: &mut Matcher,
    cancelled: &AtomicBool,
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
    let mut ranking = Ranking::<Entry>::new(query, matcher);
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

struct Ranking<'a, T> {
    query: String,
    pattern: Pattern,
    matcher: &'a mut Matcher,
    folded_name: String,
    utf32: Vec<char>,
    best: BinaryHeap<Reverse<Ranked<T>>>,
}

impl<'a, T> Ranking<'a, T> {
    fn new(query: &str, matcher: &'a mut Matcher) -> Self {
        Self {
            query: query.chars().flat_map(char::to_lowercase).collect(),
            pattern: Pattern::new(
                query,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
            ),
            matcher,
            folded_name: String::new(),
            utf32: Vec::new(),
            best: BinaryHeap::with_capacity(RESULT_LIMIT + 1),
        }
    }

    fn score(&mut self, index: usize, name: &str) -> Option<Rank> {
        let folded = if name
            .bytes()
            .all(|c| c.is_ascii() && !c.is_ascii_uppercase())
        {
            name
        } else {
            self.folded_name.clear();
            self.folded_name
                .extend(name.chars().flat_map(char::to_lowercase));
            &self.folded_name
        };
        let (tier, score) = if folded == self.query {
            (3, 0)
        } else if folded.contains(&self.query) {
            (2, 0)
        } else {
            (
                1,
                self.pattern
                    .score(Utf32Str::new(name, &mut self.utf32), self.matcher)?,
            )
        };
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
    fn exact_precedes_substring_then_fuzzy_and_results_are_bounded() {
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut ranking = Ranking::new("ABC", &mut matcher);
        add(&mut ranking, 1, "a-b-c");
        for id in 2..250 {
            add(&mut ranking, id, "outside_abc");
        }
        add(&mut ranking, 1000, "abc");
        let ranks: Vec<_> = ranking.finish().collect();
        assert_eq!(ranks.len(), RESULT_LIMIT);
        assert_eq!(&ranks[..3], [1000, 2, 3]);
        assert!(!ranks.contains(&1));
        let mut ranking = Ranking::new("ABC", &mut matcher);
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
            Arc::new([
                Entry::new(report.clone(), "Report.txt".into(), EntryKind::File),
                Entry::new("current/Notes".into(), "Notes".into(), EntryKind::Directory),
            ]),
        );
        let event = results
            .recv_timeout(Duration::from_secs(5))
            .expect("the worker must return a folder search result");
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
        search.request_recursive(key, 5, "report".into(), root.clone());
        let event = results
            .recv_timeout(Duration::from_secs(5))
            .expect("recursive response");
        assert_eq!(event.key, key);
        assert_eq!(event.query_generation, 5);
        assert!(event.warning.is_none());
        assert_eq!(event.entries[0].path, nested);
        assert_eq!(event.entries.len(), 1);
        search.request_recursive(key, 6, "report".into(), child.join("missing"));
        let event = results
            .recv_timeout(Duration::from_secs(5))
            .expect("failure response");
        fs::remove_file(nested).unwrap();
        fs::remove_dir(child).unwrap();
        fs::remove_dir(root).unwrap();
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
            source: Source::Listing(Arc::new([Entry::new(
                "file".into(),
                "file".into(),
                EntryKind::File,
            )])),
            cancelled: Arc::new(AtomicBool::new(true)),
        };
        assert!(perform(&request, &mut matcher).is_none());
    }
}

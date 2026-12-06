use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};

use crate::{
    browser::{Entry, RequestKey},
    index::Snapshot,
};

const RESULT_LIMIT: usize = 100;
const QUEUE_CAPACITY: usize = 16;
const DELIVERY_INTERVAL: Duration = Duration::from_millis(25);

pub enum SearchSource {
    Folder(Arc<[Entry]>),
    Index(Arc<Snapshot>),
}

pub struct Event {
    pub key: RequestKey,
    pub query_generation: u64,
    pub entries: Arc<[Entry]>,
}

struct Request {
    key: RequestKey,
    query_generation: u64,
    query: String,
    source: SearchSource,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct SearchState {
    // The view limit bounds the queue, with at most one pending search per view.
    pending: VecDeque<Request>,
    active: HashMap<u64, Arc<AtomicBool>>,
    shutdown: bool,
}

impl SearchState {
    fn cancel(&mut self, view: u64) {
        if let Some(request) = self.active.remove(&view) {
            request.store(true, Ordering::Relaxed);
        }
        self.pending.retain(|request| request.key.view != view);
    }
}

struct Shared {
    state: Mutex<SearchState>,
    available: Condvar,
}

pub struct Search {
    shared: Arc<Shared>,
}

pub fn start() -> (Search, flume::Receiver<Event>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(SearchState::default()),
        available: Condvar::new(),
    });
    let (send, receive) = flume::bounded(QUEUE_CAPACITY);
    let worker = shared.clone();
    thread::spawn(move || work(worker, send));
    (Search { shared }, receive)
}

impl Search {
    pub fn request(
        &self,
        key: RequestKey,
        query_generation: u64,
        query: String,
        source: SearchSource,
    ) {
        let mut state = self.shared.state.lock().unwrap();
        state.cancel(key.view);
        let cancelled = Arc::new(AtomicBool::new(false));
        state.active.insert(key.view, cancelled.clone());
        state.pending.push_back(Request {
            key,
            query_generation,
            query,
            source,
            cancelled,
        });
        self.shared.available.notify_one();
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
        self.shared.available.notify_one();
    }
}

fn next(shared: &Shared) -> Option<Request> {
    let mut state = shared.state.lock().unwrap();
    while !state.shutdown {
        if let Some(request) = state.pending.pop_front() {
            return Some(request);
        }
        state = shared.available.wait(state).unwrap();
    }
    None
}

fn work(shared: Arc<Shared>, sender: flume::Sender<Event>) {
    let mut matcher = Matcher::new(Config::DEFAULT);
    while let Some(request) = next(&shared) {
        let Some(entries) = perform(&request, &mut matcher) else {
            continue;
        };
        let mut event = Event {
            key: request.key,
            query_generation: request.query_generation,
            entries: entries.into(),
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

fn perform(request: &Request, matcher: &mut Matcher) -> Option<Vec<Entry>> {
    if request.cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let query = request.query.trim();
    if query.is_empty() {
        return Some(Vec::new());
    }

    let mut ranking = Ranking::new(query, matcher);
    let entries = match &request.source {
        SearchSource::Folder(entries) => {
            for (id, entry) in entries.iter().enumerate() {
                if request.cancelled.load(Ordering::Relaxed) {
                    return None;
                }
                ranking.insert(id as u64, &entry.name.to_string_lossy());
            }
            ranking
                .finish()
                .filter_map(|id| entries.get(id as usize))
                .cloned()
                .collect()
        }
        SearchSource::Index(snapshot) => {
            for (id, name) in snapshot.candidates() {
                if request.cancelled.load(Ordering::Relaxed) {
                    return None;
                }
                ranking.insert(id, name);
            }
            ranking
                .finish()
                .filter_map(|id| snapshot.entry(id))
                .collect()
        }
    };
    (!request.cancelled.load(Ordering::Relaxed)).then_some(entries)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    tier: u8,
    score: u32,
    // Ties follow the input list or the snapshot's stable entry IDs.
    id: Reverse<u64>,
}

struct Ranking<'a> {
    query: String,
    pattern: Pattern,
    matcher: &'a mut Matcher,
    folded_name: String,
    utf32: Vec<char>,
    best: BinaryHeap<Reverse<Rank>>,
}

impl<'a> Ranking<'a> {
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

    fn insert(&mut self, id: u64, name: &str) {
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
        } else if let Some(score) = self
            .pattern
            .score(Utf32Str::new(name, &mut self.utf32), self.matcher)
        {
            (1, score)
        } else {
            return;
        };

        let ranked = Rank {
            tier,
            score,
            id: Reverse(id),
        };
        if self.best.len() < RESULT_LIMIT {
            self.best.push(Reverse(ranked));
        } else if self.best.peek().is_some_and(|worst| worst.0 < ranked) {
            *self.best.peek_mut().unwrap() = Reverse(ranked);
        }
    }

    fn finish(self) -> impl Iterator<Item = u64> {
        self.best.into_sorted_vec().into_iter().map(
            |Reverse(Rank {
                 id: Reverse(id), ..
             })| id,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use crate::browser::EntryKind;

    #[test]
    fn exact_precedes_substring_then_fuzzy_and_results_are_bounded() {
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut ranking = Ranking::new("ABC", &mut matcher);
        ranking.insert(1, "a-b-c");
        for id in 2..250 {
            ranking.insert(id, "outside_abc");
        }
        ranking.insert(1000, "abc");
        let ranks: Vec<_> = ranking.finish().collect();
        assert_eq!(ranks.len(), RESULT_LIMIT);
        assert_eq!(&ranks[..3], [1000, 2, 3]);
        assert!(!ranks.contains(&1));
        let mut ranking = Ranking::new("ABC", &mut matcher);
        ranking.insert(1, "a-b-c");
        ranking.insert(2, "outside_abc");
        ranking.insert(3, "abc");
        assert_eq!(ranking.finish().collect::<Vec<_>>(), [3, 2, 1]);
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
            source: SearchSource::Folder(Arc::new([Entry {
                path: PathBuf::from("file"),
                name: "file".into(),
                kind: EntryKind::File,
            }])),
            cancelled: Arc::new(AtomicBool::new(true)),
        };
        assert!(perform(&request, &mut matcher).is_none());
    }
}

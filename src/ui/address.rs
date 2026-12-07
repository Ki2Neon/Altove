use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use gpui::{App, Global};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};

use crate::browser::{self, Entry, EntryKind, Lane, ListingOptions};

const LIMIT: usize = 10;
const TREE_DEPTH_LIMIT: usize = 6;
const TREE_DIRECTORY_LIMIT: usize = 512;
const TREE_ENTRY_LIMIT: usize = 20_000;
const TREE_TIME_LIMIT: Duration = Duration::from_millis(350);

pub(super) fn resolve(base: &Path, text: &str) -> Option<PathBuf> {
    let path = Path::new(text);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else if matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(_))
    ) {
        // A drive-relative path such as C:folder has no unambiguous base here.
        None
    } else {
        Some(base.join(path))
    }
}

pub(super) fn parent_and_query<'a>(base: &Path, text: &'a str) -> Option<(PathBuf, &'a str)> {
    if text.is_empty() {
        return None;
    }
    let (parent, query) = text
        .rfind(['\\', '/'])
        .map_or(("", text), |slash| text.split_at(slash + 1));
    // Incomplete UNC server/share paths do not have a filesystem parent to enumerate.
    if text.starts_with(['\\', '/'])
        && text
            .as_bytes()
            .get(1)
            .is_some_and(|byte| matches!(byte, b'\\' | b'/'))
        && !Path::new(parent).is_absolute()
    {
        return None;
    }
    Some((resolve(base, parent)?, query))
}

#[derive(Default)]
pub(super) struct Completion {
    pub generation: u64,
    pub cancel: Option<Arc<AtomicBool>>,
    pub candidates: Vec<Candidate>,
    pub selected: Option<usize>,
    pub filled: Option<(String, PathBuf)>,
}

impl Completion {
    pub fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.candidates.clear();
        self.selected = None;
    }

    pub fn resolve(&self, base: &Path, text: &str) -> Option<PathBuf> {
        if let Some((prefix, path)) = self.filled.as_ref()
            && let Some(rest) = text.strip_prefix(prefix)
        {
            return resolve(path, rest);
        }
        resolve(base, text)
    }

    pub fn update_candidates(&mut self, mut candidates: Vec<Candidate>) {
        self.selected = self.selected.and_then(|index| {
            let selected = self.candidates.get(index)?;
            if let Some(position) = candidates
                .iter()
                .position(|item| item.path == selected.path)
            {
                return Some(position);
            }
            // A late tree batch must not silently change the target of the next Enter.
            candidates.truncate(LIMIT - 1);
            let index = index.min(candidates.len());
            candidates.insert(index, selected.clone());
            Some(index)
        });
        self.candidates = candidates;
    }

    pub fn parent_and_query<'a>(&self, base: &Path, text: &'a str) -> Option<(PathBuf, &'a str)> {
        if let Some((prefix, path)) = self.filled.as_ref()
            && let Some(rest) = text.strip_prefix(prefix)
        {
            return if rest.is_empty() {
                Some((path.clone(), ""))
            } else {
                parent_and_query(path, rest)
            };
        }
        parent_and_query(base, text)
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        self.invalidate();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Candidate {
    relative: PathBuf,
    path: PathBuf,
    pub directory: bool,
}

impl Candidate {
    pub fn destination(&self) -> &Path {
        if self.directory {
            &self.path
        } else {
            self.path.parent().expect("enumerated file has a parent")
        }
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    }

    pub fn relative_parent(&self) -> Option<String> {
        self.relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| parent.to_string_lossy().into_owned())
    }
}

pub(super) struct Batch {
    pub candidates: Vec<Candidate>,
    pub finished: bool,
}

pub(super) struct Request {
    pub parent: PathBuf,
    pub query: String,
    pub priority_paths: Vec<PathBuf>,
    pub options: ListingOptions,
    pub cancel: Arc<AtomicBool>,
    pub response: flume::Sender<Batch>,
}

impl Request {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

struct Queue<T> {
    sender: flume::Sender<T>,
    discard: flume::Receiver<T>,
}

impl<T> Clone for Queue<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            discard: self.discard.clone(),
        }
    }
}

impl<T: Send + 'static> Queue<T> {
    fn new() -> Self {
        let (sender, discard) = flume::bounded(8);
        Self { sender, discard }
    }

    fn enqueue(&self, request: T) {
        if let Err(flume::TrySendError::Full(request)) = self.sender.try_send(request) {
            // An older request should not prevent more recent input from being handled.
            let _ = self.discard.try_recv();
            let _ = self.sender.try_send(request);
        }
    }

    fn work(&self, mut handle: impl FnMut(T) + Send + 'static) {
        let receiver = self.discard.clone();
        std::thread::spawn(move || {
            while let Ok(request) = receiver.recv() {
                handle(request);
            }
        });
    }
}

struct Workers {
    local: Queue<Request>,
    remote: Queue<Request>,
    classify: Queue<Request>,
    system_drive: Option<u8>,
}

impl Global for Workers {}

pub(super) fn enqueue(request: Request, app: &mut App) {
    if !app.has_global::<Workers>() {
        let local = completion_lane();
        let remote = completion_lane();
        let classify = Queue::new();
        let classified_local = local.clone();
        let classified_remote = remote.clone();
        classify.work(move |request: Request| {
            if request.cancelled() {
                return;
            }
            let queue = if browser::classify_path(&request.parent) == Lane::Remote {
                &classified_remote
            } else {
                &classified_local
            };
            queue.enqueue(request);
        });
        let system_drive = std::env::var_os("SystemDrive")
            .as_deref()
            .and_then(|drive| browser::drive_letter(Path::new(drive)));
        app.set_global(Workers {
            local,
            remote,
            classify,
            system_drive,
        });
    }
    let workers = app.global::<Workers>();
    let queue = match browser::route(&request.parent, workers.system_drive) {
        Lane::Local => &workers.local,
        Lane::Remote => &workers.remote,
        Lane::Classify => &workers.classify,
    };
    queue.enqueue(request);
}

fn completion_lane() -> Queue<Request> {
    let tree = Queue::new();
    let mut matcher = Matcher::new(Config::DEFAULT);
    tree.work(move |job: TreeRequest| {
        let TreeRequest {
            request,
            mut best,
            pending,
        } = job;
        complete_tree(&request, &mut matcher, &mut best, pending);
        if !request.cancelled() {
            let _ = request.response.try_send(Batch {
                candidates: best.finish(),
                finished: true,
            });
        }
    });
    let direct = Queue::new();
    let mut matcher = Matcher::new(Config::DEFAULT);
    direct.work(move |request: Request| {
        if request.cancelled() {
            return;
        }
        let (best, pending) = complete_direct(&request, &mut matcher);
        if request.cancelled() {
            return;
        }
        let finished = pending.is_empty();
        let initial = Batch {
            candidates: best.matches.iter().map(|item| item.1.clone()).collect(),
            finished,
        };
        if request.response.try_send(initial).is_ok() && !finished {
            tree.enqueue(TreeRequest {
                request,
                best,
                pending,
            });
        }
    });
    direct
}

#[derive(Default)]
struct PendingDirectories {
    preferred: VecDeque<(PathBuf, usize)>,
    others: VecDeque<(PathBuf, usize)>,
    opened: usize,
}

impl PendingDirectories {
    fn push(&mut self, path: PathBuf, depth: usize, priority_paths: &[PathBuf]) {
        if priority_paths.iter().any(|hint| hint.starts_with(&path)) {
            self.preferred.push_back((path, depth));
        } else if self.others.len() < TREE_DIRECTORY_LIMIT {
            self.others.push_back((path, depth));
        }
    }

    fn pop(&mut self) -> Option<(PathBuf, usize)> {
        if self.opened == TREE_DIRECTORY_LIMIT {
            return None;
        }
        let next = self
            .preferred
            .pop_front()
            .or_else(|| self.others.pop_front())?;
        self.opened += 1;
        Some(next)
    }

    fn is_empty(&self) -> bool {
        self.preferred.is_empty() && self.others.is_empty()
    }
}

struct TreeRequest {
    request: Request,
    best: Ranking,
    pending: PendingDirectories,
}

type Rank = ((u8, u32), usize, String);

struct Ranking {
    query: String,
    pattern: Pattern,
    matches: Vec<(Rank, Candidate)>,
    utf32: Vec<char>,
}

impl Ranking {
    fn new(query: &str) -> Self {
        Self {
            query: query.trim().to_lowercase(),
            pattern: Pattern::new(
                query.trim(),
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
            ),
            matches: Vec::with_capacity(LIMIT + 1),
            utf32: Vec::new(),
        }
    }

    fn consider(&mut self, root: &Path, entry: &Entry, matcher: &mut Matcher) {
        let directory = entry.kind == EntryKind::Directory;
        if !directory && (self.query.is_empty() || entry.kind != EntryKind::File) {
            return;
        }
        let relative = entry.path.strip_prefix(root).unwrap_or(&entry.path);
        let depth = relative.components().count();
        let name = entry.name.to_string_lossy();
        let folded = name.to_lowercase();
        let displayed_path = relative.to_string_lossy();
        let folded_path = displayed_path.to_lowercase();
        let rank = if self.query.is_empty() || folded == self.query {
            (0, 0)
        } else if folded.starts_with(&self.query) {
            (1, 0)
        } else if folded.contains(&self.query) {
            (2, 0)
        } else if depth > 1
            && self.query.split_whitespace().count() > 1
            && self
                .query
                .split_whitespace()
                .all(|term| folded_path.contains(term))
        {
            (3, 0)
        } else if let Some(score) = self
            .pattern
            .score(Utf32Str::new(&name, &mut self.utf32), matcher)
        {
            (4, u32::MAX - score)
        } else {
            if depth == 1 {
                return;
            }
            let Some(score) = self
                .pattern
                .score(Utf32Str::new(&displayed_path, &mut self.utf32), matcher)
            else {
                return;
            };
            (5, u32::MAX - score)
        };
        let rank = (rank, depth, folded_path);
        let candidate = Candidate {
            relative: relative.to_path_buf(),
            path: entry.path.clone(),
            directory,
        };
        let position = self.matches.partition_point(|(existing_rank, existing)| {
            (existing_rank, existing) < (&rank, &candidate)
        });
        if position < LIMIT {
            self.matches.insert(position, (rank, candidate));
            self.matches.truncate(LIMIT);
        }
    }

    fn finish(self) -> Vec<Candidate> {
        self.matches.into_iter().map(|(_, path)| path).collect()
    }
}

fn complete_direct(request: &Request, matcher: &mut Matcher) -> (Ranking, PendingDirectories) {
    let mut best = Ranking::new(&request.query);
    let mut pending = PendingDirectories::default();
    let Ok(entries) = fs::read_dir(&request.parent) else {
        return (best, pending);
    };
    let search_tree = !best.query.is_empty();
    for item in entries {
        if request.cancelled() {
            break;
        }
        let Ok(entry) = item.and_then(|item| Entry::from_dir_entry(&item)) else {
            continue;
        };
        if !request.options.is_visible(&entry) {
            continue;
        }
        best.consider(&request.parent, &entry, matcher);
        if search_tree && entry.kind == EntryKind::Directory && !entry.metadata.is_reparse_point() {
            pending.push(entry.path, 1, &request.priority_paths);
        }
    }
    (best, pending)
}

fn root_can_recurse(root: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;

    fs::symlink_metadata(root)
        .is_ok_and(|metadata| metadata.file_attributes() & browser::REPARSE_POINT == 0)
}

fn complete_tree(
    request: &Request,
    matcher: &mut Matcher,
    best: &mut Ranking,
    mut pending: PendingDirectories,
) {
    if request.cancelled() || !root_can_recurse(&request.parent) {
        return;
    }
    let deadline = Instant::now() + TREE_TIME_LIMIT;
    let mut visited_entries = 0;
    while let Some((path, depth)) = pending.pop() {
        if request.cancelled() || Instant::now() >= deadline {
            return;
        }
        let Ok(entries) = fs::read_dir(path) else {
            continue;
        };
        for item in entries {
            if request.cancelled()
                || visited_entries >= TREE_ENTRY_LIMIT
                || Instant::now() >= deadline
            {
                return;
            }
            visited_entries += 1;
            let Ok(entry) = item.and_then(|item| Entry::from_dir_entry(&item)) else {
                continue;
            };
            if !request.options.is_visible(&entry) {
                continue;
            }
            best.consider(&request.parent, &entry, matcher);
            if depth + 1 < TREE_DEPTH_LIMIT
                && entry.kind == EntryKind::Directory
                && !entry.metadata.is_reparse_point()
            {
                pending.push(entry.path, depth + 1, &request.priority_paths);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("altove-completion-{}-{stamp}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn request(&self, query: &str) -> Request {
            Request {
                parent: self.0.clone(),
                query: query.into(),
                priority_paths: Vec::new(),
                options: ListingOptions::default(),
                cancel: Arc::new(AtomicBool::new(false)),
                response: flume::bounded(1).0,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn completion_uses_only_the_last_segment_of_a_resolved_parent() {
        let base = Path::new(r"C:\base");
        assert_eq!(
            parent_and_query(base, r"child\nlp"),
            Some((base.join("child"), "nlp"))
        );
        assert_eq!(
            parent_and_query(base, r"C:\"),
            Some((PathBuf::from(r"C:\"), ""))
        );
        assert_eq!(
            parent_and_query(base, r"\\server\share\ch"),
            Some((PathBuf::from(r"\\server\share\"), "ch"))
        );
        assert!(parent_and_query(base, r"\\server\").is_none());
        assert!(resolve(base, "C:ambiguous").is_none());
    }

    #[test]
    fn direct_completion_keeps_name_ranking_and_result_limit() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        for name in [
            "np",
            "np-prefix",
            "a-np-middle",
            "navigation pane",
            "elsewhere",
        ] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::create_dir(root.join("elsewhere").join("np-nested")).unwrap();
        fs::write(root.join("np-file.txt"), []).unwrap();
        let request = fixture.request("np");
        let mut matcher = Matcher::new(Config::DEFAULT);
        let names = complete_direct(&request, &mut matcher)
            .0
            .finish()
            .iter()
            .map(Candidate::name)
            .collect::<Vec<_>>();
        for index in 0..LIMIT {
            fs::create_dir(root.join(format!("np-{index}"))).unwrap();
        }
        let bounded = complete_direct(&request, &mut matcher).0.finish();
        assert_eq!(
            names,
            [
                "np",
                "np-file.txt",
                "np-prefix",
                "a-np-middle",
                "navigation pane"
            ]
        );
        assert_eq!(bounded.len(), LIMIT);
        let (all, pending) = complete_direct(&fixture.request(" "), &mut matcher);
        assert!(all.finish().iter().all(|item| item.directory));
        assert!(pending.is_empty());
    }

    #[test]
    fn descendant_terms_match_across_components_and_files_target_their_parent() {
        let fixture = Fixture::new();
        let documents = fixture.0.join(r"Users\Altove\Documents");
        fs::create_dir_all(&documents).unwrap();
        fs::write(documents.join("report.txt"), []).unwrap();
        let mut matcher = Matcher::new(Config::DEFAULT);

        let mut request = fixture.request("user doc");
        request.priority_paths.push(documents.clone());
        let (mut best, pending) = complete_direct(&request, &mut matcher);
        assert!(best.matches.is_empty());
        complete_tree(&request, &mut matcher, &mut best, pending);
        let candidates = best.finish();
        assert_eq!(candidates[0].destination(), documents);
        assert!(candidates[0].directory);
        assert_eq!(
            candidates[0].relative_parent().as_deref(),
            Some(r"Users\Altove")
        );

        let request = fixture.request("user report");
        let (mut best, pending) = complete_direct(&request, &mut matcher);
        complete_tree(&request, &mut matcher, &mut best, pending);
        let candidates = best.finish();
        assert_eq!(candidates[0].name(), "report.txt");
        assert!(!candidates[0].directory);
        assert_eq!(candidates[0].destination(), documents);
    }

    #[test]
    fn descendant_walk_stops_at_six_levels_and_honors_cancellation() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.0.join(r"a\b\c\d\e\level-six\level-seven")).unwrap();
        let request = fixture.request("level");
        let mut matcher = Matcher::new(Config::DEFAULT);
        let (mut best, pending) = complete_direct(&request, &mut matcher);
        complete_tree(&request, &mut matcher, &mut best, pending);
        assert_eq!(
            best.finish()
                .iter()
                .map(Candidate::name)
                .collect::<Vec<_>>(),
            ["level-six"]
        );

        let (mut best, pending) = complete_direct(&request, &mut matcher);
        request.cancel.store(true, Ordering::Relaxed);
        complete_tree(&request, &mut matcher, &mut best, pending);
        assert!(best.finish().is_empty());
    }

    #[test]
    fn descendant_directory_budget_includes_preferred_paths() {
        let mut pending = PendingDirectories::default();
        for index in 0..=TREE_DIRECTORY_LIMIT {
            pending.push(format!("folder-{index}").into(), 1, &[]);
        }
        let preferred = PathBuf::from("preferred");
        pending.push(preferred.clone(), 1, std::slice::from_ref(&preferred));

        assert_eq!(pending.pop(), Some((preferred, 1)));
        for index in 0..TREE_DIRECTORY_LIMIT - 1 {
            assert_eq!(pending.pop(), Some((format!("folder-{index}").into(), 1)));
        }
        assert!(pending.pop().is_none());
    }

    #[test]
    fn late_results_preserve_the_selected_path_even_at_capacity() {
        let item = |name: &str| Candidate {
            relative: name.into(),
            path: Path::new(r"C:\base").join(name),
            directory: true,
        };
        let selected = item("chosen");
        let mut completion = Completion {
            generation: 0,
            cancel: None,
            candidates: vec![item("other"), selected.clone()],
            selected: Some(1),
            filled: None,
        };
        completion.update_candidates(vec![selected.clone(), item("other")]);
        assert_eq!(completion.selected, Some(0));
        completion.update_candidates((0..LIMIT).map(|i| item(&format!("other-{i}"))).collect());
        assert_eq!(completion.candidates.len(), LIMIT);
        assert_eq!(
            completion.candidates[completion.selected.unwrap()],
            selected
        );
    }
}

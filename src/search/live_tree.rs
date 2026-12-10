use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use super::{
    Coverage, Entry, EntryKind, ListingOptions, MatchPlan, Outcome, Reporter, Request, Target, Top,
    TreeReadIssues, catalogue,
    local_directory::{self, ChildPaths, DirectoryName},
    rows::{DirectoryListing, ListingBuilder},
};

const PAGE_ROWS: usize = 128;
const PAGE_DEPTH: usize = 16;
const PAGE_BYTES: usize = 64 * 1024;

type Priority = (u8, u32, Reverse<Box<[usize]>>);
type Best = Top<Entry, Priority>;

pub(super) fn rank(
    request: &Request,
    plan: &MatchPlan,
    root: &Path,
    options: ListingOptions,
    pool: &rayon::ThreadPool,
    allow_preview: bool,
    report: &mut Reporter<'_>,
) -> Option<Outcome> {
    if request.cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let first = match Folder::open(root.to_owned()) {
        Ok(folder) => folder,
        Err(error) => {
            return Some(Outcome {
                coverage: Coverage::unavailable(root, &error),
                ..Outcome::default()
            });
        }
    };
    let (preview, updates) = flume::bounded(1);
    let slots = pool
        .current_num_threads()
        .saturating_mul(2)
        .min((super::index_memory_limits().catalogue / (PAGE_BYTES * PAGE_DEPTH * 2)).max(1));
    let search = Search {
        request,
        plan,
        root,
        options,
        slots: AtomicUsize::new(slots.saturating_sub(1)),
        processed: AtomicUsize::new(0),
        preview,
        showed_preview: AtomicBool::new(!allow_preview),
        complete: Mutex::new((Best::new(), TreeReadIssues::default())),
        disk: catalogue::PackedDiskStream::start(root, options),
        #[cfg(feature = "search-perf")]
        workers: (0..pool.current_num_threads())
            .map(|_| AtomicBool::new(false))
            .collect(),
    };
    let (finished, done) = flume::bounded::<()>(0);
    thread::scope(|threads| {
        threads.spawn(|| {
            pool.scope(|scope| search.branch(first, Vec::new(), scope));
            drop(finished);
        });
        loop {
            let finished = flume::Selector::new()
                .recv(&updates, |entry| {
                    if let Ok(entry) = entry {
                        report.batch(|| Outcome {
                            entries: vec![entry],
                            ..Outcome::default()
                        });
                    }
                    false
                })
                .recv(&done, |_| true)
                .wait_timeout(super::DELIVERY_INTERVAL)
                .unwrap_or(false);
            (report.progress)(search.processed.load(Ordering::Relaxed));
            if finished {
                break;
            }
        }
    });
    if request.cancelled.load(Ordering::Relaxed) {
        return None;
    }
    #[cfg(feature = "search-perf")]
    if super::search_performance_trace() {
        let processed = search.processed.load(Ordering::Relaxed);
        let workers = search
            .workers
            .iter()
            .filter(|mark| mark.load(Ordering::Relaxed))
            .count();
        eprintln!("altove_perf search_live_tree {processed} {workers} {slots}");
    }
    let (best, issues) = search.complete.into_inner().unwrap();
    let coverage = issues.finish();
    if let Some(disk) = search.disk {
        disk.finish(coverage.is_partial());
    }
    Some(Outcome {
        entries: best.finish().collect(),
        coverage,
        ..Outcome::default()
    })
}

struct Search<'a> {
    request: &'a Request,
    plan: &'a MatchPlan,
    root: &'a Path,
    options: ListingOptions,
    slots: AtomicUsize,
    processed: AtomicUsize,
    preview: flume::Sender<Entry>,
    showed_preview: AtomicBool,
    complete: Mutex<(Best, TreeReadIssues)>,
    disk: Option<catalogue::PackedDiskStream>,
    #[cfg(feature = "search-perf")]
    workers: Vec<AtomicBool>,
}

impl Search<'_> {
    fn branch<'scope>(
        &'scope self,
        first: Folder,
        mut order: Vec<usize>,
        scope: &rayon::Scope<'scope>,
    ) {
        #[cfg(feature = "search-perf")]
        if let Some(worker) = rayon::current_thread_index() {
            self.workers[worker].store(true, Ordering::Relaxed);
        }
        let frame = |folder| Frame::new(folder, self.request.spec.target, self.root);
        let mut stack = vec![frame(first)];
        let mut matcher = self.plan.matcher();
        let mut best = None::<Best>;
        let mut issues = TreeReadIssues::default();
        while !self.request.cancelled.load(Ordering::Relaxed) {
            let depth = order.len();
            let count = if stack.len() <= PAGE_DEPTH {
                PAGE_ROWS
            } else {
                1
            };
            let Some(current) = stack.last_mut() else {
                break;
            };
            if current.page.is_none() {
                match current
                    .folder
                    .page(self.options, count, &self.request.cancelled)
                {
                    Ok(Some(page)) => {
                        self.processed.fetch_add(page.len(), Ordering::Relaxed);
                        if let Some(writer) = &self.disk {
                            writer.record(&page);
                        }
                        current.page = Some(page);
                    }
                    next => {
                        if let Err(error) = next {
                            if depth == 0 {
                                issues.record_failure(&error);
                            } else {
                                issues.record(&error);
                            }
                        }
                        stack.pop();
                        order.pop();
                        continue;
                    }
                }
            }
            let page = current.page.as_ref().unwrap();
            let entry = page.get(current.offset).unwrap();
            let child = (entry.kind() == EntryKind::Directory
                && entry.attributes() & crate::browser::REPARSE_POINT == 0)
                .then(|| entry.directory_path().unwrap());
            order.push(current.ordinal);
            current.ordinal += 1;
            let score = self
                .request
                .spec
                .filter
                .matches(entry)
                .then(|| {
                    let name = entry.name().to_string_lossy();
                    if let Some(path) = &mut current.relative_prefix {
                        let prefix = path.len();
                        path.push_str(&name);
                        let score = matcher.score(path);
                        path.truncate(prefix);
                        score
                    } else {
                        matcher.score(&name)
                    }
                })
                .flatten();
            if let Some((tier, score)) = score {
                let priority = (tier, score, Reverse(order.as_slice()));
                let best = best.get_or_insert_with(Best::new);
                if best.len() < super::RESULT_LIMIT
                    || best.best.peek().is_some_and(|worst| {
                        let (tier, score, Reverse(order)) = &worst.0.rank;
                        (*tier, *score, Reverse(order.as_ref())) < priority
                    })
                {
                    let entry = entry.to_entry();
                    if !self.showed_preview.swap(true, Ordering::Relaxed) {
                        let _ = self.preview.try_send(entry.clone());
                    }
                    best.insert((tier, score, Reverse(order.as_slice().into())), entry);
                }
            }
            let child = child.map(Path::to_owned);
            current.offset += 1;
            if current.offset == page.len() {
                current.page = None;
                current.offset = 0;
            }
            if let Some(path) = child {
                if self.reserve_slot() {
                    let child_order = order.clone();
                    scope.spawn(move |scope| {
                        let _slot = Slot(&self.slots);
                        if self.request.cancelled.load(Ordering::Relaxed) {
                            return;
                        }
                        match Folder::open(path) {
                            Ok(folder) => self.branch(folder, child_order, scope),
                            Err(error) => self.complete.lock().unwrap().1.record(&error),
                        }
                    });
                } else {
                    match Folder::open(path) {
                        Ok(folder) => {
                            stack.push(frame(folder));
                            continue;
                        }
                        Err(error) => issues.record(&error),
                    }
                }
            }
            order.pop();
        }
        let mut complete = self.complete.lock().unwrap();
        if let Some(best) = best {
            for Reverse(item) in best.best {
                complete.0.insert(item.rank, item.value);
            }
        }
        complete.1.merge(issues);
    }

    fn reserve_slot(&self) -> bool {
        self.slots
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |slots| {
                slots.checked_sub(1)
            })
            .is_ok()
    }
}

struct Slot<'a>(&'a AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

struct Frame {
    folder: Folder,
    relative_prefix: Option<String>,
    page: Option<Arc<DirectoryListing>>,
    offset: usize,
    ordinal: usize,
}

impl Frame {
    fn new(folder: Folder, target: Target, root: &Path) -> Self {
        let relative_prefix = (target == Target::Path).then(|| {
            let mut path = super::path_text(&folder.path, Some(root)).into_owned();
            if !path.is_empty() && !path.ends_with(std::path::MAIN_SEPARATOR) {
                path.push(std::path::MAIN_SEPARATOR);
            }
            path
        });
        Self {
            folder,
            relative_prefix,
            page: None,
            offset: 0,
            ordinal: 0,
        }
    }
}

struct Folder {
    path: PathBuf,
    directory: local_directory::LocalDirectory,
    pending_error: Option<std::io::Error>,
}

impl Folder {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        Ok(Self {
            directory: local_directory::read(&path)?,
            path,
            pending_error: None,
        })
    }

    fn page(
        &mut self,
        options: ListingOptions,
        count: usize,
        cancelled: &AtomicBool,
    ) -> std::io::Result<Option<Arc<DirectoryListing>>> {
        if let Some(error) = self.pending_error.take() {
            return Err(error);
        }
        let cache = catalogue::cache_dir()
            .filter(|cache| catalogue::listing_can_contain_cache(&self.path, cache))
            .map(|cache| (cache, ChildPaths::new(&self.path)));
        let mut builder = ListingBuilder::with_capacity(&self.path, count.min(16));
        while builder.len() < count && !cancelled.load(Ordering::Relaxed) {
            let row = self.directory.map_next(|row| {
                if options.is_visible_attributes(row.metadata.attributes)
                    && !cache.as_ref().is_some_and(|(excluded, parent)| {
                        row.kind == EntryKind::Directory
                            && match &row.name {
                                DirectoryName::Os(name) => parent.join(name).starts_with(excluded),
                                #[cfg(windows)]
                                DirectoryName::Wide(name) => {
                                    use std::os::windows::ffi::OsStringExt;
                                    parent
                                        .join(&std::ffi::OsString::from_wide(name))
                                        .starts_with(excluded)
                                }
                            }
                    })
                {
                    builder
                        .push(row)
                        .ok_or_else(|| std::io::Error::other("検索ページが大きすぎます"))?;
                }
                Ok(())
            });
            match row {
                Some(Ok(Ok(()))) if builder.memory() > PAGE_BYTES => break,
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(error)) | Err(error)) => {
                    self.pending_error = Some(error);
                    break;
                }
                None => return Ok((builder.len() != 0).then(|| builder.finish())),
            }
        }
        if builder.len() != 0 {
            Ok(Some(builder.finish()))
        } else if let Some(error) = self.pending_error.take() {
            Err(error)
        } else {
            Ok(None)
        }
    }
}

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui::{App, Global};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};

use crate::browser::{self, Entry, EntryKind, Lane, ListingOptions};

const LIMIT: usize = 10;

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
    pub candidates: Vec<PathBuf>,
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

pub(super) struct Request {
    pub parent: PathBuf,
    pub query: String,
    pub options: ListingOptions,
    pub cancel: Arc<AtomicBool>,
    pub response: flume::Sender<Vec<PathBuf>>,
}

#[derive(Clone)]
struct Queue {
    sender: flume::Sender<Request>,
    discard: flume::Receiver<Request>,
}

impl Queue {
    fn new() -> Self {
        let (sender, discard) = flume::bounded(8);
        Self { sender, discard }
    }

    fn enqueue(&self, request: Request) {
        if let Err(flume::TrySendError::Full(request)) = self.sender.try_send(request) {
            // An older request should not prevent more recent input from being handled.
            let _ = self.discard.try_recv();
            let _ = self.sender.try_send(request);
        }
    }

    fn work(&self, mut handle: impl FnMut(Request) + Send + 'static) {
        let receiver = self.discard.clone();
        std::thread::spawn(move || {
            while let Ok(request) = receiver.recv() {
                if !request.cancel.load(Ordering::Relaxed) {
                    handle(request);
                }
            }
        });
    }
}

struct Workers {
    local: Queue,
    remote: Queue,
    classify: Queue,
    system_drive: Option<u8>,
}

impl Global for Workers {}

pub(super) fn enqueue(request: Request, app: &mut App) {
    if !app.has_global::<Workers>() {
        let local = Queue::new();
        let remote = Queue::new();
        let classify = Queue::new();
        for queue in [&local, &remote] {
            let mut matcher = Matcher::new(Config::DEFAULT);
            queue.work(move |request| {
                let paths = complete(&request, &mut matcher);
                let _ = request.response.try_send(paths);
            });
        }
        let classified_local = local.clone();
        let classified_remote = remote.clone();
        classify.work(move |request| {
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

fn complete(request: &Request, matcher: &mut Matcher) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(&request.parent) else {
        return Vec::new();
    };
    let query = request.query.to_lowercase();
    let pattern = Pattern::new(
        &request.query,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    let mut best = Vec::with_capacity(LIMIT + 1);
    let mut utf32 = Vec::new();
    for item in entries {
        if request.cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(entry) = item.and_then(|item| Entry::from_dir_entry(&item)) else {
            continue;
        };
        if entry.kind != EntryKind::Directory || !request.options.is_visible(&entry) {
            continue;
        }
        let name = entry.name.to_string_lossy();
        let folded = name.to_lowercase();
        let rank = if query.is_empty() || folded == query {
            (0, 0)
        } else if folded.starts_with(&query) {
            (1, 0)
        } else if folded.contains(&query) {
            (2, 0)
        } else if let Some(score) = pattern.score(Utf32Str::new(&name, &mut utf32), matcher) {
            (3, u32::MAX - score)
        } else {
            continue;
        };
        let candidate = (rank, folded, entry.path);
        let position = best.partition_point(|item| item < &candidate);
        if position < LIMIT {
            best.insert(position, candidate);
            best.truncate(LIMIT);
        }
    }
    best.into_iter().map(|(_, _, path)| path).collect()
}

pub(super) fn label(path: &Path) -> String {
    path.file_name()
        .unwrap_or_else(|| OsStr::new(""))
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn completion_ranks_only_direct_folders_and_limits_results() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("altove-completion-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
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
        let (response, _) = flume::bounded(1);
        let request = Request {
            parent: root.clone(),
            query: "np".into(),
            options: ListingOptions::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            response,
        };
        let mut matcher = Matcher::new(Config::DEFAULT);
        let names = complete(&request, &mut matcher)
            .iter()
            .map(|path| label(path))
            .collect::<Vec<_>>();
        for index in 0..LIMIT {
            fs::create_dir(root.join(format!("np-{index}"))).unwrap();
        }
        let bounded = complete(&request, &mut matcher);
        request.cancel.store(true, Ordering::Relaxed);
        let cancelled = complete(&request, &mut matcher);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(names, ["np", "np-prefix", "a-np-middle", "navigation pane"]);
        assert_eq!(bounded.len(), LIMIT);
        assert!(cancelled.is_empty());
    }
}

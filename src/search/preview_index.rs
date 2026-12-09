use std::{
    borrow::Cow,
    collections::HashSet,
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use super::{
    Entry, EntryKind, Event, ListingOptions, MatchPlan, Options, Outcome, Rank, Request, RowOrder,
    Source, Target, Top, catalogue, completion, disk_index, entry_text, mft, mft_preview_enabled,
    name_index, open_tree_directory, path_query, tree_folder, visible_tree_entry,
};

const PREVIEW_TIME: Duration = Duration::from_secs(2);
const SAVED_BEFORE_MFT: Duration = Duration::from_millis(200);
const MAX_LIVE_CHECKS: usize = 256;

struct Job {
    request: Request,
    output: flume::Sender<Event>,
    live_pending: Arc<Mutex<bool>>,
    disk_revision: u64,
    saved: bool,
    mft: bool,
}

impl Job {
    fn active(&self) -> bool {
        !self.request.cancelled.load(Ordering::Relaxed)
            && self.disk_revision == disk_index::revision()
            && ((self.saved && disk_index::enabled()) || (self.mft && mft_preview_enabled()))
    }

    fn publish(&self, entries: Vec<Entry>) -> bool {
        let live_pending = self.live_pending.lock().unwrap();
        *live_pending
            && self.active()
            && self
                .output
                .try_send(Event::DiskBatch(completion(
                    &self.request,
                    Outcome {
                        entries,
                        ..Outcome::default()
                    },
                )))
                .is_ok()
    }
}

struct PreviewBatch<'a> {
    job: &'a Job,
    top: Top<Entry>,
    first_published: bool,
}

impl<'a> PreviewBatch<'a> {
    fn new(job: &'a Job) -> Self {
        Self {
            job,
            top: Top::new(),
            first_published: false,
        }
    }

    fn insert(&mut self, rank: Rank, entry: Entry) {
        if !self.first_published {
            self.first_published = self.job.publish(vec![entry.clone()]);
        }
        self.top.insert(rank, entry);
    }

    fn finish(self) {
        if !self.top.is_empty() && (!self.first_published || self.top.len() > 1) {
            self.job.publish(self.top.finish().collect());
        }
    }
}

type Jobs = (flume::Sender<Job>, flume::Receiver<Job>);

static JOBS: LazyLock<Option<Jobs>> = LazyLock::new(|| {
    let (sender, receiver) = flume::bounded::<Job>(1);
    let worker = receiver.clone();
    thread::Builder::new()
        .name("altove-search-disk-preview".into())
        .spawn(move || {
            while let Ok(job) = worker.recv() {
                render_candidate_batch(job);
            }
        })
        .ok()?;
    Some((sender, receiver))
});

pub(super) struct Pending(Arc<Mutex<bool>>);

impl Pending {
    pub(super) fn stop(&self) {
        *self.0.lock().unwrap() = false;
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn schedule(
    request: &Request,
    output: &flume::Sender<Event>,
    saved: bool,
    mft: bool,
) -> Option<Pending> {
    let (sender, receiver) = JOBS.as_ref()?;
    let pending = Arc::new(Mutex::new(true));
    let job = Job {
        request: request.clone(),
        output: output.clone(),
        live_pending: pending.clone(),
        disk_revision: disk_index::revision(),
        saved,
        mft,
    };
    match sender.try_send(job) {
        Ok(()) => {}
        Err(flume::TrySendError::Full(job)) => {
            let _ = receiver.try_recv();
            sender.try_send(job).ok()?;
        }
        Err(flume::TrySendError::Disconnected(_)) => return None,
    }
    Some(Pending(pending))
}

fn candidate_literal<'a>(query: &'a str, options: Options, plan: &MatchPlan) -> Cow<'a, str> {
    if options.regex {
        Cow::Owned(name_index::preview_literal(query, !options.match_case))
    } else if matches!(plan, MatchPlan::Terms { .. }) {
        // Every successful match contains each term. Choose one without
        // forcing the original query's word order or spacing onto filenames.
        Cow::Borrowed(
            query
                .split_whitespace()
                .max_by_key(|term| term.len())
                .unwrap_or_default(),
        )
    } else {
        Cow::Borrowed(query)
    }
}

fn render_candidate_batch(job: Job) {
    let request = &job.request;
    let Source::Tree { root, options } = &request.source else {
        return;
    };
    let still_pending = || job.active() && *job.live_pending.lock().unwrap();
    if !still_pending() || !catalogue::fixed_drive(root) {
        return;
    }
    let query = request.normalized_query();
    if (query.is_empty() && request.spec.filter.is_empty())
        || (request.spec.target == Target::Path
            && request.options.regex
            && path_query::AnchoredPath::parse(&query, !request.options.match_case).is_some())
    {
        return;
    }
    let Ok(plan) = MatchPlan::new(&query, request.options, request.spec.target) else {
        return;
    };
    let literal = candidate_literal(&query, request.options, &plan);
    let started = Instant::now();
    let deadline = started + PREVIEW_TIME;
    let stop = || Instant::now() >= deadline || !still_pending();
    let mut batch = PreviewBatch::new(&job);
    let mut scan = |from_mft: bool| {
        let phase_stop =
            || stop() || (!from_mft && job.mft && started.elapsed() >= SAVED_BEFORE_MFT);
        if stop() || (from_mft && (literal.is_empty() || batch.first_published)) {
            return;
        }
        let mut mode = plan.matcher();
        let mut seen = HashSet::new();
        let mut checked = 0;
        let mut visit = |relative: PathBuf, identity| {
            let expected = if request.spec.target == Target::Path {
                Some(relative.as_os_str())
            } else {
                relative.file_name()
            };
            // Use the live kind to confirm the match after the name pre-check.
            if let Some(expected) = expected
                && mode
                    .rank_in_order(RowOrder::base(checked), &expected.to_string_lossy(), true)
                    .is_some()
                && seen.insert(relative.clone())
            {
                checked += 1;
                let entry = if from_mft {
                    verify_mft_identified(root, &relative, *options, &phase_stop, identity)
                } else {
                    verify(root, &relative, *options, &phase_stop)
                };
                if let Some(entry) = entry
                    && request.spec.filter.matches(&entry)
                    && let Some(rank) = mode.rank_in_order(
                        RowOrder::base(checked),
                        &entry_text(&entry, request.spec.target, Some(root)),
                        entry.kind == EntryKind::File,
                    )
                {
                    #[cfg(feature = "search-perf")]
                    if from_mft && super::search_performance_trace() {
                        eprintln!(
                            "altove_perf search_mft_verified_path {:016x}",
                            super::ordered_digest(std::slice::from_ref(&entry)),
                        );
                    }
                    if from_mft && !mft::is_elevated() {
                        catalogue::save_mft_hint(
                            root,
                            *options,
                            entry.path.clone(),
                            job.disk_revision,
                        );
                    }
                    batch.insert(rank, entry);
                }
            }
            !phase_stop() && checked < MAX_LIVE_CHECKS && (!from_mft || !batch.first_published)
        };
        if from_mft {
            #[cfg(feature = "search-perf")]
            if super::search_performance_trace() {
                eprintln!("altove_perf search_mft_preview");
            }
            mft::candidates(
                root,
                *options,
                &literal,
                !request.options.match_case,
                phase_stop,
                visit,
            );
        } else {
            let _ = disk_index::candidates(
                root,
                *options,
                request.spec.target,
                &literal,
                phase_stop,
                |relative| visit(relative, None),
            );
        }
    };
    if job.saved {
        scan(false);
    }
    if job.mft && mft_preview_enabled() {
        scan(true);
    }
    batch.finish();
}

pub(super) fn verify(
    root: &Path,
    relative: &Path,
    options: ListingOptions,
    stop: &impl Fn() -> bool,
) -> Option<Entry> {
    verify_with(root, relative, options, stop, |parent, name, _| {
        open_tree_directory(parent)
            .ok()?
            .take_while(|_| !stop())
            .filter_map(Result::ok)
            .find(|item| item.file_name() == name)
            .and_then(|item| Entry::from_dir_entry(&item).ok())
    })
}

pub(super) fn verify_mft_identified(
    root: &Path,
    relative: &Path,
    options: ListingOptions,
    stop: &impl Fn() -> bool,
    identity: Option<(u64, u64)>,
) -> Option<Entry> {
    #[cfg(not(windows))]
    {
        let _ = identity;
        verify(root, relative, options, stop)
    }
    #[cfg(windows)]
    verify_with(root, relative, options, stop, |parent, name, terminal| {
        super::local_directory::find_mft_candidate(
            parent,
            name,
            identity.filter(|_| terminal),
            stop,
        )
    })
}

fn verify_with(
    root: &Path,
    relative: &Path,
    options: ListingOptions,
    stop: &impl Fn() -> bool,
    mut find: impl FnMut(&Path, &std::ffi::OsStr, bool) -> Option<Entry>,
) -> Option<Entry> {
    let mut parent = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        if stop() {
            return None;
        }
        let terminal = components.peek().is_none();
        let entry =
            find(&parent, name, terminal).filter(|entry| visible_tree_entry(entry, options))?;
        if terminal {
            return Some(entry);
        }
        if !tree_folder(&entry) {
            return None;
        }
        parent = entry.path;
    }
    None
}

#[cfg(all(test, windows))]
mod tests {
    use std::{
        fs::{self, OpenOptions},
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
        sync::atomic::AtomicUsize,
        time::{SystemTime, UNIX_EPOCH},
    };

    use windows::{
        Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                FILE_ATTRIBUTE_HIDDEN, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
                SetFileAttributesW,
            },
            System::IO::DeviceIoControl,
        },
        core::PCWSTR,
    };

    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let root = temp.join(format!(
                "altove-preview-{}-{suffix}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Never recurse into a different path if the fixture root changed.
            if fs::canonicalize(&self.0).is_ok_and(|current| current == self.0) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    fn hide(path: &Path) {
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        // Only the fixture entry is modified and the UTF-16 path is terminated.
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN) }.unwrap();
    }

    fn junction(link: &Path, target: &Path) {
        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00a4;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa000_0003;

        let target: Vec<_> = target.as_os_str().encode_wide().collect();
        let print = target.strip_prefix(&[92, 92, 63, 92]).unwrap();
        let substitute: Vec<_> = [92, 63, 63, 92]
            .into_iter()
            .chain(print.iter().copied())
            .collect();
        let substitute_len = u16::try_from(substitute.len() * 2).unwrap();
        let print_len = u16::try_from(print.len() * 2).unwrap();
        let data_len = 8 + substitute_len + 2 + print_len + 2;
        let mut data = IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes().to_vec();
        for value in [
            data_len,
            0,
            0,
            substitute_len,
            substitute_len + 2,
            print_len,
        ] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        for value in substitute
            .into_iter()
            .chain([0])
            .chain(print.iter().copied())
            .chain([0])
        {
            data.extend_from_slice(&value.to_le_bytes());
        }

        fs::create_dir(link).unwrap();
        let directory = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(link)
            .unwrap();
        let mut returned = 0;
        // A directory junction needs write access to this fixture directory.
        // Unlike a symbolic link it does not require the symlink privilege.
        unsafe {
            DeviceIoControl(
                HANDLE(directory.as_raw_handle()),
                FSCTL_SET_REPARSE_POINT,
                Some(data.as_ptr().cast()),
                u32::try_from(data.len()).unwrap(),
                None,
                0,
                Some(&mut returned),
                None,
            )
        }
        .unwrap();
    }

    #[test]
    fn preview_seeds_unordered_terms_with_one_required_word() {
        let query = "Q3\u{3000}報告";
        let options = Options::default();
        let plan = MatchPlan::new(query, options, Target::Name).unwrap();
        assert_eq!(candidate_literal(query, options, &plan), "報告");
        assert!(
            plan.matcher()
                .rank_in_order(RowOrder::base(0), "報告 Q3.txt", true)
                .is_some()
        );

        let options = Options {
            whole_word: true,
            ..options
        };
        let plan = MatchPlan::new(query, options, Target::Name).unwrap();
        assert_eq!(candidate_literal(query, options, &plan), query);
    }

    #[test]
    fn preview_delivers_first_row_before_finishing_ranked_batch() {
        use super::super::{RequestKey, Spec};
        use std::sync::atomic::AtomicBool;

        let (output, events) = flume::bounded(2);
        let job = Job {
            request: Request {
                key: RequestKey {
                    view: 11,
                    generation: 12,
                },
                query_generation: 13,
                query: "hit".into(),
                options: Options::default(),
                spec: Spec::default(),
                listing_root: None,
                source: Source::Listing(Arc::from([])),
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            output,
            live_pending: Arc::new(Mutex::new(true)),
            disk_revision: disk_index::revision(),
            saved: true,
            mft: false,
        };
        let entry = |name: &str| Entry::new(name.into(), name.into(), EntryKind::File);
        let rank = |tier, index| Rank {
            tier,
            score: 0,
            index: std::cmp::Reverse(RowOrder::base(index)),
        };
        let mut batch = PreviewBatch::new(&job);
        batch.insert(rank(2, 0), entry("first-hit"));
        let Event::DiskBatch(first) = events.try_recv().unwrap() else {
            panic!("missing first preview");
        };
        assert_eq!(first.key, job.request.key);
        assert_eq!(first.query_generation, job.request.query_generation);
        assert_eq!(first.entries.as_ref(), &[entry("first-hit")]);

        batch.insert(rank(3, 1), entry("hit"));
        batch.finish();
        let Event::DiskBatch(updated) = events.try_recv().unwrap() else {
            panic!("missing ranked preview");
        };
        assert_eq!(
            updated.entries.as_ref(),
            &[entry("hit"), entry("first-hit")]
        );

        let mut batch = PreviewBatch::new(&job);
        batch.insert(rank(3, 0), entry("hit"));
        batch.finish();
        assert!(matches!(events.try_recv(), Ok(Event::DiskBatch(_))));
        assert!(events.is_empty());

        Pending(job.live_pending.clone()).stop();
        assert!(!job.publish(vec![entry("hit")]));
        assert!(events.is_empty());
    }

    #[test]
    fn preview_rejects_renamed_deleted_and_non_relative_candidates() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let parent = root.join("子");
        fs::create_dir(&parent).unwrap();
        let file = parent.join("新しい.txt");
        fs::write(&file, "new result").unwrap();
        let check = |path: &Path| verify(root, path, ListingOptions::default(), &|| false);
        assert_eq!(check(Path::new(r"子\新しい.txt")).unwrap().path, file);
        assert!(check(Path::new(r"子\削除済み.txt")).is_none());
        assert!(check(Path::new(r"子\..\新しい.txt")).is_none());
        assert!(check(&file).is_none());
        let renamed = parent.join("改名.txt");
        fs::rename(&file, &renamed).unwrap();
        assert!(check(Path::new(r"子\新しい.txt")).is_none());
        assert_eq!(check(Path::new(r"子\改名.txt")).unwrap().path, renamed);
        fs::remove_file(renamed).unwrap();
        assert!(check(Path::new(r"子\改名.txt")).is_none());
    }

    #[test]
    fn preview_rechecks_hidden_ancestors_and_terminal_entries() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let parent = root.join("child");
        let visible = parent.join("visible.txt");
        let hidden = root.join("hidden.txt");
        fs::create_dir(&parent).unwrap();
        fs::write(&visible, "inside").unwrap();
        fs::write(&hidden, "outside").unwrap();
        let ordinary = ListingOptions::default();
        let show_hidden = ListingOptions {
            show_hidden: true,
            ..ordinary
        };
        assert!(verify(root, Path::new(r"child\visible.txt"), ordinary, &|| false).is_some());
        assert!(verify(root, Path::new("hidden.txt"), ordinary, &|| false).is_some());

        hide(&parent);
        hide(&hidden);
        for stale in [Path::new(r"child\visible.txt"), Path::new("hidden.txt")] {
            assert!(verify(root, stale, ordinary, &|| false).is_none());
            assert!(verify(root, stale, show_hidden, &|| false).is_some());
        }
    }

    #[test]
    fn mft_preview_requires_the_current_parent_and_hard_link_identity() {
        use super::super::local_directory::{file_id, mft_scope_identity};

        let fixture = Fixture::new();
        let root = &fixture.0;
        let left = root.join("left");
        let right = root.join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let source = left.join("source.txt");
        let alias = right.join("alias.txt");
        fs::write(&source, "original").unwrap();
        fs::hard_link(&source, &alias).unwrap();
        let source_id = file_id(&source).unwrap();
        let left_id = mft_scope_identity(&left).unwrap().1;
        let right_id = mft_scope_identity(&right).unwrap().1;
        let check = |relative: &str, identity| {
            verify_mft_identified(
                root,
                Path::new(relative),
                ListingOptions::default(),
                &|| false,
                identity,
            )
        };

        assert_eq!(
            check(r"left\source.txt", Some((left_id, source_id)))
                .unwrap()
                .path,
            source
        );
        assert_eq!(
            check(r"right\alias.txt", Some((right_id, source_id)))
                .unwrap()
                .path,
            alias
        );
        assert!(check(r"right\alias.txt", Some((left_id, source_id))).is_none());

        fs::remove_file(&alias).unwrap();
        fs::write(&alias, "replacement").unwrap();
        assert!(check(r"right\alias.txt", Some((right_id, source_id))).is_none());
        assert_eq!(check(r"right\alias.txt", None).unwrap().path, alias);
    }

    #[test]
    fn preview_refuses_to_follow_reparsed_candidate_ancestor() {
        let fixture = Fixture::new();
        let scope = fixture.0.join("scope");
        let outside = fixture.0.join("outside");
        let branch = scope.join("branch");
        let cached = branch.join("result.txt");
        fs::create_dir_all(&branch).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(&cached, "old").unwrap();
        fs::write(outside.join("result.txt"), "outside").unwrap();
        let relative = Path::new(r"branch\result.txt");
        let options = ListingOptions::default();
        assert_eq!(
            verify(&scope, relative, options, &|| false).unwrap().path,
            cached
        );
        assert_eq!(
            verify_mft_identified(&scope, relative, options, &|| false, None)
                .unwrap()
                .path,
            cached
        );

        let branch_identity = super::super::local_directory::mft_scope_identity(&branch);
        assert!(branch_identity.is_some());
        fs::remove_file(&cached).unwrap();
        fs::remove_dir(&branch).unwrap();
        fs::create_dir(&branch).unwrap();
        assert_ne!(
            super::super::local_directory::mft_scope_identity(&branch),
            branch_identity
        );
        fs::remove_dir(&branch).unwrap();
        fs::create_dir(outside.join("nested")).unwrap();
        junction(&branch, &outside);
        assert_eq!(fs::read_to_string(&cached).unwrap(), "outside");
        assert!(verify(&scope, relative, options, &|| false).is_none());
        assert!(verify_mft_identified(&scope, relative, options, &|| false, None).is_none());
        assert!(super::super::local_directory::mft_scope_identity(&branch).is_none());
        assert!(super::super::local_directory::read_mft_candidate(&branch.join("nested")).is_err());
        assert!(
            verify(&scope, Path::new("branch"), options, &|| false)
                .unwrap()
                .metadata
                .is_reparse_point()
        );
        fs::remove_dir(&branch).unwrap();
    }
}

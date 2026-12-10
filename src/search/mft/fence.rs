//! Observe namespace changes independently of the volume journal used in the audit.

use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::search::{
    filtered_watch::{LeafAction, LeafNameChange, Watch},
    local_directory::mft_scope_identity,
};

#[cfg(any(test, feature = "search-perf"))]
use crate::search::filtered_watch::ChangeBatch;

#[cfg(any(test, feature = "search-perf"))]
pub(super) struct Fence {
    watch: Watch,
    scope_identity: (u64, u64),
    invalidated: Arc<AtomicBool>,
}

#[cfg(any(test, feature = "search-perf"))]
impl Fence {
    /// Open the subscriptions using the caller's ordinary token.
    pub(super) fn start(root: &Path) -> Option<Self> {
        let invalidated = Arc::new(AtomicBool::new(false));
        let changed = Arc::clone(&invalidated);
        let watch = Watch::start(root, move |batch| record(&changed, batch.as_ref()))?;
        let scope_identity = mft_scope_identity(root)?;
        if !watch.watches_ntfs_directory(scope_identity) {
            return None;
        }
        Some(Self {
            watch,
            scope_identity,
            invalidated,
        })
    }

    pub(super) fn scope_identity(&self) -> (u64, u64) {
        self.scope_identity
    }

    pub(super) fn observed_change(&self) -> bool {
        self.invalidated.load(Ordering::Acquire)
    }

    /// Drain notifications ready at the barrier. This uses the already-open
    /// handles and is only one piece of evidence alongside the journal and
    /// a fresh check of the root's identity.
    pub(super) fn stable(&self) -> bool {
        if self.observed_change() {
            return false;
        }
        if !self.watch.drain() {
            self.invalidated.store(true, Ordering::Release);
            return false;
        }
        !self.observed_change()
    }
}

#[cfg(any(test, feature = "search-perf"))]
fn record(invalidated: &AtomicBool, batch: Option<&ChangeBatch>) {
    // Do not filter on path spelling: short names, ancestors and hard-link
    // changes can affect a candidate whose name is absent from the notification.
    if batch.is_none_or(|batch| batch.subtree || batch.paths.is_empty()) {
        invalidated.store(true, Ordering::Release);
    }
}

pub(super) const MAX_DIRTY_PARENTS: usize = 64;
pub(super) const MAX_INDEX_DIRTY_FILES: usize = 8192;

pub(super) struct DirtyParents {
    pub(super) generation: u64,
    #[cfg(any(test, feature = "search-perf"))]
    pub(super) ids: Vec<u64>,
    pub(super) files: Vec<u64>,
}

pub(super) struct LeafFence {
    watch: Watch,
    scope_identity: (u64, u64),
    state: Arc<LeafState>,
}

impl LeafFence {
    /// The caller opens this fence under the ordinary token before capturing its base cursor.
    #[cfg(any(test, feature = "search-perf"))]
    pub(super) fn start(root: &Path) -> Option<Self> {
        Self::start_watch(root, None, false)
    }

    pub(super) fn start_ignoring(root: &Path, ignored_parent: Option<u64>) -> Option<Self> {
        Self::start_watch(root, ignored_parent, true)
    }

    fn start_watch(root: &Path, ignored_parent: Option<u64>, namespace: bool) -> Option<Self> {
        let state = Arc::new(LeafState {
            namespace,
            ..LeafState::default()
        });
        let callback = Arc::clone(&state);
        let notify = move |mut batch: Option<Vec<LeafNameChange>>| {
            if let Some(items) = &mut batch {
                items.retain(|item| Some(item.parent) != ignored_parent);
                if items.is_empty() {
                    return;
                }
            }
            callback.record(batch)
        };
        let watch = if namespace {
            Watch::start_namespace_names(root, notify)?
        } else {
            Watch::start_leaf_names(root, notify)?
        };
        let scope_identity = mft_scope_identity(root)?;
        watch
            .watches_ntfs_directory(scope_identity)
            .then_some(Self {
                watch,
                scope_identity,
                state,
            })
    }

    pub(super) fn scope_identity(&self) -> (u64, u64) {
        self.scope_identity
    }

    /// True after notification loss, budget exhaustion, or a legacy proof failure.
    pub(super) fn observed_change(&self) -> bool {
        self.state.invalidated.load(Ordering::Acquire)
    }

    #[cfg(feature = "search-perf")]
    pub(super) fn observed_leaf_change(&self) -> bool {
        self.state.changed.load(Ordering::Acquire)
    }

    /// All observed dirty parents since arming, with an epoch to check again after repair.
    pub(super) fn parents(&self) -> Option<DirtyParents> {
        if self.observed_change() || !self.watch.drain() {
            self.state.invalidated.store(true, Ordering::Release);
            return None;
        }
        let state = self.state.parents.lock().ok()?;
        (!self.observed_change() && state.renaming.is_empty()).then(|| DirtyParents {
            generation: state.generation,
            #[cfg(any(test, feature = "search-perf"))]
            ids: state.ids.clone(),
            files: state.files.clone(),
        })
    }
}

#[derive(Default)]
struct LeafState {
    namespace: bool,
    invalidated: AtomicBool,
    changed: AtomicBool,
    parents: Mutex<ParentChanges>,
}

impl LeafState {
    fn record(&self, batch: Option<Vec<LeafNameChange>>) {
        if self.invalidated.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut changes) = self.parents.lock() else {
            self.invalidated.store(true, Ordering::Release);
            return;
        };
        if batch.is_none_or(|batch| !changes.apply(batch, self.namespace)) {
            self.invalidated.store(true, Ordering::Release);
        } else {
            self.changed.store(true, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct ParentChanges {
    generation: u64,
    ids: Vec<u64>,
    files: Vec<u64>,
    renaming: Vec<u64>,
}

impl ParentChanges {
    fn apply(&mut self, batch: Vec<LeafNameChange>, namespace: bool) -> bool {
        let Some(generation) = self.generation.checked_add(1).filter(|_| !batch.is_empty()) else {
            return false;
        };
        let file_limit = if namespace {
            MAX_INDEX_DIRTY_FILES
        } else {
            512
        };
        for change in batch {
            if let Err(index) = self.files.binary_search(&change.file) {
                if self.files.len() == file_limit {
                    return false;
                }
                self.files.insert(index, change.file);
            }
            // A posting repair refreshes the record's names from NTFS. A
            // rename half still identifies the record, even at a scope edge.
            if namespace {
                continue;
            }
            if let Err(index) = self.ids.binary_search(&change.parent) {
                if self.ids.len() == MAX_DIRTY_PARENTS {
                    return false;
                }
                self.ids.insert(index, change.parent);
            }
            match change.action {
                LeafAction::RenameOld => {
                    if self.renaming.len() == MAX_DIRTY_PARENTS
                        || self.renaming.contains(&change.file)
                    {
                        return false;
                    }
                    self.renaming.push(change.file);
                }
                LeafAction::RenameNew => {
                    let Some(index) = self.renaming.iter().position(|&file| file == change.file)
                    else {
                        return false;
                    };
                    self.renaming.swap_remove(index);
                }
                LeafAction::Added | LeafAction::Removed => {}
            }
        }
        self.generation = generation;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::AtomicUsize,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn mft_fence_ignores_metadata_only_and_latches_relevant_or_faulted_notifications() {
        let mut batch = ChangeBatch {
            subtree: false,
            paths: vec![PathBuf::from("other-file.txt")],
        };
        let invalidated = AtomicBool::new(false);
        record(&invalidated, Some(&batch));
        assert!(!invalidated.load(Ordering::Relaxed));
        batch.subtree = true;
        record(&invalidated, Some(&batch));
        assert!(invalidated.load(Ordering::Relaxed));
        batch.subtree = false;
        record(&invalidated, Some(&batch));
        assert!(invalidated.load(Ordering::Relaxed));

        let invalidated = AtomicBool::new(false);
        record(&invalidated, None);
        assert!(invalidated.load(Ordering::Relaxed));
        let invalidated = AtomicBool::new(false);
        batch.paths.clear();
        record(&invalidated, Some(&batch));
        assert!(invalidated.load(Ordering::Relaxed));
    }

    #[test]
    fn mft_fence_detects_live_rename_under_the_bound_scope() {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0.join("before.txt"));
                let _ = fs::remove_file(self.0.join("after.txt"));
                let _ = fs::remove_dir(&self.0);
            }
        }
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "altove-mft-fence-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        fs::create_dir(&fixture.0).unwrap();
        fs::write(fixture.0.join("before.txt"), b"namespace").unwrap();
        let root = fs::canonicalize(&fixture.0).unwrap();
        let fence = Fence::start(&root).unwrap();
        assert_eq!(Some(fence.scope_identity()), mft_scope_identity(&root));
        assert!(fence.stable());
        fs::rename(root.join("before.txt"), root.join("after.txt")).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while fence.stable() && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(fence.invalidated.load(Ordering::Acquire));
        assert!(!fence.stable());
    }

    #[test]
    fn leaf_changes_pair_renames_and_bound_accumulated_parents() {
        let leaf = |file, parent, action| LeafNameChange {
            file,
            parent,
            action,
        };
        let mut changes = ParentChanges::default();
        assert!(changes.apply(vec![leaf(20, 8, LeafAction::RenameOld)], false));
        assert_eq!(changes.renaming, [20]);
        assert!(changes.apply(vec![leaf(20, 7, LeafAction::RenameNew)], false));
        assert!(changes.renaming.is_empty());
        assert_eq!(changes.ids, [7, 8]);
        assert!(changes.apply(vec![leaf(21, 8, LeafAction::Added)], false));
        assert_eq!(changes.ids, [7, 8]);
        assert_eq!(changes.generation, 3);
        assert!(!changes.apply(vec![leaf(22, 8, LeafAction::RenameNew)], false));

        let state = LeafState::default();
        let budget = MAX_DIRTY_PARENTS as u64;
        state.record(Some(
            (1..=budget)
                .map(|parent| leaf(100 + parent, parent, LeafAction::Added))
                .collect(),
        ));
        assert_eq!(state.parents.lock().unwrap().ids.len(), MAX_DIRTY_PARENTS);
        assert!(!state.invalidated.load(Ordering::Acquire));
        state.record(Some(vec![leaf(100 + budget, budget, LeafAction::Removed)]));
        assert!(!state.invalidated.load(Ordering::Acquire));
        state.record(Some(vec![leaf(200, budget + 1, LeafAction::Added)]));
        assert!(state.invalidated.load(Ordering::Acquire));
    }

    #[test]
    fn posting_namespace_fence_tracks_ids_at_the_limit_and_latches_loss() {
        let state = LeafState {
            namespace: true,
            ..LeafState::default()
        };
        let rename = |file, action| LeafNameChange {
            file,
            parent: file + MAX_INDEX_DIRTY_FILES as u64,
            action,
        };
        let limit = MAX_INDEX_DIRTY_FILES as u64;
        state.record(Some(
            (1..=limit)
                .map(|file| rename(file, LeafAction::RenameNew))
                .collect(),
        ));
        {
            let changes = state.parents.lock().unwrap();
            assert_eq!(changes.files.len(), MAX_INDEX_DIRTY_FILES);
            assert!(changes.renaming.is_empty());
        }
        state.record(Some(vec![rename(limit, LeafAction::RenameOld)]));
        assert!(!state.invalidated.load(Ordering::Acquire));
        state.record(Some(vec![rename(limit + 1, LeafAction::Added)]));
        assert!(state.invalidated.load(Ordering::Acquire));

        let loss = LeafState {
            namespace: true,
            ..LeafState::default()
        };
        loss.record(None);
        assert!(loss.invalidated.load(Ordering::Acquire));
    }

    #[test]
    fn posting_namespace_fence_ignores_attributes_and_tracks_folder_renames() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let file = self.0.join("file.txt");
                if let Ok(metadata) = fs::metadata(&file) {
                    let mut permissions = metadata.permissions();
                    permissions.set_readonly(false);
                    let _ = fs::set_permissions(&file, permissions);
                }
                let _ = fs::remove_file(file);
                let _ = fs::remove_dir(self.0.join("before"));
                let _ = fs::remove_dir(self.0.join("after"));
                let _ = fs::remove_dir(&self.0);
            }
        }
        let fixture = Fixture(
            std::env::temp_dir().join(format!("altove-posting-watch-{}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        let root = fs::canonicalize(&fixture.0).unwrap();
        let file = root.join("file.txt");
        let before = root.join("before");
        fs::create_dir(&before).unwrap();
        fs::write(&file, b"contents").unwrap();
        let folder = mft_scope_identity(&before).unwrap().1;
        let fence = LeafFence::start_ignoring(&root, None).unwrap();

        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();
        assert!(fence.parents().unwrap().files.is_empty());

        fs::rename(before, root.join("after")).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            let changes = fence.parents().unwrap();
            if changes.generation > 0 {
                assert_eq!(changes.files, [folder]);
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("the directory rename did not reach the posting fence");
    }

    #[test]
    fn leaf_fence_tracks_create_delete_and_vetoes_directory_change() {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0.join("parent").join("leaf.txt"));
                let _ = fs::remove_dir(self.0.join("parent"));
                let _ = fs::remove_dir(self.0.join("new-parent"));
                let _ = fs::remove_dir(&self.0);
            }
        }
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "altove-mft-leaf-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        let parent = fixture.0.join("parent");
        fs::create_dir_all(&parent).unwrap();
        let root = fs::canonicalize(&fixture.0).unwrap();
        let parent_id = mft_scope_identity(&fs::canonicalize(&parent).unwrap())
            .unwrap()
            .1;
        let fence = LeafFence::start(&root).unwrap();
        assert_eq!(Some(fence.scope_identity()), mft_scope_identity(&root));
        assert!(fence.parents().unwrap().ids.is_empty());

        let await_parent = |generation| {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                assert!(!fence.observed_change());
                if let Some(snapshot) = fence.parents()
                    && snapshot.generation > generation
                {
                    assert_eq!(snapshot.ids, [parent_id]);
                    return snapshot.generation;
                }
                thread::sleep(Duration::from_millis(1));
            }
            panic!("the leaf change did not reach the fence");
        };
        let leaf = parent.join("leaf.txt");
        fs::File::create(&leaf).unwrap();
        let created = await_parent(0);
        fs::remove_file(&leaf).unwrap();
        await_parent(created);

        fs::create_dir(root.join("new-parent")).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while fence.parents().is_some() && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(fence.observed_change());
    }
}

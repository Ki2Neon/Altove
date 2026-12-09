//! Observe namespace changes independently of the volume journal used in the audit.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::search::{
    filtered_watch::{ChangeBatch, Watch},
    local_directory::mft_scope_identity,
};

pub(super) struct Fence {
    watch: Watch,
    scope_identity: (u64, u64),
    invalidated: Arc<AtomicBool>,
}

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

fn record(invalidated: &AtomicBool, batch: Option<&ChangeBatch>) {
    // Do not filter on path spelling: short names, ancestors and hard-link
    // changes can affect a candidate whose name is absent from the notification.
    if batch.is_none_or(|batch| batch.subtree || batch.paths.is_empty()) {
        invalidated.store(true, Ordering::Release);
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
}

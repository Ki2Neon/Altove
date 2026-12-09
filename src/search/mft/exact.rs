//! Experimental completion of sparse exact Name queries from a live MFT walk.
//!
//! The raw scan enumerates all possible candidates. The ordinary token checks
//! the live namespace and visibility before any candidate can become a result.

use std::{
    os::windows::io::OwnedHandle,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use windows::Win32::Security::{GetTokenInformation, TOKEN_STATISTICS, TokenStatistics};

use crate::search::{
    EntryKind, ListingOptions, MatchPlan, Options, RowOrder, Target, journal, local_directory,
};
use crate::startup;

use super::{
    AuditInventory, AuditMode,
    audit::{Verification, verify_name},
    audit_names,
    broker::with_audit_token,
    capture_resident,
    fence::Fence,
    matcher::Needle,
    query_resident,
    resident::Resident,
};

const PREPARED_LIFETIME: Duration = Duration::from_secs(30);
static PREPARED: Mutex<Option<Prepared>> = Mutex::new(None);
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// A proved empty result is distinct from an unproved result. Only the latter
/// requires the ordinary traversal. Multiple eligible paths need its ordering.
pub(super) fn complete(
    root: &Path,
    options: ListingOptions,
    term: &str,
    ignore_case: bool,
    stop: &dyn Fn() -> bool,
    token: &OwnedHandle,
) -> Option<Option<PathBuf>> {
    if stop() || !single_term(term) {
        return None;
    }
    let query = ExactQuery {
        root,
        options,
        term,
        ignore_case,
        stop,
        token,
    };
    let proof = Proof::start(root, token, stop)?;
    query.complete(&proof, None).map(|(result, _)| result)
}

/// Only one retained inventory may reserve memory at a time. A busy query
/// falls back instead of waiting on capture or another reader.
pub(super) fn prepare(
    root: &Path,
    limit: usize,
    stop: &dyn Fn() -> bool,
    token: &OwnedHandle,
) -> bool {
    if limit == 0 {
        clear_prepared();
        return false;
    }
    let epoch = EPOCH.load(Ordering::Acquire);
    let stop = || stop() || EPOCH.load(Ordering::Acquire) != epoch;
    let Ok(mut state) = PREPARED.try_lock() else {
        return false;
    };
    if stop() {
        return false;
    }
    if let Some(ready) = state.as_mut()
        && ready.usable(root, token, epoch)
        && ready.resident.memory() <= limit
        && let Some(cursor) = ready.proof.stable_through(root, token, &stop)
        && ready.current(epoch)
    {
        ready.proof.cursor = cursor;
        return !stop();
    }
    // Drop the retired allocation before attempting to build its replacement.
    *state = None;
    *state = Prepared::capture(root, limit, &stop, token, epoch);
    if stop() {
        *state = None;
    }
    state.is_some()
}

pub(super) fn clear_prepared() {
    EPOCH.fetch_add(1, Ordering::AcqRel);
    if let Ok(mut state) = PREPARED.try_lock() {
        let retired = state.take();
        drop(state);
        drop(retired);
    }
}

pub(super) fn complete_prepared(
    root: &Path,
    options: ListingOptions,
    term: &str,
    ignore_case: bool,
    stop: &dyn Fn() -> bool,
    token: &OwnedHandle,
) -> Option<Option<PathBuf>> {
    if stop() || !single_term(term) {
        return None;
    }
    let epoch = EPOCH.load(Ordering::Acquire);
    let stop = || stop() || EPOCH.load(Ordering::Acquire) != epoch;
    let query = ExactQuery {
        root,
        options,
        term,
        ignore_case,
        stop: &stop,
        token,
    };
    let mut state = PREPARED.try_lock().ok()?;
    if state.as_ref().is_some_and(|ready| !ready.current(epoch)) {
        *state = None;
    }
    let ready = state.as_mut()?;
    if stop() || !ready.usable(root, token, epoch) || !ready.proof.matches_scope(root, token) {
        return None;
    }
    let result = query.complete(&ready.proof, Some(&ready.resident));
    if !ready.current(EPOCH.load(Ordering::Acquire)) {
        *state = None;
        return None;
    }
    let (result, cursor) = result?;
    ready.proof.cursor = cursor;
    (!stop()).then_some(result)
}

struct Prepared {
    root: PathBuf,
    proof: Proof,
    resident: Resident,
    epoch: u64,
    created: Instant,
}

impl Prepared {
    fn capture(
        root: &Path,
        limit: usize,
        stop: &dyn Fn() -> bool,
        token: &OwnedHandle,
        epoch: u64,
    ) -> Option<Self> {
        let mut proof = Proof::start(root, token, stop)?;
        let cancelled = || stop() || proof.fence.observed_change();
        let resident = capture_resident(root, &proof.scope, limit, &cancelled)?;
        if resident.is_empty() || resident.memory() > limit {
            return None;
        }
        proof.cursor = proof.stable_through(root, token, stop)?;
        Some(Self {
            root: root.to_owned(),
            proof,
            resident,
            epoch,
            created: Instant::now(),
        })
    }

    // Expired allocations are released on the next lookup, replacement, or
    // explicit clear. No extra eviction thread is needed for this one slot.
    fn current(&self, epoch: u64) -> bool {
        current_snapshot(self.epoch, epoch, self.created.elapsed())
            && !self.proof.fence.observed_change()
    }

    fn usable(&self, root: &Path, token: &OwnedHandle, epoch: u64) -> bool {
        self.current(epoch) && self.root == root && self.proof.same_token(token)
    }
}

fn current_snapshot(prepared: u64, current: u64, age: Duration) -> bool {
    prepared == current && age < PREPARED_LIFETIME
}

struct Proof {
    fence: Fence,
    scope: local_directory::MftScope,
    cursor: journal::Position,
    token: TokenKey,
}

impl Proof {
    fn start(root: &Path, token: &OwnedHandle, stop: &dyn Fn() -> bool) -> Option<Self> {
        if stop() {
            return None;
        }
        let token_key = TokenKey::read(token)?;
        let cursor = journal::position(root)?;
        let (fence, scope) = with_audit_token(token, || {
            Some((
                Fence::start(root)?,
                local_directory::mft_scope_binding(root)?,
            ))
        })
        .ok()??;
        (fence.scope_identity() == scope.identity && !stop()).then_some(Self {
            fence,
            scope,
            cursor,
            token: token_key,
        })
    }

    fn same_token(&self, token: &OwnedHandle) -> bool {
        TokenKey::read(token) == Some(self.token)
    }

    fn matches_scope(&self, root: &Path, token: &OwnedHandle) -> bool {
        self.same_token(token)
            && with_audit_token(token, || local_directory::mft_scope_binding(root))
                .ok()
                .flatten()
                == Some(self.scope)
    }

    fn stable_through(
        &self,
        root: &Path,
        token: &OwnedHandle,
        stop: &dyn Fn() -> bool,
    ) -> Option<journal::Position> {
        if stop() || self.fence.observed_change() {
            return None;
        }
        let after = journal::position(root)?;
        let journal = journal::name_stability(root, self.cursor, after, stop);
        let watch = journal == journal::NameStability::Stable && self.fence.stable();
        let scope = watch && self.matches_scope(root, token);
        continued(journal, watch, scope, stop()).then_some(after)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TokenKey {
    object: (u32, i32),
    modification: (u32, i32),
}

impl TokenKey {
    fn read(token: &OwnedHandle) -> Option<Self> {
        let mut statistics = TOKEN_STATISTICS::default();
        let mut returned = 0;
        // The caller retains the token handle; the fixed-size writable buffer
        // remains alive throughout the synchronous query.
        unsafe {
            GetTokenInformation(
                startup::raw(token),
                TokenStatistics,
                Some((&raw mut statistics).cast()),
                size_of::<TOKEN_STATISTICS>() as u32,
                &mut returned,
            )
        }
        .ok()?;
        (returned as usize == size_of::<TOKEN_STATISTICS>()).then_some(Self {
            object: (statistics.TokenId.LowPart, statistics.TokenId.HighPart),
            modification: (
                statistics.ModifiedId.LowPart,
                statistics.ModifiedId.HighPart,
            ),
        })
    }
}

struct ExactQuery<'a> {
    root: &'a Path,
    options: ListingOptions,
    term: &'a str,
    ignore_case: bool,
    stop: &'a dyn Fn() -> bool,
    token: &'a OwnedHandle,
}

impl ExactQuery<'_> {
    fn complete(
        &self,
        proof: &Proof,
        resident: Option<&Resident>,
    ) -> Option<(Option<PathBuf>, journal::Position)> {
        if (self.stop)() || !single_term(self.term) {
            return None;
        }
        let query = Options {
            match_case: !self.ignore_case,
            ..Options::default()
        };
        let plan = MatchPlan::new(self.term, query, Target::Name).ok()?;
        let mut matcher = plan.matcher();
        let needle = Needle::new(self.term, self.ignore_case);
        let scan_stop = || (self.stop)() || proof.fence.observed_change();
        let mut matches = Matches::Empty;
        let mut check = |candidate: super::AuditName| {
            let checked = with_audit_token(self.token, || {
                verify_name(self.root, proof.scope.identity.0, self.options, &candidate)
            });
            match checked {
                Ok(Verification::Listed(entry)) => {
                    if entry.metadata.attributes != candidate.attributes
                        || entry.path.strip_prefix(self.root).ok()
                            != Some(candidate.relative.as_path())
                    {
                        return matches.reject();
                    }
                    if matcher
                        .rank_in_order(
                            RowOrder::base(0),
                            &entry.name.to_string_lossy(),
                            entry.kind == EntryKind::File,
                        )
                        .is_some()
                    {
                        return matches.record(candidate.relative);
                    }
                    true
                }
                Ok(Verification::Excluded) => true,
                Ok(Verification::Unresolved) | Err(_) => matches.reject(),
            }
        };
        let inventory = if let Some(resident) = resident {
            query_resident(
                self.root,
                &proof.scope,
                resident,
                &needle,
                &scan_stop,
                &mut check,
            )?
        } else {
            audit_names(
                self.root,
                &proof.scope,
                &needle,
                AuditMode::Stream,
                scan_stop,
                &mut check,
            )
            .ok()?
        };
        let result = finish(matches, &inventory)?;
        let cursor = proof.stable_through(self.root, self.token, self.stop)?;
        Some((result, cursor))
    }
}

fn single_term(term: &str) -> bool {
    !term.is_empty() && !term.chars().any(char::is_whitespace)
}

fn valid_inventory(inventory: &AuditInventory) -> bool {
    inventory.complete && inventory.visited > 0 && inventory.unresolved == 0
}

enum Matches {
    Empty,
    One(PathBuf),
    Rejected,
}

impl Matches {
    fn record(&mut self, relative: PathBuf) -> bool {
        match self {
            Self::Empty => {
                *self = Self::One(relative);
                true
            }
            Self::One(previous) if *previous == relative => true,
            Self::One(_) | Self::Rejected => self.reject(),
        }
    }

    fn reject(&mut self) -> bool {
        *self = Self::Rejected;
        false
    }
}

fn continued(
    journal: journal::NameStability,
    watch_stable: bool,
    scope_stable: bool,
    cancelled: bool,
) -> bool {
    !cancelled && scope_stable && watch_stable && journal == journal::NameStability::Stable
}

fn finish(matches: Matches, inventory: &AuditInventory) -> Option<Option<PathBuf>> {
    if !valid_inventory(inventory) {
        return None;
    }
    match matches {
        Matches::Empty => Some(None),
        Matches::One(path) => Some(Some(path)),
        Matches::Rejected => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_inventory() -> AuditInventory {
        AuditInventory {
            complete: true,
            visited: 50,
            ..AuditInventory::default()
        }
    }

    #[test]
    fn exact_mft_requires_one_plain_name_term() {
        assert!(single_term("報告.txt"));
        for value in ["", " foo", "foo\tbar", "foo bar", "foo　"] {
            assert!(!single_term(value));
        }
    }

    #[test]
    fn exact_mft_distinguishes_empty_one_and_multiple_visible_paths() {
        let inventory = complete_inventory();
        let proved = |matches| finish(matches, &inventory);
        assert_eq!(proved(Matches::Empty), Some(None));

        let relative = PathBuf::from(r"one\name.txt");
        let mut matches = Matches::Empty;
        assert!(matches.record(relative.clone()));
        assert!(matches.record(relative.clone()));
        assert_eq!(proved(matches), Some(Some(relative.clone())));

        let mut matches = Matches::One(relative);
        assert!(!matches.record(PathBuf::from(r"two\name.txt")));
        assert_eq!(proved(matches), None);
        assert_eq!(proved(Matches::Rejected), None);
    }

    #[test]
    fn exact_mft_requires_eof_no_unknowns_and_independent_change_proof() {
        let stable = journal::NameStability::Stable;
        assert!(continued(stable, true, true, false));
        for (journal, watch, scope, cancelled) in [
            (stable, false, true, false),
            (stable, true, false, false),
            (stable, true, true, true),
            (journal::NameStability::Changed, true, true, false),
            (journal::NameStability::Unavailable, true, true, false),
        ] {
            assert!(!continued(journal, watch, scope, cancelled));
        }
        for incomplete in [
            AuditInventory {
                complete: false,
                ..complete_inventory()
            },
            AuditInventory {
                visited: 0,
                ..complete_inventory()
            },
            AuditInventory {
                unresolved: 1,
                ..complete_inventory()
            },
        ] {
            assert_eq!(finish(Matches::Empty, &incomplete), None);
        }
    }

    #[test]
    fn exact_mft_prepared_epoch_and_expiration_are_strict() {
        let before_expiry = PREPARED_LIFETIME - Duration::from_nanos(1);
        assert!(current_snapshot(8, 8, before_expiry));
        assert!(!current_snapshot(8, 8, PREPARED_LIFETIME));
        assert!(!current_snapshot(8, 9, Duration::ZERO));
    }
}

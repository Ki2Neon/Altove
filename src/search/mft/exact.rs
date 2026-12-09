//! Experimental completion of bounded exact Name queries from a live MFT walk.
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
    ListingOptions, MatchPlan, Options, RESULT_LIMIT, Rank, RowOrder, journal, local_directory,
};
use crate::startup;

use super::{
    AuditInventory, AuditMode,
    audit::{RankedVerification, verify_ranked_name},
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExactMatch {
    pub(super) relative: PathBuf,
    pub(super) parent_ref: u64,
    pub(super) file_ref: u64,
}

/// An empty vector is a proved miss. The ordinary traversal handles queries
/// for which the candidate set or its order could not be confirmed.
pub(super) fn complete(
    root: &Path,
    options: ListingOptions,
    term: &str,
    ignore_case: bool,
    stop: &dyn Fn() -> bool,
    token: &OwnedHandle,
) -> Option<Vec<ExactMatch>> {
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
) -> Option<Vec<ExactMatch>> {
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
    ) -> Option<(Vec<ExactMatch>, journal::Position)> {
        if (self.stop)() || !single_term(self.term) {
            return None;
        }
        let query = Options {
            match_case: !self.ignore_case,
            ..Options::default()
        };
        let plan = MatchPlan::new(self.term, query).ok()?;
        let mut matcher = plan.matcher();
        let needle = Needle::new(self.term, self.ignore_case);
        let scan_stop = || (self.stop)() || proof.fence.observed_change();
        let mut matches = Matches::default();
        let mut check = |candidate: super::AuditName| {
            let checked = with_audit_token(self.token, || {
                verify_ranked_name(
                    self.root,
                    proof.scope.identity.0,
                    self.options,
                    &candidate,
                    &scan_stop,
                )
            });
            match checked {
                Ok(RankedVerification::Listed(entry, ordinals)) => {
                    if entry.metadata.attributes != candidate.attributes
                        || entry.path.strip_prefix(self.root).ok()
                            != Some(candidate.relative.as_path())
                    {
                        return matches.reject();
                    }
                    // The live DFS ordinals supply the final tiebreaker. Use
                    // the same placeholder row for every matcher's rank.
                    if let Some(rank) =
                        matcher.rank_in_order(RowOrder::base(0), &entry.name.to_string_lossy())
                    {
                        return matches.record(
                            ExactMatch {
                                relative: candidate.relative,
                                parent_ref: candidate.parent_ref,
                                file_ref: candidate.file_ref,
                            },
                            rank,
                            ordinals,
                        );
                    }
                    true
                }
                Ok(RankedVerification::Excluded) => true,
                Ok(RankedVerification::Unresolved) | Err(_) => matches.reject(),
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
            let mode = if crate::search::search_pool(crate::search::PARALLEL_THRESHOLD).is_some() {
                AuditMode::Parallel
            } else {
                AuditMode::Stream
            };
            audit_names(
                self.root,
                &proof.scope,
                &needle,
                mode,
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

#[derive(Default)]
struct Matches {
    hits: Vec<Hit>,
    rejected: bool,
}

struct Hit {
    result: ExactMatch,
    rank: Rank,
    ordinals: Vec<usize>,
}

impl Matches {
    fn record(&mut self, result: ExactMatch, rank: Rank, ordinals: Vec<usize>) -> bool {
        if self.rejected || ordinals.is_empty() || result.parent_ref == 0 || result.file_ref == 0 {
            return self.reject();
        }
        if let Some(hit) = self
            .hits
            .iter()
            .find(|hit| hit.result.relative == result.relative || hit.ordinals == ordinals)
        {
            if hit.result == result && hit.rank == rank && hit.ordinals == ordinals {
                return true;
            }
            // A single path and a DFS position must identify the same row on
            // every observation. An inconsistent listing cannot prove order.
            return self.reject();
        }
        if self.hits.len() == RESULT_LIMIT {
            return self.reject();
        }
        self.hits.push(Hit {
            result,
            rank,
            ordinals,
        });
        true
    }

    fn reject(&mut self) -> bool {
        self.rejected = true;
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

fn finish(mut matches: Matches, inventory: &AuditInventory) -> Option<Vec<ExactMatch>> {
    if matches.rejected || !valid_inventory(inventory) {
        return None;
    }
    matches.hits.sort_unstable_by(|left, right| {
        right
            .rank
            .cmp(&left.rank)
            .then_with(|| left.ordinals.cmp(&right.ordinals))
    });
    Some(matches.hits.into_iter().map(|hit| hit.result).collect())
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
    fn exact_mft_orders_all_matches_by_rank_then_depth_first_position() {
        let inventory = complete_inventory();
        assert_eq!(finish(Matches::default(), &inventory), Some(Vec::new()));

        let plan = MatchPlan::new("report", Options::default()).unwrap();
        let mut matcher = plan.matcher();
        let exact = matcher.rank_in_order(RowOrder::base(0), "report").unwrap();
        let stem = matcher
            .rank_in_order(RowOrder::base(0), "report.txt")
            .unwrap();
        let mut matches = Matches::default();
        let row = |relative: &str, parent_ref, file_ref| ExactMatch {
            relative: relative.into(),
            parent_ref,
            file_ref,
        };
        let last = row(r"z\report", 11, 12);
        let nested = row(r"a\report\report", 22, 23);
        let stem_other = row(r"b\report.txt", 30, 21);
        let stem_first = row(r"a\report.txt", 20, 21);
        let first = row(r"a\report", 20, 22);
        for (result, rank, ordinals) in [
            (last.clone(), exact, vec![5, 4]),
            (nested.clone(), exact, vec![1, 4, 0]),
            (stem_other.clone(), stem, vec![2, 0]),
            (stem_first.clone(), stem, vec![1, 3]),
            (first.clone(), exact, vec![1, 4]),
            (last.clone(), exact, vec![5, 4]),
        ] {
            assert!(matches.record(result, rank, ordinals));
        }
        assert_eq!(
            finish(matches, &inventory),
            Some(vec![first, nested, last, stem_first, stem_other]),
        );
    }

    #[test]
    fn exact_mft_rejects_conflicting_order_and_unbounded_matches() {
        let inventory = complete_inventory();
        let plan = MatchPlan::new("report", Options::default()).unwrap();
        let rank = plan
            .matcher()
            .rank_in_order(RowOrder::base(0), "report")
            .unwrap();
        let path = |ordinal| ExactMatch {
            relative: PathBuf::from(format!(r"{ordinal}\report")),
            parent_ref: 1,
            file_ref: 2,
        };
        let mut conflicts = Matches::default();
        assert!(conflicts.record(path(0), rank, vec![0, 0]));
        assert!(!conflicts.record(path(1), rank, vec![0, 0]));
        assert_eq!(finish(conflicts, &inventory), None);

        let mut conflicts = Matches::default();
        assert!(conflicts.record(path(0), rank, vec![0, 0]));
        assert!(!conflicts.record(path(0), rank, vec![1, 0]));
        assert_eq!(finish(conflicts, &inventory), None);

        let mut conflicts = Matches::default();
        assert!(conflicts.record(path(0), rank, vec![0, 0]));
        let mut changed_file = path(0);
        changed_file.file_ref = 3;
        assert!(!conflicts.record(changed_file, rank, vec![0, 0]));
        assert_eq!(finish(conflicts, &inventory), None);

        let mut conflicts = Matches::default();
        assert!(conflicts.record(path(0), rank, vec![0, 0]));
        let mut changed_parent = path(0);
        changed_parent.parent_ref = 3;
        assert!(!conflicts.record(changed_parent, rank, vec![0, 0]));
        assert_eq!(finish(conflicts, &inventory), None);

        let at_limit = || {
            let mut matches = Matches::default();
            for ordinal in 0..RESULT_LIMIT {
                assert!(matches.record(path(ordinal), rank, vec![ordinal, 0]));
            }
            assert!(matches.record(path(0), rank, vec![0, 0]));
            matches
        };
        assert_eq!(finish(at_limit(), &inventory).unwrap().len(), RESULT_LIMIT);
        let mut over_limit = at_limit();
        assert!(!over_limit.record(path(RESULT_LIMIT), rank, vec![RESULT_LIMIT, 0]));
        assert_eq!(finish(over_limit, &inventory), None);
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
            assert_eq!(finish(Matches::default(), &incomplete), None);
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

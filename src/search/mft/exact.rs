//! Experimental completion of sparse exact Name queries from a live MFT walk.
//!
//! The raw scan enumerates all possible candidates. The ordinary token checks
//! the live namespace and visibility before any candidate can become a result.

use std::{
    os::windows::io::OwnedHandle,
    path::{Path, PathBuf},
};

use crate::search::{
    EntryKind, ListingOptions, MatchPlan, Options, RowOrder, Target, journal, local_directory,
};

use super::{
    AuditInventory, AuditMode,
    audit::{Verification, verify_name},
    audit_names,
    broker::with_audit_token,
    fence::Fence,
    matcher::Needle,
};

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
    let query = Options {
        match_case: !ignore_case,
        ..Options::default()
    };
    let plan = MatchPlan::new(term, query, Target::Name).ok()?;
    let mut matcher = plan.matcher();
    let needle = Needle::new(term, ignore_case);

    let before = journal::position(root)?;
    let fence = with_audit_token(token, || Fence::start(root)).ok()??;
    let scope = with_audit_token(token, || local_directory::mft_scope_binding(root)).ok()??;
    if stop() || fence.scope_identity() != scope.identity {
        return None;
    }

    let mut matches = Matches::Empty;
    let scan_stop = || stop() || fence.observed_change();
    let inventory = audit_names(
        root,
        &scope,
        &needle,
        AuditMode::Stream,
        scan_stop,
        |candidate| {
            let checked = with_audit_token(token, || {
                verify_name(root, scope.identity.0, options, &candidate)
            });
            match checked {
                Ok(Verification::Listed(entry)) => {
                    if entry.metadata.attributes != candidate.attributes
                        || entry.path.strip_prefix(root).ok() != Some(candidate.relative.as_path())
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
        },
    )
    .ok()?;

    if stop() || !valid_inventory(&inventory) || matches.is_rejected() {
        return None;
    }
    let after = journal::position(root)?;
    let stability = journal::name_stability(root, before, after, stop);
    let namespace_stable = stability == journal::NameStability::Stable && fence.stable();
    let scope_stable = namespace_stable
        && with_audit_token(token, || local_directory::mft_scope_binding(root)).ok()?
            == Some(scope);
    finish(
        matches,
        &inventory,
        stability,
        namespace_stable,
        scope_stable,
        stop(),
    )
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

    fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected)
    }
}

fn finish(
    matches: Matches,
    inventory: &AuditInventory,
    journal: journal::NameStability,
    watch_stable: bool,
    scope_stable: bool,
    cancelled: bool,
) -> Option<Option<PathBuf>> {
    if cancelled
        || !scope_stable
        || !watch_stable
        || journal != journal::NameStability::Stable
        || !valid_inventory(inventory)
    {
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
        let proved = |matches| {
            finish(
                matches,
                &inventory,
                journal::NameStability::Stable,
                true,
                true,
                false,
            )
        };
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
        let inventory = complete_inventory();
        for (journal, watch, scope, cancelled) in [
            (stable, false, true, false),
            (stable, true, false, false),
            (stable, true, true, true),
            (journal::NameStability::Changed, true, true, false),
            (journal::NameStability::Unavailable, true, true, false),
        ] {
            assert_eq!(
                finish(Matches::Empty, &inventory, journal, watch, scope, cancelled),
                None
            );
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
            assert_eq!(
                finish(Matches::Empty, &incomplete, stable, true, true, false),
                None
            );
        }
    }
}

//! Compares elevated NTFS layout names with an ordinary-token filesystem walk.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Write},
    iter::Peekable,
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Instant,
};

use serde_json::{Value, json};

use crate::search::{
    Entry, ListingOptions, MatchPlan, Options, RowOrder, catalogue, journal,
    local_directory::{self, ChildPaths, DirectoryName},
    tree_folder, visible_tree_entry, walk_tree,
};

use super::{
    AuditInventory, AuditMode, AuditName, audit_names, broker, fence::Fence, is_elevated,
    matcher::Needle,
};

const FLAG: &str = "--audit-mft-names";

pub(in crate::search) fn run_worker(
    arguments: &mut Peekable<impl Iterator<Item = OsString>>,
) -> bool {
    if !arguments.peek().is_some_and(|argument| argument == FLAG) {
        return false;
    }
    arguments.next();
    let (code, result) = match parse_args(arguments) {
        None => rejection(
            2,
            "invalid_arguments",
            "absolute_root_and_one_term_required",
        ),
        Some(_) if !is_elevated() => rejection(2, "not_elevated", "administrator_required"),
        Some((root, term, mode)) => {
            let (code, mut result) = audit(&root, &term, mode);
            result["mode"] = json!(match mode {
                AuditMode::Stream => "stream",
                AuditMode::Parallel => "parallel",
                AuditMode::Ranges => "ranges",
                AuditMode::Resident => "resident",
                AuditMode::Namespace => "namespace",
            });
            (code, result)
        }
    };
    let written = {
        let mut output = io::stdout().lock();
        serde_json::to_writer(&mut output, &result).is_ok()
            && writeln!(output).is_ok()
            && output.flush().is_ok()
    };
    if !written || code != 0 {
        std::process::exit(if written { code } else { 2 });
    }
    true
}

fn parse_args(
    arguments: &mut impl Iterator<Item = OsString>,
) -> Option<(PathBuf, String, AuditMode)> {
    let root = PathBuf::from(arguments.next()?);
    let term = arguments.next()?.into_string().ok()?;
    let mode = match arguments.next() {
        None => AuditMode::Stream,
        Some(flag) if flag == "--parallel" => AuditMode::Parallel,
        Some(flag) if flag == "--ranges" => AuditMode::Ranges,
        Some(flag) if flag == "--resident" => AuditMode::Resident,
        Some(flag) if flag == "--namespace" => AuditMode::Namespace,
        Some(_) => return None,
    };
    if !root.is_absolute() || arguments.next().is_some() {
        return None;
    }
    let term = term.trim();
    (term.split_whitespace().count() == 1).then(|| (root, term.to_owned(), mode))
}

fn rejection(code: i32, status: &str, reason: &str) -> (i32, Value) {
    (code, json!({ "status": status, "reason": reason }))
}

fn audit(root: &Path, term: &str, mode: AuditMode) -> (i32, Value) {
    let Ok(token) = broker::audit_token() else {
        return rejection(1, "inconclusive", "normal_token_unavailable");
    };
    if !catalogue::fixed_drive(root) {
        return rejection(2, "invalid_arguments", "local_fixed_drive_required");
    }
    let before = journal::position(root);
    let Ok(Some(scope_before)) =
        broker::with_audit_token(&token, || local_directory::mft_scope_binding(root))
    else {
        return rejection(1, "inconclusive", "scope_identity_unavailable");
    };
    if local_directory::mft_scope_binding(root) != Some(scope_before) {
        return rejection(1, "inconclusive", "scope_identity_differs_between_tokens");
    }
    let Ok(Some(fence)) = broker::with_audit_token(&token, || Fence::start(root)) else {
        return rejection(1, "inconclusive", "namespace_watch_unavailable");
    };
    if fence.scope_identity() != scope_before.identity {
        return rejection(1, "inconclusive", "watched_scope_identity_changed");
    }

    let options = ListingOptions::default();
    let Ok(plan) = MatchPlan::new(term, Options::default()) else {
        return rejection(2, "invalid_arguments", "invalid_name_term");
    };
    let started = Instant::now();
    let needle = Needle::new(term, true);
    let mut mft = Measurements::default();
    let mut mft_match = plan.matcher();
    let mut verification_unresolved = 0;
    let mut excluded = 0;
    let mut attribute_disagreements = 0;
    let inventory: Result<AuditInventory, _> = audit_names(
        root,
        &scope_before,
        &needle,
        mode,
        || false,
        |name| {
            match broker::with_audit_token(&token, || {
                verify_ranked_name(root, scope_before.identity.0, options, &name, &|| false)
            }) {
                Ok(RankedVerification::Listed(entry, _)) => {
                    attribute_disagreements +=
                        u64::from(entry.metadata.attributes != name.attributes);
                    if mft_match
                        .rank_in_order(RowOrder::base(0), &entry.name.to_string_lossy())
                        .is_some()
                        && !mft.record(root, &entry.path, started)
                    {
                        verification_unresolved += 1;
                    }
                }
                Ok(RankedVerification::Excluded) => excluded += 1,
                Ok(RankedVerification::Unresolved) | Err(_) => verification_unresolved += 1,
            }
            true
        },
    );
    let mft_all_ms = elapsed_ms(started);
    let inventory = match inventory {
        Ok(inventory) => inventory,
        Err(error) => {
            return (
                1,
                json!({
                    "status": "inconclusive", "reason": "layout_unavailable", "detail": error,
                }),
            );
        }
    };
    if inventory
        .ranges
        .as_ref()
        .is_some_and(|ranges| !ranges.inventory_match)
    {
        return (
            1,
            json!({
                "status": "inconclusive", "reason": "range_inventory_mismatch",
                "eof": false, "layout_rows": inventory.visited, "ranges": inventory.ranges,
            }),
        );
    }
    let scope_after_mft =
        broker::with_audit_token(&token, || local_directory::mft_scope_binding(root))
            .ok()
            .flatten();

    let started = Instant::now();
    let mut ordinary = Measurements::default();
    let mut normal_match = plan.matcher();
    let mut ordinary_unresolved = 0_u64;
    // An impersonation token applies to this thread. The parallel ordinary
    // traversal would open read-ahead directories on elevated pool threads.
    let ordinary_coverage = broker::with_audit_token(&token, || {
        walk_tree(
            root,
            options,
            &AtomicBool::new(false),
            None,
            |order, entry| {
                ordinary.visited += 1;
                if normal_match
                    .rank_in_order(RowOrder::base(order), &entry.name.to_string_lossy())
                    .is_some()
                    && !ordinary.record(root, &entry.path, started)
                {
                    ordinary_unresolved += 1;
                }
            },
        )
    });
    let ordinary_all_ms = elapsed_ms(started);
    let Ok(Some(ordinary_coverage)) = ordinary_coverage else {
        return rejection(1, "inconclusive", "ordinary_traversal_unavailable");
    };
    let scope_after = broker::with_audit_token(&token, || local_directory::mft_scope_binding(root))
        .ok()
        .flatten();
    let scope_stable = scope_after_mft == Some(scope_before)
        && scope_after == Some(scope_before)
        && local_directory::mft_scope_binding(root) == Some(scope_before);
    let stability = match (before, journal::position(root)) {
        (Some(before), Some(after)) => journal::name_stability(root, before, after, || false),
        _ => journal::NameStability::Unavailable,
    };
    let journal_stability = match stability {
        journal::NameStability::Stable => "stable",
        journal::NameStability::Changed => "changed",
        journal::NameStability::Unavailable => "unavailable",
    };
    // Drain after both enumerations and the endpoint checks. A journal can
    // coalesce repeated changes while a handle remains open.
    let watch_stable = fence.stable();
    let sets_equal = mft.paths == ordinary.paths;
    let unresolved = inventory.unresolved + verification_unresolved + ordinary_unresolved;
    let ordinary_warning = ordinary_coverage.warning.is_some();
    let (code, status, reason) = compare(
        &inventory,
        scope_stable,
        unresolved != 0 || ordinary_warning,
        stability,
        watch_stable,
        sets_equal,
    );
    (
        code,
        json!({
            "status": status,
            "reason": reason,
            "eof": inventory.complete,
            "layout_rows": inventory.visited,
            "resident": inventory.resident,
            "namespace": inventory.namespace,
            "ranges": inventory.ranges,
            "raw_matches": inventory.matched,
            "unresolved": unresolved,
            "layout_unresolved": inventory.unresolved,
            "verification_unresolved": verification_unresolved,
            "ordinary_unresolved": ordinary_unresolved,
            "verified_exclusions": excluded,
            "attribute_disagreements": attribute_disagreements,
            "mft_rows": mft.paths.len(),
            "ordinary_rows": ordinary.paths.len(),
            "ordinary_visited": ordinary.visited,
            "mft_digest": mft.digest(),
            "ordinary_digest": ordinary.digest(),
            "sets_equal": sets_equal,
            "mft_first_ms": mft.first_ms,
            "mft_all_ms": mft_all_ms,
            "ordinary_first_ms": ordinary.first_ms,
            "ordinary_all_ms": ordinary_all_ms,
            "ordinary_denied": ordinary_coverage.denied,
            "ordinary_warning": ordinary_warning,
            "scope_stable": scope_stable,
            "journal_stability": journal_stability,
            "watch_stable": watch_stable,
        }),
    )
}

fn compare(
    inventory: &AuditInventory,
    scope_stable: bool,
    unresolved: bool,
    stability: journal::NameStability,
    watch_stable: bool,
    sets_equal: bool,
) -> (i32, &'static str, Option<&'static str>) {
    let reason = if !inventory.complete {
        "layout_incomplete"
    } else if inventory.visited == 0 {
        "layout_empty"
    } else if !scope_stable {
        "scope_identity_changed"
    } else if unresolved {
        "unresolved_entries"
    } else if stability != journal::NameStability::Stable {
        "journal_window_not_stable"
    } else if !watch_stable {
        "namespace_watch_not_stable"
    } else if sets_equal {
        return (0, "parity", None);
    } else {
        return (1, "mismatch", Some("different_path_sets"));
    };
    (1, "inconclusive", Some(reason))
}

pub(super) enum RankedVerification {
    Listed(Entry, Vec<usize>),
    Excluded,
    Unresolved,
}

pub(super) fn verify_ranked_name(
    root: &Path,
    volume: u64,
    options: ListingOptions,
    candidate: &AuditName,
    stop: &dyn Fn() -> bool,
) -> RankedVerification {
    if !ordinary_relative(&candidate.relative) {
        return RankedVerification::Unresolved;
    }
    let mut components = candidate.relative.components().peekable();
    let mut parent = root.to_path_buf();
    let mut ordinals = Vec::new();
    while let Some(Component::Normal(name)) = components.next() {
        if stop() {
            return RankedVerification::Unresolved;
        }
        let terminal = components.peek().is_none();
        let mut listing = match local_directory::read_mft_candidate_identified(&parent) {
            Ok(listing) => listing,
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied && proven_denied(&parent) =>
            {
                return RankedVerification::Excluded;
            }
            Err(_) => return RankedVerification::Unresolved,
        };
        if terminal
            && listing.mft_candidate_directory_identity() != Some((volume, candidate.parent_ref))
        {
            return RankedVerification::Unresolved;
        }
        let wide_name: Vec<_> = name.encode_wide().collect();
        let mut ordinal = 0;
        let found = loop {
            if stop() {
                return RankedVerification::Unresolved;
            }
            match listing.map_next(|row| {
                let matches = match row.name {
                    DirectoryName::Wide(units) => units == wide_name,
                    DirectoryName::Os(value) => value == name,
                };
                matches.then_some((row.kind, row.metadata, row.file_id))
            }) {
                Some(Ok(Some(row))) => break row,
                Some(Ok(None)) => ordinal += 1,
                Some(Err(_)) | None => return RankedVerification::Unresolved,
            }
        };
        let (kind, metadata, identity) = found;
        let entry = Entry {
            path: ChildPaths::new(&parent).join(name),
            name: name.to_owned(),
            kind,
            metadata,
        };
        if !visible_tree_entry(&entry, options) || (!terminal && entry.metadata.is_reparse_point())
        {
            return RankedVerification::Excluded;
        }
        ordinals.push(ordinal);
        if terminal {
            return if identity == Some(candidate.file_ref) {
                RankedVerification::Listed(entry, ordinals)
            } else {
                RankedVerification::Unresolved
            };
        }
        if !tree_folder(&entry) {
            return RankedVerification::Unresolved;
        }
        parent = entry.path;
    }
    RankedVerification::Unresolved
}

pub(super) fn proven_denied(path: &Path) -> bool {
    match fs::read_dir(path) {
        Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
        Ok(mut listed) => {
            matches!(listed.next(), Some(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied)
        }
    }
}

fn ordinary_relative(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .split(|&byte| byte == b'\\')
        .all(|part| {
            !matches!(part, b"" | b"." | b"..")
                && part.iter().all(|&byte| !matches!(byte, 0 | b'/' | b':'))
        })
}

#[derive(Default)]
struct Measurements {
    paths: BTreeSet<Vec<u16>>,
    first_ms: Option<f64>,
    visited: usize,
}

impl Measurements {
    fn record(&mut self, root: &Path, path: &Path, started: Instant) -> bool {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        if !ordinary_relative(relative) {
            return false;
        }
        self.first_ms.get_or_insert_with(|| elapsed_ms(started));
        self.paths
            .insert(relative.as_os_str().encode_wide().collect());
        true
    }

    fn digest(&self) -> String {
        let mut hash = DefaultHasher::new();
        self.paths.hash(&mut hash);
        format!("{:016x}", hash.finish())
    }
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranked_candidates_follow_the_ordinary_walk_across_hard_links_and_nested_paths() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "altove-ranked-mft-{}-{timestamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let fixture = Fixture(root);
        let root = &fixture.0;
        for directory in ["z", "a", "needle"] {
            fs::create_dir(root.join(directory)).unwrap();
        }
        let source = root.join(r"z\needle.txt");
        let alias = root.join(r"a\needle.txt");
        fs::write(&source, "").unwrap();
        fs::hard_link(&source, &alias).unwrap();
        fs::write(root.join(r"needle\needle.txt"), "").unwrap();
        fs::write(root.join(r"needle\001-decoy"), "").unwrap();
        assert_eq!(
            local_directory::file_id(&source),
            local_directory::file_id(&alias)
        );

        let options = ListingOptions::default();
        let cancelled = AtomicBool::new(false);
        let mut expected = Vec::new();
        walk_tree(root, options, &cancelled, None, |_, entry| {
            if entry.name == "needle" || entry.name == "needle.txt" {
                expected.push(entry);
            }
        })
        .unwrap();
        assert_eq!(expected.len(), 4);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let mut native_paths = Vec::new();
        crate::search::walk_local_tree(root, options, &cancelled, &pool, |_, entry| {
            if entry.name == "needle" || entry.name == "needle.txt" {
                native_paths.push(entry.path);
            }
        })
        .unwrap();
        assert!(
            native_paths
                .iter()
                .eq(expected.iter().map(|entry| &entry.path))
        );

        let volume = local_directory::mft_scope_identity(root).unwrap().0;
        let mut observed = Vec::new();
        for entry in expected.iter().rev() {
            let candidate = AuditName {
                relative: entry.path.strip_prefix(root).unwrap().to_owned(),
                file_ref: local_directory::file_id(&entry.path).unwrap(),
                parent_ref: local_directory::mft_scope_identity(entry.path.parent().unwrap())
                    .unwrap()
                    .1,
                attributes: entry.metadata.attributes,
            };
            let RankedVerification::Listed(found, ordinals) =
                verify_ranked_name(root, volume, options, &candidate, &|| false)
            else {
                panic!("ordinary path was not verified: {:?}", entry.path);
            };
            observed.push((ordinals, found.path));
        }
        observed.sort_unstable();
        assert!(observed.windows(2).all(|rows| rows[0].0 != rows[1].0));
        assert!(
            observed
                .iter()
                .map(|(_, path)| path)
                .eq(expected.iter().map(|entry| &entry.path))
        );
    }

    #[test]
    fn equal_paths_need_a_complete_and_stable_layout() {
        let mut inventory = AuditInventory::default();
        let stable = journal::NameStability::Stable;
        let compare_equal =
            |inventory: &AuditInventory| compare(inventory, true, false, stable, true, true);
        assert_eq!(compare_equal(&inventory).2, Some("layout_incomplete"));
        inventory.complete = true;
        assert_eq!(compare_equal(&inventory).2, Some("layout_empty"));
        inventory.visited = 1;
        assert_eq!(compare_equal(&inventory), (0, "parity", None));
        assert_eq!(
            compare(&inventory, true, false, stable, true, false),
            (1, "mismatch", Some("different_path_sets"))
        );
        assert_eq!(
            compare(&inventory, false, false, stable, true, true).2,
            Some("scope_identity_changed")
        );
        assert_eq!(
            compare(&inventory, true, true, stable, true, true).2,
            Some("unresolved_entries")
        );
        assert_eq!(
            compare(&inventory, true, false, stable, false, true).2,
            Some("namespace_watch_not_stable")
        );
        for stability in [
            journal::NameStability::Changed,
            journal::NameStability::Unavailable,
        ] {
            assert_eq!(
                compare(&inventory, true, false, stability, true, true).2,
                Some("journal_window_not_stable")
            );
        }
    }

    #[test]
    fn audit_accepts_one_exact_term_and_rejects_ambiguous_relative_paths() {
        let parse = |args: &[&str]| parse_args(&mut args.iter().copied().map(OsString::from));
        assert_eq!(
            parse(&[r"C:\", "　報告  "]),
            Some((PathBuf::from(r"C:\"), "報告".into(), AuditMode::Stream))
        );
        assert_eq!(
            parse(&[r"C:\", "報告", "--parallel"]),
            Some((PathBuf::from(r"C:\"), "報告".into(), AuditMode::Parallel))
        );
        assert_eq!(
            parse(&[r"C:\", "報告", "--ranges"]),
            Some((PathBuf::from(r"C:\"), "報告".into(), AuditMode::Ranges))
        );
        assert_eq!(
            parse(&[r"C:\", "報告", "--resident"]),
            Some((PathBuf::from(r"C:\"), "報告".into(), AuditMode::Resident))
        );
        assert_eq!(
            parse(&[r"C:\", "報告", "--namespace"]),
            Some((PathBuf::from(r"C:\"), "報告".into(), AuditMode::Namespace))
        );
        for args in [
            &["relative", "name"][..],
            &[r"C:\", "two terms"],
            &[r"C:\", ""],
            &[r"C:\", "name", "extra"],
            &[r"C:\", "name", "--resident", "extra"],
            &[r"C:\", "name", "--namespace", "--resident"],
        ] {
            assert!(parse(args).is_none());
        }
        assert!(ordinary_relative(Path::new(r"folder\報告.txt")));
        for path in [
            "",
            r"C:\file",
            r"folder\..\file",
            r"folder\.\file",
            r"folder\\file",
            "folder/file",
            "file:stream",
        ] {
            assert!(!ordinary_relative(Path::new(path)), "{path:?}");
        }
    }
}

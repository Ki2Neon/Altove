//! A complete scan of saved V4 names. Callers separately prove that this
//! stored inventory can still describe the live search scope.

use std::{
    collections::{HashMap, HashSet, hash_map::RandomState},
    hash::BuildHasher,
    io,
    mem::size_of,
    path::{Component, Path, PathBuf},
};

use super::{
    CREATED_SHIFT, HAS_SIZE, MODIFIED_SHIFT, PAGE_ROWS, RESERVED_FLAG, Reader, Stamp, TIME_MASK,
    VERSION, WIDE_STRING,
    layout::{RecordOrder, Run},
    parse_order, valid_entry_name,
};
use crate::{
    browser::EntryKind,
    search::{
        MatchMode, MatchPlan, RESULT_LIMIT, disk_index::CataloguePages,
        local_directory::DirectoryName,
    },
};

#[cfg(windows)]
use std::ffi::OsString;

const MAX_DENIED: usize = 256;
const MAX_PARENT_BYTES: usize = 128 * 1024;
const MAX_NAME_BYTES: usize = 1024;

pub(in crate::search::catalogue) struct Projection {
    /// Complete result set, sorted by match rank and then by DFS position.
    pub(in crate::search::catalogue) candidates: Vec<Candidate>,
    /// Absolute paths of the permission-denied frontiers from the checkpoint.
    pub(in crate::search::catalogue) denied: HashMap<PathBuf, i32>,
}

pub(in crate::search::catalogue) struct Candidate {
    pub(in crate::search::catalogue) relative: PathBuf,
    pub(in crate::search::catalogue) id: u64,
    pub(in crate::search::catalogue) ordinal: u32,
    pub(in crate::search::catalogue) score: (u8, u32),
    pub(in crate::search::catalogue) kind: EntryKind,
    pub(in crate::search::catalogue) attributes: u32,
}

pub(in crate::search::catalogue) fn scan(
    root: &Path,
    stamp: &Stamp,
    pages: CataloguePages<'_>,
    plan: &MatchPlan,
    limit: usize,
) -> Result<Option<Projection>, String> {
    if stamp.version != VERSION
        || !matches!(plan, MatchPlan::Terms { terms, .. } if terms.len() == 1 && !terms[0].is_empty())
    {
        return Ok(None);
    }
    let pool = super::super::directory_pool();
    let in_flight = pool.map_or(2, |pool| pool.current_num_threads().saturating_mul(2));
    // Half of the projection budget is reserved for page results. The disk
    // reader accounts for borrowed input pages independently.
    let page_limit = (limit / 2) / in_flight;
    let mut proof = match Proof::new(root, stamp.rows, stamp.directories, limit - limit / 2) {
        Some(proof) => proof,
        None => return Ok(None),
    };
    let hasher = RandomState::new();
    if !pages.visit(
        |bytes| decode_page(bytes, stamp.rows, plan, &hasher, page_limit),
        |page| proof.consume(page).is_some(),
        pool,
    )? {
        return Ok(None);
    }
    Ok(proof.finish())
}

struct PageProof {
    records: Vec<RecordProof>,
    candidates: Vec<Candidate>,
    indirect_bytes: usize,
}

struct RecordProof {
    // Equality of directory fingerprints is enough to decline a duplicate.
    // Continuations use the exact retained parent path as well.
    fingerprint: u64,
    is_root: bool,
    parent: Option<PathBuf>,
    error: i32,
    start: usize,
    count: usize,
    order: RecordOrder,
}

fn decode_page(
    bytes: &[u8],
    total_rows: usize,
    plan: &MatchPlan,
    hasher: &RandomState,
    limit: usize,
) -> Option<PageProof> {
    if bytes.is_empty() {
        return None;
    }
    let mut input = Reader(bytes);
    let mut page = PageProof {
        records: Vec::new(),
        candidates: Vec::new(),
        indirect_bytes: 0,
    };
    let mut matcher = plan.matcher();
    while !input.0.is_empty() {
        let length = u32::from_le_bytes(input.take()?) as usize;
        let record = input.bytes(length)?;
        decode_record(record, total_rows, hasher, &mut matcher, &mut page, limit)?;
    }
    Some(page)
}

fn decode_record(
    bytes: &[u8],
    total_rows: usize,
    hasher: &RandomState,
    matcher: &mut MatchMode<'_>,
    page: &mut PageProof,
    limit: usize,
) -> Option<()> {
    let mut input = Reader(bytes);
    let (fingerprint, is_root) = read_name(&mut input, MAX_PARENT_BYTES, |name| match name {
        DirectoryName::Os(name) => relative_identity(Path::new(name), hasher),
        #[cfg(windows)]
        DirectoryName::Wide(_) => relative_identity(Path::new(&owned_name(name)), hasher),
    })?;
    let error = i32::from_le_bytes(input.take()?);
    let start = u32::from_le_bytes(input.take()?) as usize;
    let count = u16::from_le_bytes(input.take()?) as usize;
    if count > PAGE_ROWS
        || (error != 0
            && (is_root
                || count != 0
                || start != 0
                || io::Error::from_raw_os_error(error).kind() != io::ErrorKind::PermissionDenied))
    {
        return None;
    }
    let mut parent = None;
    let match_start = page.candidates.len();
    for index in 0..count {
        let id = u64::from_le_bytes(input.take()?);
        let attributes = u32::from_le_bytes(input.take()?);
        let [flags] = input.take()?;
        if id == 0 || flags & RESERVED_FLAG != 0 {
            return None;
        }
        let kind = match flags & 3 {
            0 => EntryKind::Directory,
            1 => EntryKind::File,
            2 => EntryKind::Other,
            _ => return None,
        };
        if flags & HAS_SIZE != 0 {
            input.take::<8>()?;
        }
        input.time((flags >> CREATED_SHIFT) & TIME_MASK)?;
        input.time((flags >> MODIFIED_SHIFT) & TIME_MASK)?;
        let candidate = read_name(&mut input, MAX_NAME_BYTES, |name| {
            if !valid_entry_name(&name) {
                return None;
            }
            Some(match name {
                DirectoryName::Os(name) => matcher
                    .score(&name.to_string_lossy())
                    .map(|score| (score, name.to_owned())),
                #[cfg(windows)]
                DirectoryName::Wide(_) => {
                    let name = owned_name(name);
                    matcher
                        .score(&name.to_string_lossy())
                        .map(|score| (score, name))
                }
            })
        })?;
        let Some((score, name)) = candidate else {
            continue;
        };
        if page.candidates.len() == RESULT_LIMIT {
            return None;
        }
        if parent.is_none() {
            parent = Some(PathBuf::from(Reader(bytes).string::<true>()?));
        }
        let relative = parent.as_ref()?.join(name);
        page.indirect_bytes = page.indirect_bytes.checked_add(relative.capacity())?;
        let remaining = limit.checked_sub(page.indirect_bytes)?.checked_sub(
            page.records
                .capacity()
                .checked_mul(size_of::<RecordProof>())?,
        )?;
        reserve_one(&mut page.candidates, remaining)?;
        page.candidates.push(Candidate {
            relative,
            id,
            ordinal: u32::try_from(index).ok()?,
            score,
            kind,
            attributes,
        });
    }
    let order = parse_order(&mut input, start, count, total_rows)?;
    if !input.0.is_empty() {
        return None;
    }
    for candidate in &mut page.candidates[match_start..] {
        let mut local = candidate.ordinal;
        let mut absolute = None;
        for run in &order.runs {
            let length = u32::from(run.len);
            if local < length {
                absolute = run.first.checked_add(local);
                break;
            }
            local -= length;
        }
        candidate.ordinal = absolute?;
    }
    let keep_parent = count == PAGE_ROWS || start != 0 || error != 0;
    if keep_parent && parent.is_none() {
        parent = Some(PathBuf::from(Reader(bytes).string::<true>()?));
    }
    if keep_parent {
        page.indirect_bytes = page
            .indirect_bytes
            .checked_add(parent.as_ref()?.capacity())?;
    }
    if order.runs.spilled() {
        page.indirect_bytes = page
            .indirect_bytes
            .checked_add(order.runs.capacity().checked_mul(size_of::<Run>())?)?;
    }
    let remaining = limit.checked_sub(page.indirect_bytes)?.checked_sub(
        page.candidates
            .capacity()
            .checked_mul(size_of::<Candidate>())?,
    )?;
    reserve_one(&mut page.records, remaining)?;
    page.records.push(RecordProof {
        fingerprint,
        is_root,
        parent: keep_parent.then_some(parent).flatten(),
        error,
        start,
        count,
        order,
    });
    Some(())
}

fn read_name<T>(
    input: &mut Reader<'_>,
    max_bytes: usize,
    consume: impl FnOnce(DirectoryName<'_>) -> Option<T>,
) -> Option<T> {
    let length = u32::from_le_bytes(*input.0.first_chunk::<4>()?);
    let bytes = if length & WIDE_STRING == 0 {
        length as usize
    } else {
        ((length & !WIDE_STRING) as usize).checked_mul(2)?
    };
    if bytes > max_bytes {
        return None;
    }
    input.name::<true, _>(consume)
}

fn relative_identity(path: &Path, hasher: &RandomState) -> Option<(u64, bool)> {
    path.components().all(
        |part| matches!(part, Component::Normal(name) if !name.as_encoded_bytes().contains(&b':')),
    ).then(|| (hasher.hash_one(path), path.as_os_str().is_empty()))
}

#[cfg(windows)]
fn owned_name(name: DirectoryName<'_>) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    match name {
        DirectoryName::Os(name) => name.to_owned(),
        DirectoryName::Wide(units) => OsString::from_wide(units),
    }
}

fn reserve_one<T>(items: &mut Vec<T>, available: usize) -> Option<()> {
    let max = available.checked_div(size_of::<T>())?;
    if items.len() >= max {
        return None;
    }
    if items.len() == items.capacity() {
        let capacity = items.capacity().saturating_mul(2).max(4).min(max);
        items.try_reserve_exact(capacity - items.len()).ok()?;
    }
    (items.capacity() <= max).then_some(())
}

struct Continuation {
    parent: PathBuf,
    next: usize,
    end: usize,
    previous_run_end: usize,
}

struct Proof<'a> {
    root: &'a Path,
    limit: usize,
    total_rows: usize,
    total_dirs: usize,
    rows: usize,
    dirs: usize,
    saw_root: bool,
    directory_keys: Vec<u64>,
    ordinals: Vec<u64>,
    continuation: Option<Continuation>,
    candidates: Vec<Candidate>,
    denials: Vec<(PathBuf, i32)>,
    indirect_bytes: usize,
}

impl<'a> Proof<'a> {
    fn new(root: &'a Path, rows: usize, dirs: usize, limit: usize) -> Option<Self> {
        u32::try_from(rows).ok()?;
        // Every listed folder except the root has a directory row.
        if dirs == 0 || dirs - 1 > rows {
            return None;
        }
        let words = rows.div_ceil(u64::BITS as usize);
        let keys = dirs.checked_add(MAX_DENIED)?;
        if words.checked_add(keys)?.checked_mul(size_of::<u64>())? > limit {
            return None;
        }
        let mut ordinals = Vec::new();
        ordinals.try_reserve_exact(words).ok()?;
        ordinals.resize(words, 0);
        let mut directory_keys = Vec::new();
        directory_keys.try_reserve_exact(keys).ok()?;
        let proof = Self {
            root,
            limit,
            total_rows: rows,
            total_dirs: dirs,
            rows: 0,
            dirs: 0,
            saw_root: false,
            directory_keys,
            ordinals,
            continuation: None,
            candidates: Vec::new(),
            denials: Vec::new(),
            indirect_bytes: 0,
        };
        proof.remaining().map(|_| proof)
    }

    fn remaining(&self) -> Option<usize> {
        self.limit
            .checked_sub(self.indirect_bytes)?
            .checked_sub(
                self.directory_keys
                    .capacity()
                    .checked_mul(size_of::<u64>())?,
            )?
            .checked_sub(self.ordinals.capacity().checked_mul(size_of::<u64>())?)?
            .checked_sub(
                self.continuation
                    .as_ref()
                    .map_or(0, |tail| tail.parent.capacity()),
            )
    }

    fn consume(&mut self, page: PageProof) -> Option<()> {
        for record in page.records {
            self.consume_record(record)?;
        }
        for hit in page.candidates {
            if self.candidates.len() == RESULT_LIMIT {
                return None;
            }
            self.indirect_bytes = self.indirect_bytes.checked_add(hit.relative.capacity())?;
            let remaining = self.remaining()?.checked_sub(
                self.denials
                    .capacity()
                    .checked_mul(size_of::<(PathBuf, i32)>())?,
            )?;
            reserve_one(&mut self.candidates, remaining)?;
            self.candidates.push(hit);
        }
        Some(())
    }

    fn consume_record(&mut self, record: RecordProof) -> Option<()> {
        let (range_end, mut previous_run_end) = if record.start == 0 {
            let range = record.order.range?;
            if self.directory_keys.len() == self.directory_keys.capacity()
                || range.is_empty() != (record.count == 0)
                || record.order.runs.first().map(|run| run.first as usize)
                    != (record.count != 0).then_some(range.start)
            {
                return None;
            }
            self.directory_keys.push(record.fingerprint);
            self.continuation = None;
            if record.is_root {
                if self.saw_root || range != (0..self.total_rows) {
                    return None;
                }
                self.saw_root = true;
            }
            if record.error != 0 {
                if self.denials.len() == MAX_DENIED || !range.is_empty() {
                    return None;
                }
                let path = self.root.join(record.parent?);
                self.indirect_bytes = self.indirect_bytes.checked_add(path.capacity())?;
                let remaining = self.remaining()?.checked_sub(
                    self.candidates
                        .capacity()
                        .checked_mul(size_of::<Candidate>())?,
                )?;
                reserve_one(&mut self.denials, remaining)?;
                self.denials.push((path, record.error));
                return Some(());
            }
            self.dirs += 1;
            if self.dirs > self.total_dirs {
                return None;
            }
            (range.end, range.start)
        } else {
            let previous = self.continuation.take()?;
            if record.parent.as_ref() != Some(&previous.parent) || record.start != previous.next {
                return None;
            }
            (previous.end, previous.previous_run_end)
        };
        for run in record.order.runs {
            let first = run.first as usize;
            let end = first.checked_add(usize::from(run.len))?;
            if first < previous_run_end || end > range_end {
                return None;
            }
            occupy(&mut self.ordinals, first, end)?;
            previous_run_end = end;
        }
        self.rows = self.rows.checked_add(record.count)?;
        if self.rows > self.total_rows {
            return None;
        }
        if record.count == PAGE_ROWS {
            self.continuation = Some(Continuation {
                parent: record.parent?,
                next: record.start.checked_add(record.count)?,
                end: range_end,
                previous_run_end,
            });
        }
        let retained = self
            .candidates
            .capacity()
            .checked_mul(size_of::<Candidate>())?
            .checked_add(
                self.denials
                    .capacity()
                    .checked_mul(size_of::<(PathBuf, i32)>())?,
            )?;
        self.remaining()?.checked_sub(retained)?;
        Some(())
    }

    fn finish(mut self) -> Option<Projection> {
        // Disjoint in-bounds runs covering exactly total_rows prove there
        // were no missing ordinals without an additional pass over the bits.
        if !self.saw_root || self.dirs != self.total_dirs || self.rows != self.total_rows {
            return None;
        }
        self.directory_keys.sort_unstable();
        if self
            .directory_keys
            .windows(2)
            .any(|pair| pair[0] == pair[1])
        {
            return None;
        }
        let mut unique = HashSet::new();
        unique.try_reserve(self.candidates.len()).ok()?;
        if !self
            .candidates
            .iter()
            .all(|hit| unique.insert(hit.relative.as_path()))
        {
            return None;
        }
        self.candidates.sort_unstable_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| left.ordinal.cmp(&right.ordinal))
        });
        drop(self.directory_keys);
        drop(self.ordinals);
        let mut denied = HashMap::new();
        denied.try_reserve(self.denials.len()).ok()?;
        for (path, code) in self.denials {
            if denied.insert(path, code).is_some() {
                return None;
            }
        }
        Some(Projection {
            candidates: self.candidates,
            denied,
        })
    }
}

fn occupy(words: &mut [u64], mut first: usize, end: usize) -> Option<()> {
    let width = u64::BITS as usize;
    while first < end {
        let word = words.get_mut(first / width)?;
        let shift = first % width;
        let length = (end - first).min(width - shift);
        let mask = (u64::MAX >> (width - length)) << shift;
        if *word & mask != 0 {
            return None;
        }
        *word |= mask;
        first += length;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, ops::Range};

    use crate::search::Options;

    use super::{super::string, *};

    fn frame(
        parent: &str,
        start: u32,
        rows: &[(u64, u32, u8, &OsStr)],
        range: Option<Range<u32>>,
        runs: &[(u32, u16)],
        error: i32,
    ) -> Vec<u8> {
        let mut record = Vec::new();
        string(&mut record, OsStr::new(parent));
        record.extend_from_slice(&error.to_le_bytes());
        record.extend_from_slice(&start.to_le_bytes());
        record.extend_from_slice(&(rows.len() as u16).to_le_bytes());
        for &(id, attributes, kind, name) in rows {
            record.extend_from_slice(&id.to_le_bytes());
            record.extend_from_slice(&attributes.to_le_bytes());
            record.push(kind);
            string(&mut record, name);
        }
        if let Some(range) = range {
            record.extend_from_slice(&range.start.to_le_bytes());
            record.extend_from_slice(&range.end.to_le_bytes());
        }
        record.extend_from_slice(&(runs.len() as u16).to_le_bytes());
        for &(first, count) in runs {
            record.extend_from_slice(&first.to_le_bytes());
            record.extend_from_slice(&count.to_le_bytes());
        }
        let mut result = (record.len() as u32).to_le_bytes().to_vec();
        result.extend_from_slice(&record);
        result
    }

    fn project(pages: &[Vec<u8>], rows: usize, dirs: usize, needle: &str) -> Option<Projection> {
        let plan = MatchPlan::new(needle, Options::default()).ok()?;
        let hasher = RandomState::new();
        let mut proof = Proof::new(Path::new("root"), rows, dirs, 4 * 1024 * 1024)?;
        for bytes in pages {
            proof.consume(decode_page(bytes, rows, &plan, &hasher, 4 * 1024 * 1024)?)?;
        }
        proof.finish()
    }

    #[test]
    fn saved_names_use_production_rank_and_ordinals_instead_of_page_order() {
        let root = frame(
            "",
            0,
            &[
                (2, 16, 0, OsStr::new("child")),
                (7, 32, 1, OsStr::new("key.log")),
            ],
            Some(0..3),
            &[(0, 1), (2, 1)],
            0,
        );
        let child = frame(
            "child",
            0,
            &[(8, 128, 1, OsStr::new("KEY"))],
            Some(1..2),
            &[(1, 1)],
            0,
        );
        let result = project(&[root.clone(), child.clone()], 3, 2, "key").unwrap();
        assert_eq!(result.candidates.len(), 2);
        let first = &result.candidates[0];
        assert_eq!(first.relative, Path::new("child").join("KEY"));
        assert_eq!(
            (first.id, first.ordinal, first.score, first.attributes),
            (8, 1, (3, 0), 128)
        );
        assert_eq!(first.kind, EntryKind::File);
        assert_eq!(result.candidates[1].ordinal, 2);
        let result = project(&[root, child], 3, 2, "ke").unwrap();
        assert_eq!(result.candidates[0].score, result.candidates[1].score);
        assert_eq!(result.candidates[0].ordinal, 1);
    }

    #[test]
    fn duplicate_ordinals_and_folders_decline_with_matching_stamp_totals() {
        let root = frame(
            "",
            0,
            &[
                (2, 16, 0, OsStr::new("child")),
                (7, 32, 1, OsStr::new("key.log")),
            ],
            Some(0..3),
            &[(0, 1), (2, 1)],
            0,
        );
        let child = frame(
            "child",
            0,
            &[(8, 128, 1, OsStr::new("KEY"))],
            Some(2..3),
            &[(2, 1)],
            0,
        );
        assert!(project(&[root, child], 3, 2, "key").is_none());

        let with_dirs = frame(
            "",
            0,
            &[(2, 16, 0, OsStr::new("x")), (3, 16, 0, OsStr::new("y"))],
            Some(0..2),
            &[(0, 2)],
            0,
        );
        let duplicate = frame("x", 0, &[], Some(1..1), &[], 0);
        assert!(project(&[with_dirs, duplicate.clone(), duplicate], 2, 3, "x").is_none());
    }

    #[test]
    fn continuation_requires_exact_boundary_and_parent_across_bundles() {
        let first = frame(
            "",
            0,
            &[(1, 32, 1, OsStr::new("a")); PAGE_ROWS],
            Some(0..257),
            &[(0, 256)],
            0,
        );
        let row = [(9, 32, 1, OsStr::new("report"))];
        let next = frame("", 256, &row, None, &[(256, 1)], 0);
        let result = project(&[first.clone(), next], 257, 1, "report").unwrap();
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].ordinal, 256);
        let different_parent = frame("other", 256, &row, None, &[(256, 1)], 0);
        assert!(project(&[first, different_parent], 257, 1, "report").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn permission_denials_and_unpaired_surrogates_stay_lossless() {
        use std::os::windows::ffi::OsStringExt;

        let wide = OsString::from_wide(&[0xd800, b'K' as u16, b'E' as u16, b'Y' as u16]);
        let root = frame(
            "",
            0,
            &[(2, 16, 0, OsStr::new("closed")), (7, 32, 1, &wide)],
            Some(0..2),
            &[(0, 2)],
            0,
        );
        let denied = frame("closed", 0, &[], Some(1..1), &[], 5);
        let result = project(&[root, denied], 2, 1, "key").unwrap();
        assert_eq!(result.candidates[0].relative.as_os_str(), wide.as_os_str());
        assert_eq!(
            result.denied.get(&Path::new("root").join("closed")),
            Some(&5)
        );
    }

    #[test]
    fn cap_boundary_declines_instead_of_reporting_partial_matches() {
        let names = (0..=RESULT_LIMIT)
            .map(|n| format!("match-{n}"))
            .collect::<Vec<_>>();
        let rows = names
            .iter()
            .map(|name| (3, 32, 1, OsStr::new(name)))
            .collect::<Vec<_>>();
        let count = RESULT_LIMIT as u32;
        let page = frame(
            "",
            0,
            &rows[..RESULT_LIMIT],
            Some(0..count),
            &[(0, count as u16)],
            0,
        );
        assert_eq!(
            project(&[page], RESULT_LIMIT, 1, "match")
                .unwrap()
                .candidates
                .len(),
            RESULT_LIMIT
        );
        let count = RESULT_LIMIT as u32 + 1;
        let page = frame("", 0, &rows, Some(0..count), &[(0, count as u16)], 0);
        assert!(project(&[page], RESULT_LIMIT + 1, 1, "match").is_none());
    }
}

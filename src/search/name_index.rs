use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    hash::{BuildHasher, BuildHasherDefault, Hash, Hasher, RandomState},
    mem::size_of,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use rayon::prelude::*;
use regex_syntax::hir::{Class, Hir, HirKind};
use roaring::RoaringBitmap;

use super::{
    Filter, IndexMemoryLimits, Target, index_memory_limits, row_text,
    rows::{RowRef, Rows, WeakRows},
};
#[cfg(test)]
use crate::browser::Entry;
use crate::browser::EntryKind;

const PARALLEL_BUILD_ROWS: usize = 16_384;
const BASE_BUILD_SHARDS: usize = 4;
const ROWS_PER_BUILD_SHARD: usize = 65_536;
const BYTES_PER_BUILD_SHARD: usize = 12 * 1024 * 1024;
const BUDGET_CHECK_ROWS: usize = 4_096;
const BUDGET_CHECK_WORK: usize = 512 * 1024;
const CACHE_PRUNE_INTERVAL: Duration = Duration::from_secs(5);
const ASCII_CHARACTERS: usize = 128;
const UNICODE_BUCKETS: usize = 256;
const CHARACTER_SLOTS: usize = ASCII_CHARACTERS + UNICODE_BUCKETS;

static EXACT_FINGERPRINTS: LazyLock<RandomState> = LazyLock::new(RandomState::new);

static BUILD_POOL: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
    let workers = thread::available_parallelism().map_or(1, |cores| cores.get());
    #[cfg(test)]
    let workers = std::env::var("ALTOVE_TEST_NAME_INDEX_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|&count| (1..=workers).contains(&count))
        .unwrap_or(workers);
    if workers < 2 {
        return None;
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .thread_name(|index| format!("altove-name-index-{index}"))
        .start_handler(|_| super::lower_index_priority())
        .build()
        .ok()
});

struct Scope {
    entries: Rows,
    path_root: Option<PathBuf>,
}

impl Scope {
    fn build_pool(&self) -> Option<&'static rayon::ThreadPool> {
        (self.entries.len() >= PARALLEL_BUILD_ROWS)
            .then(|| BUILD_POOL.as_ref())
            .flatten()
    }
}

#[derive(Clone)]
struct ScopeKey {
    source: WeakRows,
    path_root: Option<PathBuf>,
}

impl ScopeKey {
    fn matches(&self, source: &WeakRows, path_root: Option<&Path>) -> bool {
        self.source.ptr_eq(source) && self.path_root.as_deref() == path_root
    }
}

struct Cached {
    source: WeakRows,
    path_root: Option<PathBuf>,
    index: Option<Arc<Index>>,
    bytes: usize,
}

struct Cache {
    scopes: VecDeque<Cached>,
    updates: flume::Sender<ScopeKey>,
    queued: Option<ScopeKey>,
    building: Option<ScopeKey>,
}

impl Cache {
    fn begin(&mut self, key: &ScopeKey) {
        if self
            .queued
            .as_ref()
            .is_some_and(|queued| queued.matches(&key.source, key.path_root.as_deref()))
        {
            self.queued = None;
        }
        self.building = Some(key.clone());
    }

    fn prune(&mut self) {
        self.scopes.retain(|scope| scope.source.strong_count() != 0);
    }

    fn reserve(&mut self, extra: usize, limit: usize) {
        self.prune();
        if limit == usize::MAX {
            return;
        }
        let mut available = limit.saturating_sub(extra);
        let keep = self
            .scopes
            .iter()
            .rev()
            .take_while(|scope| {
                let Some(remaining) = available.checked_sub(scope.bytes) else {
                    return false;
                };
                available = remaining;
                true
            })
            .count();
        drop(self.scopes.drain(..self.scopes.len() - keep));
    }

    fn reconfigure(&mut self, limit: usize) {
        self.scopes.retain(|scope| scope.index.is_some());
        self.reserve(0, limit);
    }

    fn finish(
        &mut self,
        scope: Scope,
        index: Option<Arc<Index>>,
        budget: &BuildBudget<'_>,
        limits: IndexMemoryLimits,
    ) {
        self.building = None;
        if budget
            .source
            .is_some_and(|source| source.strong_count() <= 1)
        {
            return;
        }
        if index.is_none()
            && (budget.interrupted.load(Ordering::Relaxed) || budget.limits != limits)
        {
            // A failed build under stale limits must be retried under the
            // currently selected limit on the next query.
            return;
        }
        let overhead = size_of::<Cached>() + scope.path_root.as_ref().map_or(0, PathBuf::capacity);
        let Some(available) = limits.candidate_cache.checked_sub(overhead) else {
            return;
        };
        let index = index.filter(|index| index.bytes <= limits.candidate_build.min(available));
        let bytes = overhead + index.as_ref().map_or(0, |index| index.bytes);
        self.reserve(bytes, limits.candidate_cache);
        self.scopes.push_back(Cached {
            source: scope.entries.downgrade(),
            path_root: scope.path_root,
            index,
            bytes,
        });
    }
}

struct BuildBudget<'a> {
    limits: IndexMemoryLimits,
    used: AtomicUsize,
    interrupted: AtomicBool,
    cache: Option<&'a Mutex<Cache>>,
    source: Option<&'a WeakRows>,
}

impl<'a> BuildBudget<'a> {
    fn new(limits: IndexMemoryLimits, cache: Option<&'a Mutex<Cache>>) -> Self {
        Self {
            limits,
            used: AtomicUsize::new(0),
            interrupted: AtomicBool::new(false),
            cache,
            source: None,
        }
    }

    fn account(&self, previous: usize, current: usize) -> Option<()> {
        if !self.active() {
            return None;
        }
        let used = self
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                let total = used.checked_sub(previous)?.checked_add(current)?;
                (total <= self.limits.candidate_build).then_some(total)
            })
            .ok()?;
        if let Some(cache) = self.cache {
            let mut cache = cache.lock().unwrap();
            let limits = index_memory_limits();
            let total = used - previous + current;
            if total > limits.candidate_build.min(limits.candidate_cache) {
                self.interrupted.store(true, Ordering::Relaxed);
                return None;
            }
            cache.reserve(total, limits.candidate_cache);
        }
        Some(())
    }

    fn active(&self) -> bool {
        !self.interrupted.load(Ordering::Relaxed)
            && self.source.is_none_or(|source| source.strong_count() > 1)
    }

    fn unlimited(&self) -> bool {
        self.limits.candidate_build == usize::MAX && self.limits.candidate_cache == usize::MAX
    }
}

static CACHE: LazyLock<Option<Mutex<Cache>>> = LazyLock::new(|| {
    let (updates, receive) = flume::bounded::<ScopeKey>(1);
    thread::Builder::new()
        .name("altove-name-index".into())
        .spawn(move || {
            super::lower_index_priority();
            let Some(cache) = CACHE.as_ref() else { return };
            #[cfg(test)]
            let trace = std::env::var_os("ALTOVE_TEST_TRACE_NAME_INDEX").is_some();
            loop {
                let key = match receive.recv_timeout(CACHE_PRUNE_INTERVAL) {
                    Ok(key) => key,
                    Err(flume::RecvTimeoutError::Timeout) => {
                        // A dead Weak retains its allocation even though the
                        // catalogue no longer owns the snapshot's entries.
                        cache.lock().unwrap().prune();
                        continue;
                    }
                    Err(flume::RecvTimeoutError::Disconnected) => return,
                };
                cache.lock().unwrap().begin(&key);
                let Some(entries) = key.source.upgrade() else {
                    cache.lock().unwrap().building = None;
                    continue;
                };
                let scope = Scope {
                    entries,
                    path_root: key.path_root,
                };
                let mut budget = BuildBudget::new(index_memory_limits(), Some(cache));
                budget.source = Some(&key.source);
                #[cfg(test)]
                let started = trace.then(std::time::Instant::now);
                let index = Index::build(&scope, &budget, scope.build_pool()).map(Arc::new);
                #[cfg(test)]
                if let Some(started) = started {
                    let status = if !budget.active() {
                        "interrupted"
                    } else if index.is_some() {
                        "built"
                    } else {
                        "rejected"
                    };
                    eprintln!(
                        "candidate index {status}: path={}, rows={}, bytes={}, time={:?}",
                        scope.path_root.is_some(),
                        scope.entries.len(),
                        index.as_ref().map_or(0, |index| index.bytes),
                        started.elapsed(),
                    );
                }
                let mut cache = cache.lock().unwrap();
                cache.finish(scope, index, &budget, index_memory_limits());
            }
        })
        .ok()?;
    Some(Mutex::new(Cache {
        scopes: VecDeque::new(),
        updates,
        queued: None,
        building: None,
    }))
});

pub(super) fn memory_limit_changed() {
    if let Some(Some(cache)) = LazyLock::get(&CACHE) {
        let mut cache = cache.lock().unwrap();
        cache.reconfigure(index_memory_limits().candidate_cache);
    }
}

pub(super) fn lookup(entries: &Rows, path_root: Option<&Path>) -> Option<Arc<Index>> {
    if u32::try_from(entries.len()).is_err() {
        return None;
    }
    let mut cache = CACHE.as_ref()?.lock().unwrap();
    let source = entries.downgrade();
    if let Some(at) = cache
        .scopes
        .iter()
        .position(|saved| saved.source.ptr_eq(&source) && saved.path_root.as_deref() == path_root)
    {
        let found = cache.scopes.remove(at).unwrap();
        let result = found.index.clone();
        cache.scopes.push_back(found);
        return result;
    }
    let pending = [cache.building.as_ref(), cache.queued.as_ref()]
        .into_iter()
        .flatten()
        .any(|key| key.matches(&source, path_root));
    if !pending {
        cache.prune();
        let key = ScopeKey {
            source,
            path_root: path_root.map(Path::to_path_buf),
        };
        if cache.updates.try_send(key.clone()).is_ok() {
            cache.queued = Some(key);
        }
    }
    None
}

#[derive(Default)]
pub(super) struct Index {
    exact: Vec<ExactTable>,
    exact_row_bytes: usize,
    grams: HashMap<u32, RoaringBitmap>,
    extensions: HashMap<String, RoaringBitmap>,
    kinds: [RoaringBitmap; 3],
    attrs: HashMap<u32, RoaringBitmap>,
    characters: CharacterPostings,
    bytes: usize,
}

type ExactTable = HashMap<ExactFingerprint, ExactRows, BuildHasherDefault<FingerprintHasher>>;

#[derive(Clone, Copy, Eq, PartialEq)]
struct ExactFingerprint(u64);

impl Hash for ExactFingerprint {
    fn hash<H: Hasher>(&self, hasher: &mut H) {
        hasher.write_u64(self.0);
    }
}

// The process-seeded fingerprint already has uniformly distributed bits.
// Reuse it directly as the bucket hash for this table's single key type.
#[derive(Default)]
struct FingerprintHasher(u64);

impl Hasher for FingerprintHasher {
    fn write(&mut self, _: &[u8]) {
        unreachable!("exact fingerprints use write_u64");
    }

    fn write_u64(&mut self, fingerprint: u64) {
        self.0 = fingerprint;
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

enum ExactRows {
    One(u32),
    Many(Vec<u32>),
}

impl ExactRows {
    fn allocation_bytes(&self) -> usize {
        match self {
            Self::One(_) => 0,
            Self::Many(rows) => rows.capacity() * size_of::<u32>(),
        }
    }

    fn push(&mut self, row: u32) {
        match self {
            Self::One(first) => *self = Self::Many(vec![*first, row]),
            Self::Many(rows) => rows.push(row),
        }
    }

    fn as_slice(&self) -> &[u32] {
        match self {
            Self::One(row) => std::slice::from_ref(row),
            Self::Many(rows) => rows,
        }
    }
}

struct CharacterPostings {
    rows: [RoaringBitmap; CHARACTER_SLOTS],
}

struct PathGramRun {
    prefix: Vec<u8>,
    first: u32,
}

impl PathGramRun {
    fn suffix<'a>(
        &mut self,
        text: &'a [u8],
        row: u32,
        postings: &mut HashMap<u32, RoaringBitmap>,
    ) -> &'a [u8] {
        let split = text
            .iter()
            .rposition(|&byte| byte == std::path::MAIN_SEPARATOR as u8)
            .map_or(0, |position| position + 1);
        let prefix = &text[..split];
        if prefix != self.prefix.as_slice() {
            self.flush(row, postings);
            self.prefix.clear();
            self.prefix.extend_from_slice(prefix);
        }
        // The name portion also includes the windows that span the final
        // separator. Internal directory grams are written once for the run.
        &text[split.saturating_sub(2)..]
    }

    fn flush(&mut self, end: u32, postings: &mut HashMap<u32, RoaringBitmap>) {
        if self.first == end {
            return;
        }
        for gram in grams(&self.prefix) {
            let rows = postings.entry(gram).or_default();
            if end - self.first == 1 {
                rows.insert(self.first);
            } else {
                rows.insert_range(self.first..end);
            }
        }
        self.first = end;
    }
}

impl Default for CharacterPostings {
    fn default() -> Self {
        Self {
            rows: std::array::from_fn(|_| RoaringBitmap::new()),
        }
    }
}

impl CharacterPostings {
    fn insert(&mut self, folded: &str, row: u32) {
        if folded.is_ascii() {
            let mut mask = 0_u128;
            for byte in folded.bytes() {
                mask |= 1 << byte;
            }
            while mask != 0 {
                self.rows[mask.trailing_zeros() as usize].insert(row);
                mask &= mask - 1;
            }
            return;
        }
        let mut mask = [0_u64; CHARACTER_SLOTS / u64::BITS as usize];
        for character in folded.chars() {
            let slot = character_slot(character);
            mask[slot / u64::BITS as usize] |= 1 << (slot % u64::BITS as usize);
        }
        for (base, mut bits) in self.rows.chunks_exact_mut(u64::BITS as usize).zip(mask) {
            while bits != 0 {
                base[bits.trailing_zeros() as usize].insert(row);
                bits &= bits - 1;
            }
        }
    }

    fn merge(&mut self, other: Self) {
        for (base, added) in self.rows.iter_mut().zip(other.rows) {
            *base |= added;
        }
    }

    fn bytes(&self) -> usize {
        self.rows.iter().map(posting_bytes).sum()
    }

    fn candidates(
        &self,
        characters: impl Iterator<Item = char>,
        cancelled: &AtomicBool,
    ) -> Option<Cow<'_, RoaringBitmap>> {
        let mut slots: Vec<_> = characters.map(character_slot).collect();
        slots.sort_unstable();
        slots.dedup();
        intersect(
            slots.into_iter().map(|slot| &self.rows[slot]).collect(),
            cancelled,
        )
    }
}

impl Index {
    #[cfg(test)]
    pub(super) fn for_test(entries: Arc<[Entry]>, path_root: Option<&Path>) -> Self {
        let scope = Scope {
            entries: Rows::Listing(entries),
            path_root: path_root.map(Path::to_path_buf),
        };
        Self::build(
            &scope,
            &BuildBudget::new(index_memory_limits(), None),
            scope.build_pool(),
        )
        .unwrap()
    }

    #[cfg(test)]
    pub(super) fn serial_for_test(entries: &[Entry], path_root: Option<&Path>) -> Self {
        Self::build_chunk(
            entries.iter().map(RowRef::from),
            0,
            path_root,
            &BuildBudget::new(index_memory_limits(), None),
        )
        .unwrap()
    }

    fn build(
        scope: &Scope,
        budget: &BuildBudget<'_>,
        pool: Option<&rayon::ThreadPool>,
    ) -> Option<Self> {
        let root = scope.path_root.as_deref();
        let row_count = scope.entries.len();
        let Some(pool) = pool else {
            return Self::build_chunk(scope.entries.range(0..row_count)?, 0, root, budget);
        };
        let shards = build_shards(
            row_count,
            pool.current_num_threads(),
            budget.limits.candidate_build,
        );
        let chunk_rows = row_count.div_ceil(shards);
        pool.install(|| {
            let mut indexes: Vec<_> = (0..row_count.div_ceil(chunk_rows))
                .into_par_iter()
                .map(|chunk| {
                    let start = chunk * chunk_rows;
                    let end = start + chunk_rows.min(row_count - start);
                    let entries = scope.entries.range(start..end)?;
                    Self::build_chunk(entries, start, root, budget)
                })
                .collect();
            while indexes.len() > 1 {
                if indexes.iter().any(Option::is_none) {
                    return None;
                }
                // Every pair holds consecutive ranges. The earlier range
                // stays first at each level, including exact-name duplicates.
                indexes = indexes
                    .par_chunks_mut(2)
                    .map(|pair| {
                        let mut left = pair[0].take()?;
                        if let Some(right) = pair.get_mut(1) {
                            let right = right.take()?;
                            let previous = left.bytes.checked_add(right.bytes)?;
                            left.merge(right);
                            left.bytes = left.estimated_bytes();
                            budget.account(previous, left.bytes)?;
                        }
                        Some(left)
                    })
                    .collect();
            }
            indexes.pop().flatten()
        })
    }

    fn build_chunk<'entry>(
        entries: impl ExactSizeIterator<Item = RowRef<'entry>>,
        start: usize,
        root: Option<&Path>,
        budget: &BuildBudget<'_>,
    ) -> Option<Self> {
        let row_count = entries.len();
        let mut index = Self {
            exact: vec![ExactTable::default()],
            ..Self::default()
        };
        let mut work = 0;
        let mut fold_buffer = String::new();
        let mut path_buffer = String::new();
        let exact_hasher = &*EXACT_FINGERPRINTS;
        let mut path_run = PathGramRun {
            prefix: Vec::new(),
            first: u32::try_from(start).ok()?,
        };
        let target = if root.is_some() {
            Target::Path
        } else {
            Target::Name
        };
        for (offset, entry) in entries.enumerate() {
            let row = u32::try_from(start + offset).ok()?;
            let original = row_text(entry, target, root, &mut path_buffer);
            let text: &str = if is_folded_ascii(&original) {
                &original
            } else {
                fold_into(&original, &mut fold_buffer);
                &fold_buffer
            };
            index.characters.insert(text, row);
            let gram_count = index.grams.len();
            let text_bytes = text.as_bytes();
            let suffix = if root.is_some() {
                path_run.suffix(text_bytes, row, &mut index.grams)
            } else {
                text_bytes
            };
            for gram in grams(suffix) {
                index.grams.entry(gram).or_default().insert(row);
            }
            work += text.len() * 4 + (index.grams.len() - gram_count) * 256;
            match index.exact[0].entry(ExactFingerprint(exact_hasher.hash_one(text))) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ExactRows::One(row));
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let rows = entry.get_mut();
                    let allocated = rows.allocation_bytes();
                    rows.push(row);
                    index.exact_row_bytes += rows.allocation_bytes() - allocated;
                }
            }
            index.kinds[kind_index(entry.kind())].insert(row);
            for bit in set_bits(entry.attributes()) {
                index.attrs.entry(bit).or_default().insert(row);
            }
            if let Some(extension) = extension(entry) {
                if let Some(rows) = index.extensions.get_mut(extension.as_ref()) {
                    rows.insert(row);
                } else {
                    index
                        .extensions
                        .insert(extension.into_owned(), RoaringBitmap::from_iter([row]));
                }
            }
            if (offset + 1).is_multiple_of(BUDGET_CHECK_ROWS) || work >= BUDGET_CHECK_WORK {
                if !budget.active() {
                    return None;
                }
                if !budget.unlimited() {
                    path_run.flush(row + 1, &mut index.grams);
                    let bytes = index.estimated_bytes();
                    budget.account(index.bytes, bytes)?;
                    index.bytes = bytes;
                }
                work = 0;
            }
        }
        path_run.flush(u32::try_from(start + row_count).ok()?, &mut index.grams);
        let bytes = index.estimated_bytes();
        budget.account(index.bytes, bytes)?;
        index.bytes = bytes;
        Some(index)
    }

    fn estimated_bytes(&self) -> usize {
        size_of::<Self>()
            + self.exact.capacity() * size_of::<ExactTable>()
            + self.exact.iter().map(map_bytes).sum::<usize>()
            + self.exact_row_bytes
            + map_bytes(&self.grams)
            + map_bytes(&self.extensions)
            + self.extensions.keys().map(String::capacity).sum::<usize>()
            + map_bytes(&self.attrs)
            + self
                .grams
                .values()
                .chain(self.extensions.values())
                .chain(self.attrs.values())
                .chain(&self.kinds)
                .map(posting_bytes)
                .sum::<usize>()
            + self.characters.bytes()
    }

    fn merge(&mut self, other: Self) {
        self.exact.extend(other.exact);
        self.exact_row_bytes += other.exact_row_bytes;
        rayon::join(
            || merge_postings(&mut self.grams, other.grams),
            || {
                merge_postings(&mut self.extensions, other.extensions);
                merge_postings(&mut self.attrs, other.attrs);
                for (base, added) in self.kinds.iter_mut().zip(other.kinds) {
                    *base |= added;
                }
                self.characters.merge(other.characters);
            },
        );
    }

    // A fingerprint collision can supply extra rows. Verify each candidate
    // against its current name or path before it counts as a match.
    pub(super) fn exact_candidates(&self, query: &str) -> impl Iterator<Item = u32> + '_ {
        let fingerprint = exact_fingerprint(query);
        self.exact
            .iter()
            .filter_map(move |shard| shard.get(&fingerprint))
            .flat_map(ExactRows::as_slice)
            .copied()
    }

    #[cfg(test)]
    pub(super) fn force_exact_candidates(&mut self, query: &str, rows: Vec<u32>) {
        self.exact[0].insert(exact_fingerprint(query), ExactRows::Many(rows));
    }

    // A short folded literal uses character buckets. The matcher still
    // checks the complete literal because these buckets can overmatch.
    pub(super) fn contains(
        &self,
        query: &str,
        cancelled: &AtomicBool,
    ) -> Option<Cow<'_, RoaringBitmap>> {
        if query.len() < 3 {
            return self.characters.candidates(query.chars(), cancelled);
        }
        let mut grams: Vec<_> = grams(query.as_bytes()).collect();
        grams.sort_unstable();
        grams.dedup();
        self.candidate_rows(grams, cancelled)
    }

    pub(super) fn regex_candidates(
        &self,
        pattern: &str,
        case_insensitive: bool,
        cancelled: &AtomicBool,
    ) -> Option<Cow<'_, RoaringBitmap>> {
        let hir = regex_syntax::ParserBuilder::new()
            .case_insensitive(case_insensitive)
            .build()
            .parse(pattern)
            .ok()?;
        let required = required_grams(&hir);
        self.candidate_rows(required, cancelled)
    }

    fn candidate_rows(
        &self,
        grams: impl IntoIterator<Item = u32>,
        cancelled: &AtomicBool,
    ) -> Option<Cow<'_, RoaringBitmap>> {
        let mut postings = Vec::new();
        for gram in grams {
            let Some(rows) = self.grams.get(&gram) else {
                return Some(Cow::Owned(RoaringBitmap::new()));
            };
            postings.push(rows);
        }
        intersect(postings, cancelled)
    }

    pub(super) fn filter(
        &self,
        filter: &Filter,
        cancelled: &AtomicBool,
    ) -> Option<Cow<'_, RoaringBitmap>> {
        let mut postings = Vec::new();
        if let Some(kind) = filter.kind {
            postings.push(&self.kinds[kind_index(kind)]);
        }
        if let Some(extension) = &filter.extension {
            let Some(rows) = self.extensions.get(extension) else {
                return Some(Cow::Owned(RoaringBitmap::new()));
            };
            postings.push(rows);
        }
        for bit in set_bits(filter.required_attributes) {
            let Some(rows) = self.attrs.get(&bit) else {
                return Some(Cow::Owned(RoaringBitmap::new()));
            };
            postings.push(rows);
        }
        intersect(postings, cancelled)
    }
}

fn build_shards(rows: usize, workers: usize, budget: usize) -> usize {
    // Each shard needs its own mutable tables until the merge. More workers
    // pay off for large scopes when the configured build budget has room.
    workers
        .min(rows.div_ceil(ROWS_PER_BUILD_SHARD).max(BASE_BUILD_SHARDS))
        .min((budget / BYTES_PER_BUILD_SHARD).max(BASE_BUILD_SHARDS))
}

fn map_bytes<K, V, S>(map: &HashMap<K, V, S>) -> usize {
    let capacity = map.capacity();
    if capacity == 0 {
        return 0;
    }
    // These maps only insert. Estimate allocated buckets, including each
    // control byte and padding for a group of controls.
    (capacity + 1).next_power_of_two() * (size_of::<(K, V)>() + 1) + 16
}

fn posting_bytes(rows: &RoaringBitmap) -> usize {
    let stats = rows.statistics();
    if stats.n_containers == 0 {
        return 0;
    }
    // In roaring 0.11.3, array statistics count four bytes per u16 slot,
    // bitset statistics report capacity in bits, and run statistics are
    // serialized sizes. Allow for spare run and container vector capacity.
    let containers = (stats.n_containers as usize).next_power_of_two().max(4) * 40;
    let payload = stats.n_bytes_array_containers / 2
        + stats.n_bytes_bitset_containers / u64::from(u8::BITS)
        + stats.n_bytes_run_containers * 2
        + u64::from(stats.n_run_containers) * 16;
    containers + payload as usize
}

fn merge_postings<K: Eq + Hash>(
    index: &mut HashMap<K, RoaringBitmap>,
    added: HashMap<K, RoaringBitmap>,
) {
    for (key, rows) in added {
        *index.entry(key).or_default() |= rows;
    }
}

// Only character classes whose every choice maps to the same indexed text can
// join a literal run. An ambiguous class must never exclude a matching row.
fn literal(hir: &Hir) -> Option<String> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Some(String::new()),
        HirKind::Literal(value) => Some(folded(std::str::from_utf8(&value.0).ok()?)),
        HirKind::Class(Class::Unicode(class)) => {
            let ranges = class.ranges();
            if ranges.len() > 8 || ranges.iter().any(|range| range.start() != range.end()) {
                return None;
            }
            let indexed = |character: char| character.to_lowercase().collect::<String>();
            let representative = indexed(ranges.first()?.start());
            ranges
                .iter()
                .all(|range| indexed(range.start()) == representative)
                .then_some(representative)
        }
        HirKind::Capture(capture) => literal(&capture.sub),
        _ => None,
    }
}

pub(super) fn preview_literal(pattern: &str, case_insensitive: bool) -> String {
    let Ok(hir) = regex_syntax::ParserBuilder::new()
        .case_insensitive(case_insensitive)
        .build()
        .parse(pattern)
    else {
        return String::new();
    };
    longest_literal(&hir)
}

fn longest_literal(hir: &Hir) -> String {
    if let Some(text) = literal(hir) {
        return text;
    }
    match hir.kind() {
        HirKind::Concat(children) => {
            let mut longest = String::new();
            let mut run = String::new();
            for child in children {
                if let Some(text) = literal(child) {
                    run.push_str(&text);
                } else {
                    if run.len() > longest.len() {
                        longest = std::mem::take(&mut run);
                    }
                    run.clear();
                    let inner = longest_literal(child);
                    if inner.len() > longest.len() {
                        longest = inner;
                    }
                }
            }
            if run.len() > longest.len() {
                run
            } else {
                longest
            }
        }
        HirKind::Capture(capture) => longest_literal(&capture.sub),
        HirKind::Repetition(repetition) if repetition.min > 0 => longest_literal(&repetition.sub),
        _ => String::new(),
    }
}

fn required_grams(hir: &Hir) -> HashSet<u32> {
    if let Some(value) = literal(hir) {
        return grams(value.as_bytes()).collect();
    }
    match hir.kind() {
        HirKind::Concat(children) => {
            let mut required = HashSet::new();
            let mut run = String::new();
            for child in children {
                if let Some(value) = literal(child) {
                    run.push_str(&value);
                } else {
                    required.extend(grams(run.as_bytes()));
                    run.clear();
                    required.extend(required_grams(child));
                }
            }
            required.extend(grams(run.as_bytes()));
            required
        }
        HirKind::Alternation(children) => {
            let mut branches = children.iter().map(required_grams);
            let mut common = branches.next().unwrap_or_default();
            for branch in branches {
                common.retain(|gram| branch.contains(gram));
            }
            common
        }
        HirKind::Repetition(repetition) if repetition.min > 0 => required_grams(&repetition.sub),
        HirKind::Capture(capture) => required_grams(&capture.sub),
        _ => HashSet::new(),
    }
}

fn intersect<'a>(
    mut postings: Vec<&'a RoaringBitmap>,
    cancelled: &AtomicBool,
) -> Option<Cow<'a, RoaringBitmap>> {
    postings.sort_unstable_by_key(|rows| rows.len());
    let mut rows = Cow::Borrowed(*postings.first()?);
    if rows.is_empty() {
        return Some(rows);
    }
    for posting in postings.into_iter().skip(1) {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        *rows.to_mut() &= posting;
        if rows.is_empty() {
            break;
        }
    }
    Some(rows)
}

fn character_slot(character: char) -> usize {
    if character.is_ascii() {
        return character.to_ascii_lowercase() as usize;
    }
    // A fixed number of Unicode buckets bounds dictionary overhead. Collisions
    // only add candidates, which are always checked by the original matcher.
    let value = character as u32;
    ASCII_CHARACTERS + ((value ^ (value >> 8)) as usize % UNICODE_BUCKETS)
}

fn exact_fingerprint(text: &str) -> ExactFingerprint {
    ExactFingerprint(EXACT_FINGERPRINTS.hash_one(text))
}

fn fold_into(text: &str, folded: &mut String) {
    folded.clear();
    if text.is_ascii() {
        folded.push_str(text);
        folded.make_ascii_lowercase();
    } else {
        folded.extend(text.chars().flat_map(char::to_lowercase));
    }
}

pub(super) fn folded(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    fold_into(text, &mut folded);
    folded
}

fn is_folded_ascii(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
}

pub(super) fn extension<'a>(entry: impl Into<RowRef<'a>>) -> Option<Cow<'a, str>> {
    let entry = entry.into();
    if entry.kind() != EntryKind::File {
        return None;
    }
    let extension = Path::new(entry.name()).extension()?.to_string_lossy();
    Some(if is_folded_ascii(&extension) {
        extension
    } else {
        Cow::Owned(folded(&extension))
    })
}

fn grams(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    bytes
        .windows(3)
        .map(|s| u32::from_be_bytes([0, s[0], s[1], s[2]]))
}

fn kind_index(kind: EntryKind) -> usize {
    match kind {
        EntryKind::Directory => 0,
        EntryKind::File => 1,
        EntryKind::Other => 2,
    }
}

fn set_bits(mut mask: u32) -> impl Iterator<Item = u32> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let bit = 1 << mask.trailing_zeros();
        mask &= !bit;
        Some(bit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    use crate::search::{
        entry_text,
        local_directory::{DirectoryName, DirectoryRow},
        rows::{ListingBuilder, OrderedRows, RowLocation},
    };

    #[test]
    fn extension_borrows_lowercase_ascii_and_folds_other_file_names() {
        let entry = |name: &str, kind| Entry::new(PathBuf::from(name), name.into(), kind);
        assert_eq!(
            extension(&entry("a.txt", EntryKind::File)),
            Some(Cow::Borrowed("txt"))
        );
        assert_eq!(
            extension(&entry("a.TXT", EntryKind::File)).as_deref(),
            Some("txt")
        );
        assert_eq!(
            extension(&entry("a.Ä", EntryKind::File)).as_deref(),
            Some("ä")
        );
        assert!(extension(&entry("folder.txt", EntryKind::Directory)).is_none());
    }

    #[test]
    fn literal_candidates_keep_short_unicode_and_expanding_case_folds() {
        let entries = ["É.txt", "E.txt", "K.txt", "İ.txt"]
            .map(|name| Entry::new(PathBuf::from(name), name.into(), EntryKind::File));
        let index = Index::serial_for_test(&entries, None);
        let cancelled = AtomicBool::new(false);
        for (term, row) in [("É", 0), ("E", 1), ("K", 2), ("İ", 3)] {
            let candidates = index.contains(&folded(term), &cancelled).unwrap();
            assert!(candidates.iter().eq([row]), "{term}: {candidates:?}");
        }
    }

    #[test]
    fn packed_name_and_path_postings_keep_dfs_ordinals_through_parallel_shards() {
        #[cfg(windows)]
        let root = Path::new("C:\\rank-root");
        #[cfg(not(windows))]
        let root = Path::new("/rank-root");
        let child = root.join("child");
        let entry =
            |parent: &Path, name: &str, kind| Entry::new(parent.join(name), name.into(), kind);
        let root_files = [
            entry(root, "child", EntryKind::Directory),
            entry(root, "same.txt", EntryKind::File),
            entry(root, "last.log", EntryKind::File),
        ];
        let child_files = [
            entry(&child, "first.log", EntryKind::File),
            entry(&child, "same.txt", EntryKind::File),
        ];
        let positions = [(0, 0), (1, 0), (1, 1), (0, 1), (0, 2)]
            .map(|(listing, offset)| RowLocation { listing, offset });
        let packed = |parent: &Path, entries: &[Entry]| {
            let mut listing = ListingBuilder::new(parent);
            for entry in entries {
                listing
                    .push(DirectoryRow {
                        name: DirectoryName::Os(OsStr::new(&entry.name)),
                        kind: entry.kind,
                        metadata: entry.metadata.clone(),
                        file_id: None,
                    })
                    .unwrap();
            }
            listing.finish()
        };
        let compact = Rows::Tree(Arc::new(OrderedRows::from_listings(
            vec![packed(root, &root_files), packed(&child, &child_files)],
            positions.to_vec(),
        )));
        let dense = Rows::Tree(Arc::new(OrderedRows::new(
            vec![Arc::from(root_files), Arc::from(child_files)],
            positions.to_vec(),
        )));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let budget = || BuildBudget::new(limits(usize::MAX, usize::MAX), None);

        let nested = Path::new("child").join("same.txt");
        let nested = nested.to_str().unwrap();
        let cancelled = AtomicBool::new(false);
        for entries in [dense, compact] {
            // With five DFS rows, the two build shards contain rows 0..3 and 3..5.
            let mut scope = Scope {
                entries,
                path_root: None,
            };
            let names = Index::build(&scope, &budget(), Some(&pool)).unwrap();
            assert_eq!(names.exact.len(), 2);
            assert!(names.exact_candidates("same.txt").eq([2, 3]));

            scope.path_root = Some(root.to_owned());
            let paths = Index::build(&scope, &budget(), Some(&pool)).unwrap();
            assert!(paths.exact_candidates(nested).eq([2]));
            assert!(paths.exact_candidates("same.txt").eq([3]));

            for index in [&names, &paths] {
                assert!(
                    index
                        .contains("same.txt", &cancelled)
                        .unwrap()
                        .iter()
                        .eq([2, 3])
                );
            }
            assert!(paths.contains(nested, &cancelled).unwrap().iter().eq([2]));
        }
    }

    #[test]
    fn compact_exact_path_table_uses_less_than_half_the_old_allocation() {
        let root = Path::new("root");
        let entries: Vec<_> = (0..4096u32)
            .map(|row| {
                let file_name = format!("compiled-dependency-artifact-{row:08x}.bin");
                Entry::new(
                    root.join("projects")
                        .join("some-long-dependency-name")
                        .join("release-build-cache")
                        .join("intermediate-artifacts")
                        .join(&file_name),
                    file_name.into(),
                    EntryKind::File,
                )
            })
            .collect();
        let legacy: HashMap<_, _> = entries
            .iter()
            .enumerate()
            .map(|(row, entry)| {
                (
                    folded(&entry_text(entry, Target::Path, Some(root))),
                    ExactRows::One(row as u32),
                )
            })
            .collect();
        let index = Index::serial_for_test(&entries, Some(root));
        let old = map_bytes(&legacy) + legacy.keys().map(String::capacity).sum::<usize>();
        let new = index.exact.iter().map(map_bytes).sum::<usize>() + index.exact_row_bytes;
        eprintln!("{} exact paths: {old} -> {new} bytes", entries.len());
        assert!(new <= old / 2);
    }

    #[test]
    fn disk_preview_uses_required_regex_text() {
        let literal = preview_literal(r"^(?:TASKMGR\.EXE$)", true);
        assert!(literal.len() >= 3 && "taskmgr.exe".contains(&literal));
        assert_eq!(preview_literal(r"(?:alpha)?required", true), "required");
        assert!(preview_literal("left|right", true).is_empty());
    }

    fn limits(build: usize, cache: usize) -> IndexMemoryLimits {
        IndexMemoryLimits {
            catalogue: usize::MAX,
            candidate_cache: cache,
            candidate_build: build,
        }
    }

    fn cache() -> Cache {
        Cache {
            scopes: VecDeque::new(),
            updates: flume::bounded(1).0,
            queued: None,
            building: None,
        }
    }

    #[test]
    fn build_budget_admits_exact_limit_and_reclaims_shard_memory() {
        let budget = BuildBudget::new(limits(20, 30), None);
        assert_eq!(budget.account(0, 19), Some(()));
        assert_eq!(budget.account(0, 1), Some(()));
        assert_eq!(budget.account(0, 1), None);
        assert_eq!(budget.account(19, 18), Some(()));
        assert_eq!(budget.account(0, 1), Some(()));
        assert_eq!(budget.account(0, 1), None);
    }

    #[test]
    fn unlimited_budget_accepts_large_totals_without_arithmetic_overflow() {
        let budget = BuildBudget::new(limits(usize::MAX, usize::MAX), None);
        assert_eq!(budget.account(0, usize::MAX - 1), Some(()));
        assert_eq!(budget.account(0, 1), Some(()));
        assert_eq!(budget.account(0, 1), None);
    }

    #[test]
    fn candidate_build_uses_available_workers_for_large_scopes_with_room() {
        let drive_rows = 3_200_000;
        let mib = 1024 * 1024;
        assert_eq!(build_shards(drive_rows, 16, usize::MAX), 16);
        assert_eq!(build_shards(drive_rows, 16, 48 * mib), 4);
        assert_eq!(build_shards(drive_rows, 16, 60 * mib), 5);
        assert_eq!(build_shards(drive_rows, 2, usize::MAX), 2);
        assert_eq!(build_shards(200_000, 16, usize::MAX), 4);
    }

    #[test]
    fn reconfigure_removes_rejections_and_keeps_recent_index_at_limit() {
        let mut cache = cache();
        let source = Rows::Listing(Arc::from([]));
        let mut insert = |bytes, ready: bool| {
            cache.scopes.push_back(Cached {
                source: source.downgrade(),
                path_root: None,
                index: ready.then(|| Arc::new(Index::default())),
                bytes,
            });
        };
        insert(4, false);
        insert(7, true);
        insert(11, true);
        cache.reserve(usize::MAX, usize::MAX);
        assert_eq!(cache.scopes.len(), 3);
        cache.reconfigure(11);
        assert_eq!(cache.scopes.len(), 1);
        assert_eq!(cache.scopes[0].bytes, 11);
    }

    #[test]
    fn finish_rechecks_limits_and_discards_stale_rejection() {
        let mut cache = cache();
        let entries = Rows::Listing(Arc::from([]));
        let scope = || Scope {
            entries: entries.clone(),
            path_root: None,
        };
        let initial = limits(100, 200);
        let budget = BuildBudget::new(initial, None);
        cache.begin(&ScopeKey {
            source: entries.downgrade(),
            path_root: None,
        });

        cache.finish(scope(), None, &budget, limits(200, 500));
        assert!(cache.building.is_none());
        assert!(cache.scopes.is_empty());

        let oversized = Arc::new(Index {
            bytes: 90,
            ..Index::default()
        });
        let lowered = limits(80, 180);
        cache.finish(scope(), Some(oversized), &budget, lowered);
        assert_eq!(cache.scopes.len(), 1);
        assert!(cache.scopes[0].index.is_none());

        cache.reconfigure(initial.candidate_cache);
        assert!(cache.scopes.is_empty());
        budget.interrupted.store(true, Ordering::Relaxed);
        cache.finish(scope(), None, &budget, initial);
        assert!(cache.scopes.is_empty());
    }

    #[test]
    fn taking_older_job_preserves_next_target_already_queued() {
        let mut cache = cache();
        let entries = Rows::Listing(Arc::from([]));
        let name = ScopeKey {
            source: entries.downgrade(),
            path_root: None,
        };
        let path = ScopeKey {
            source: entries.downgrade(),
            path_root: Some(PathBuf::from("root")),
        };
        cache.queued = Some(path.clone());
        cache.begin(&name);
        assert!(cache.building.as_ref().unwrap().path_root.is_none());
        assert!(cache.queued.is_some());
        cache.begin(&path);
        assert!(cache.building.as_ref().unwrap().path_root.is_some());
        assert!(cache.queued.is_none());
    }

    #[test]
    fn path_gram_runs_include_shared_prefixes_and_name_boundaries() {
        let separator = std::path::MAIN_SEPARATOR;
        let names = [
            format!("上{separator}姓{separator}alpha"),
            format!("上{separator}姓{separator}beta"),
            format!("上{separator}姓{separator}gamma"),
            "root-file".into(),
            format!("上{separator}別{separator}alpha"),
            format!("上{separator}姓{separator}alpha"),
        ];
        let first = u32::from(u16::MAX) - 1;
        let mut run = PathGramRun {
            prefix: Vec::new(),
            first,
        };
        let mut actual = HashMap::<_, RoaringBitmap>::new();
        let mut expected = HashMap::<_, RoaringBitmap>::new();
        for (offset, name) in names.iter().enumerate() {
            let row = first + offset as u32;
            let suffix = run.suffix(name.as_bytes(), row, &mut actual);
            for gram in grams(suffix) {
                actual.entry(gram).or_default().insert(row);
            }
            for gram in grams(name.as_bytes()) {
                expected.entry(gram).or_default().insert(row);
            }
            if offset == 1 {
                run.flush(row + 1, &mut actual);
            }
        }
        run.flush(first + names.len() as u32, &mut actual);
        assert_eq!(actual, expected);
    }
}

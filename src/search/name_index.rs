use std::{
    collections::{HashMap, HashSet, VecDeque},
    mem::size_of,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use regex_syntax::hir::{Class, Hir, HirKind};
use roaring::RoaringBitmap;

use super::{Filter, Target, entry_text};
use crate::browser::{Entry, EntryKind};

const CACHE_BYTES: usize = 80 * 1024 * 1024;
const BUILD_BYTES: usize = 48 * 1024 * 1024;

struct Scope {
    entries: Arc<[Entry]>,
    path_root: Option<PathBuf>,
}

struct Cached {
    source: Weak<[Entry]>,
    path_root: Option<PathBuf>,
    index: Option<Arc<Index>>,
    bytes: usize,
}

struct Cache {
    scopes: VecDeque<Cached>,
    updates: flume::Sender<Scope>,
    pending: bool,
}

impl Cache {
    fn reserve(&mut self, extra: usize) {
        self.scopes.retain(|scope| scope.source.strong_count() != 0);
        let mut used: usize = self.scopes.iter().map(|scope| scope.bytes).sum();
        while used + extra > CACHE_BYTES {
            let Some(scope) = self.scopes.pop_front() else {
                break;
            };
            used -= scope.bytes;
        }
    }
}

static CACHE: LazyLock<Option<Mutex<Cache>>> = LazyLock::new(|| {
    let (updates, receive) = flume::bounded::<Scope>(1);
    thread::Builder::new()
        .name("altove-name-index".into())
        .spawn(move || {
            super::lower_index_priority();
            while let Ok(scope) = receive.recv() {
                let index = Index::build(&scope).map(Arc::new);
                let Some(cache) = CACHE.as_ref() else { return };
                let mut cache = cache.lock().unwrap();
                cache.pending = false;
                let bytes = index
                    .as_ref()
                    .map_or(scope.entries.len() * size_of::<Entry>(), |index| {
                        index.bytes
                    });
                if bytes <= CACHE_BYTES {
                    cache.reserve(bytes);
                    cache.scopes.push_back(Cached {
                        source: Arc::downgrade(&scope.entries),
                        path_root: scope.path_root,
                        index,
                        bytes,
                    });
                }
            }
        })
        .ok()?;
    Some(Mutex::new(Cache {
        scopes: VecDeque::new(),
        updates,
        pending: false,
    }))
});

pub(super) fn lookup(entries: &Arc<[Entry]>, path_root: Option<&Path>) -> Option<Arc<Index>> {
    if entries.len().saturating_mul(size_of::<Entry>() + 96) > BUILD_BYTES {
        return None;
    }
    let mut cache = CACHE.as_ref()?.lock().unwrap();
    let source = Arc::downgrade(entries);
    if let Some(at) = cache.scopes.iter().position(|saved| {
        Weak::ptr_eq(&saved.source, &source) && saved.path_root.as_deref() == path_root
    }) {
        let found = cache.scopes.remove(at).unwrap();
        let result = found.index.clone();
        cache.scopes.push_back(found);
        return result;
    }
    if !cache.pending {
        cache.reserve(BUILD_BYTES);
        cache.pending = cache
            .updates
            .try_send(Scope {
                entries: entries.clone(),
                path_root: path_root.map(Path::to_path_buf),
            })
            .is_ok();
    }
    None
}

#[derive(Default)]
pub(super) struct Index {
    exact: HashMap<String, RoaringBitmap>,
    grams: HashMap<u32, RoaringBitmap>,
    extensions: HashMap<String, RoaringBitmap>,
    kinds: [RoaringBitmap; 3],
    attrs: HashMap<u32, RoaringBitmap>,
    bytes: usize,
}

impl Index {
    #[cfg(test)]
    pub(super) fn for_test(entries: Arc<[Entry]>) -> Self {
        Self::build(&Scope {
            entries,
            path_root: None,
        })
        .unwrap()
    }

    fn build(scope: &Scope) -> Option<Self> {
        let mut index = Self {
            bytes: scope.entries.len() * size_of::<Entry>(),
            ..Self::default()
        };
        for (offset, entry) in scope.entries.iter().enumerate() {
            let row = u32::try_from(offset).ok()?;
            let target = if scope.path_root.is_some() {
                Target::Path
            } else {
                Target::Name
            };
            let text = folded(&entry_text(entry, target, scope.path_root.as_deref()));
            index.bytes += text.len() + 80;
            index.exact.entry(text.clone()).or_default().insert(row);
            for gram in grams(text.as_bytes()) {
                if index.grams.entry(gram).or_default().insert(row) {
                    index.bytes += size_of::<u32>();
                }
            }
            let additions = entry.metadata.attributes.count_ones() as usize + 1;
            index.bytes += additions * size_of::<u32>();
            index.kinds[kind_index(entry.kind)].insert(row);
            for bit in set_bits(entry.metadata.attributes) {
                index.attrs.entry(bit).or_default().insert(row);
            }
            if let Some(extension) = extension(entry) {
                index.bytes += size_of::<u32>();
                index.extensions.entry(extension).or_default().insert(row);
            }
            if index.bytes > BUILD_BYTES {
                return None;
            }
        }
        Some(index)
    }

    pub(super) fn exact(&self, query: &str) -> RoaringBitmap {
        self.exact.get(query).cloned().unwrap_or_default()
    }

    pub(super) fn contains(&self, query: &str, cancelled: &AtomicBool) -> Option<RoaringBitmap> {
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
    ) -> Option<RoaringBitmap> {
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
    ) -> Option<RoaringBitmap> {
        let mut postings = Vec::new();
        for gram in grams {
            let Some(rows) = self.grams.get(&gram) else {
                return Some(RoaringBitmap::new());
            };
            postings.push(rows);
        }
        intersect(postings, cancelled)
    }

    pub(super) fn filter(&self, filter: &Filter, cancelled: &AtomicBool) -> Option<RoaringBitmap> {
        let mut postings = Vec::new();
        if let Some(kind) = filter.kind {
            postings.push(&self.kinds[kind_index(kind)]);
        }
        if let Some(extension) = &filter.extension {
            let Some(rows) = self.extensions.get(extension) else {
                return Some(RoaringBitmap::new());
            };
            postings.push(rows);
        }
        for bit in set_bits(filter.required_attributes) {
            let Some(rows) = self.attrs.get(&bit) else {
                return Some(RoaringBitmap::new());
            };
            postings.push(rows);
        }
        intersect(postings, cancelled)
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

fn intersect(mut postings: Vec<&RoaringBitmap>, cancelled: &AtomicBool) -> Option<RoaringBitmap> {
    postings.sort_unstable_by_key(|rows| rows.len());
    let mut rows: RoaringBitmap = (*postings.first()?).clone();
    for posting in postings.into_iter().skip(1) {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        rows &= posting;
        if rows.is_empty() {
            break;
        }
    }
    Some(rows)
}

pub(super) fn folded(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.chars().flat_map(char::to_lowercase).collect()
    }
}

pub(super) fn extension(entry: &Entry) -> Option<String> {
    if entry.kind != EntryKind::File {
        return None;
    }
    let extension = Path::new(&entry.name).extension()?.to_string_lossy();
    Some(folded(&extension))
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

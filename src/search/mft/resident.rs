//! A packed snapshot of the names reported by a single volume walk.
//!
//! Matching touches only name offsets, name bytes and an optional signature
//! column. The caller reads candidate identities and attributes to check visibility.

use std::{ops::Range, path::PathBuf};

use rayon::{ThreadPool, prelude::*};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

#[cfg(any(test, feature = "search-perf"))]
use super::matcher::name_pair_mask;
use super::{layout::LayoutName, matcher::Needle, namespace};

const EARLY_ROWS: usize = 256;
const ROWS_PER_WORD: usize = u64::BITS as usize;
const WORDS_PER_WINDOW: usize = 1_024;

type CandidateVisitor<'a> = dyn FnMut(u64, u64, u32, &[u8]) -> bool + 'a;

pub(super) struct Builder {
    resident: Resident,
    limit: usize,
}

impl Builder {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            resident: Resident::default(),
            limit,
        }
    }

    pub(super) fn push(&mut self, record: LayoutName<'_>) -> bool {
        self.push_parts(
            record.file_ref,
            record.parent_ref,
            record.attributes,
            record.name_bytes(),
        )
    }

    fn push_parts(&mut self, file: u64, parent: u64, attributes: u32, name: &[u8]) -> bool {
        if name.is_empty() || !name.len().is_multiple_of(2) {
            return false;
        }
        let Some(end) = self
            .resident
            .names
            .len()
            .checked_add(name.len())
            .and_then(|end| u32::try_from(end).ok())
        else {
            return false;
        };
        let rows = self.resident.ends.len() + 1;
        let names = end as usize;
        if !self.resident.has_capacity(rows, names) && !self.grow(rows, names) {
            return false;
        }
        self.resident.names.extend_from_slice(name);
        self.resident.ends.push(end);
        self.resident.references.push([file, parent]);
        self.resident.attributes.push(attributes);
        true
    }

    fn grow(&mut self, rows: usize, names: usize) -> bool {
        let resident = &mut self.resident;
        let row_capacity = resident
            .ends
            .capacity()
            .max(resident.references.capacity())
            .max(resident.attributes.capacity());
        let name_capacity = resident.names.capacity();
        let minimum_rows = rows.max(row_capacity);
        let minimum_names = names.max(name_capacity);
        let extra_rows = growth(minimum_rows, row_capacity, 256);
        let extra_names = growth(minimum_names, name_capacity, 4 * 1024).min(u32::MAX as usize);
        let (rows, names) = if allocation_size(extra_rows, extra_names) <= self.limit {
            (extra_rows, extra_names)
        } else if allocation_size(minimum_rows, minimum_names) <= self.limit {
            (minimum_rows, minimum_names)
        } else {
            return false;
        };
        reserve_to(&mut resident.ends, rows)
            && reserve_to(&mut resident.references, rows)
            && reserve_to(&mut resident.attributes, rows)
            && reserve_to(&mut resident.names, names)
    }

    /// The caller must establish that the source reached EOF before publishing.
    pub(super) fn finish(self) -> Resident {
        self.resident
    }
}

fn allocation_size(rows: usize, names: usize) -> usize {
    let per_row = size_of::<u32>() * 2 + size_of::<[u64; 2]>();
    rows.saturating_mul(per_row).saturating_add(names)
}

fn growth(minimum: usize, capacity: usize, initial: usize) -> usize {
    if minimum > capacity {
        minimum.max(capacity.saturating_mul(2)).max(initial)
    } else {
        minimum
    }
}

fn reserve_to<T>(values: &mut Vec<T>, capacity: usize) -> bool {
    capacity <= values.capacity() || values.try_reserve_exact(capacity - values.len()).is_ok()
}

#[derive(Default)]
pub(super) struct Resident {
    names: Vec<u8>,
    ends: Vec<u32>,
    references: Vec<[u64; 2]>,
    attributes: Vec<u32>,
    directory_index: Option<DirectoryIndex>,
    #[cfg(any(test, feature = "search-perf"))]
    name_pairs: Vec<u32>,
}

struct DirectoryIndex {
    volume_root: u64,
    rows: Vec<u32>,
}

impl Resident {
    #[cfg(test)]
    pub(super) fn with_test_row() -> Self {
        let mut builder = Builder::new(1_024);
        let name: Vec<_> = "報告.txt"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(builder.push_parts(2, 3, 0x20, &name));
        builder.finish()
    }

    pub(super) fn len(&self) -> usize {
        self.ends.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn memory(&self) -> usize {
        let allocated = self.ends.capacity() * size_of::<u32>()
            + self.references.capacity() * size_of::<[u64; 2]>()
            + self.attributes.capacity() * size_of::<u32>()
            + self.names.capacity()
            + self
                .directory_index
                .as_ref()
                .map_or(0, |index| index.rows.capacity() * size_of::<u32>());
        #[cfg(any(test, feature = "search-perf"))]
        let allocated = allocated + self.name_pairs.capacity() * size_of::<u32>();
        allocated
    }

    /// Optionally prepares a per-row name signature within the snapshot budget.
    #[cfg(any(test, feature = "search-perf"))]
    pub(super) fn index_names(&mut self, limit: usize, stop: &dyn Fn() -> bool) {
        const ROWS_PER_CHUNK: usize = WORDS_PER_WINDOW * ROWS_PER_WORD;
        let count = self.len();
        let available = limit.saturating_sub(self.memory()) / size_of::<u32>();
        if count == 0 || count > available || !self.name_pairs.is_empty() || stop() {
            return;
        }
        let mut pairs = Vec::new();
        if pairs.try_reserve_exact(count).is_err() || pairs.capacity() > available {
            return;
        }
        pairs.resize(count, 0);
        let pool = super::super::search_pool(count);
        for (chunk, pairs) in pairs.chunks_mut(ROWS_PER_CHUNK).enumerate() {
            if stop() {
                return;
            }
            let start = chunk * ROWS_PER_CHUNK;
            if let Some(pool) = pool {
                pool.install(|| {
                    pairs
                        .par_iter_mut()
                        .with_min_len(1_024)
                        .enumerate()
                        .for_each(|(row, mask)| *mask = name_pair_mask(self.name(start + row)));
                });
            } else {
                for (row, mask) in pairs.iter_mut().enumerate() {
                    *mask = name_pair_mask(self.name(start + row));
                }
            }
        }
        if !stop() {
            self.name_pairs = pairs;
        }
    }

    pub(super) fn index_directories(
        &mut self,
        volume_root: u64,
        limit: usize,
        stop: &dyn Fn() -> bool,
    ) {
        if volume_root == 0 || stop() {
            return;
        }
        let available = limit.saturating_sub(self.memory()) / size_of::<u32>();
        let count = self
            .attributes
            .iter()
            .filter(|&&attrs| attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0)
            .count();
        if count == 0 || count > available {
            return;
        }
        let mut rows = Vec::<u32>::new();
        if rows.try_reserve_exact(count).is_err() || rows.capacity() > available {
            return;
        }
        for (index, &attrs) in self.attributes.iter().enumerate() {
            if index.is_multiple_of(65_536) && stop() {
                return;
            }
            if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                // Each row owns at least one UTF-16 code unit in a u32 arena.
                rows.push(index as u32);
            }
        }
        rows.sort_unstable_by_key(|&index| self.references[index as usize][0]);
        if !stop() {
            self.directory_index = Some(DirectoryIndex { volume_root, rows });
        }
    }

    pub(super) fn directory_path(&self, parent: u64) -> Option<PathBuf> {
        let index = self.directory_index.as_ref()?;
        namespace::directory_path(parent, index.volume_root, |id| {
            let first = index
                .rows
                .partition_point(|&row| self.references[row as usize][0] < id);
            let (&row, remaining) = index.rows.get(first..)?.split_first()?;
            let row = row as usize;
            let [found, parent] = self.references[row];
            if found != id {
                return None;
            }
            let name = self.name(row);
            for &other in remaining {
                let other = other as usize;
                let [file, other_parent] = self.references[other];
                if file != id {
                    break;
                }
                if other_parent != parent || self.name(other) != name {
                    return None;
                }
            }
            Some((parent, name))
        })
    }

    fn has_capacity(&self, rows: usize, names: usize) -> bool {
        rows <= self.ends.capacity()
            && rows <= self.references.capacity()
            && rows <= self.attributes.capacity()
            && names <= self.names.capacity()
    }

    fn name(&self, row: usize) -> &[u8] {
        let start = row.checked_sub(1).map_or(0, |previous| self.ends[previous]);
        &self.names[start as usize..self.ends[row] as usize]
    }

    fn name_matcher(&self, needle: &Needle) -> impl Fn(usize) -> bool {
        #[cfg(any(test, feature = "search-perf"))]
        let required = needle
            .required_pairs()
            .filter(|_| !self.name_pairs.is_empty());
        move |row| {
            #[cfg(any(test, feature = "search-perf"))]
            if let Some(required) = required
                && self.name_pairs[row] & required != required
            {
                return false;
            }
            needle.matches(self.name(row))
        }
    }

    fn emit(&self, row: usize, visit: &mut CandidateVisitor<'_>) -> bool {
        let [file, parent] = self.references[row];
        visit(file, parent, self.attributes[row], self.name(row))
    }

    /// Visits in source order. Returns false if the caller cancelled or stopped.
    pub(super) fn visit(
        &self,
        needle: &Needle,
        stop: &dyn Fn() -> bool,
        visit: &mut CandidateVisitor<'_>,
    ) -> bool {
        let rows = self.len();
        let Some(pool) = super::super::search_pool(rows) else {
            return self.visit_serial(0..rows, needle, stop, visit);
        };
        // A match near the start can be published without a pool round trip.
        let early = rows.min(EARLY_ROWS);
        self.visit_serial(0..early, needle, stop, visit)
            && self.visit_parallel(pool, early, needle, stop, visit)
    }

    fn visit_serial(
        &self,
        rows: Range<usize>,
        needle: &Needle,
        stop: &dyn Fn() -> bool,
        visit: &mut CandidateVisitor<'_>,
    ) -> bool {
        let matches_name = self.name_matcher(needle);
        for row in rows {
            if row.is_multiple_of(ROWS_PER_WORD) && stop() {
                return false;
            }
            if matches_name(row) && (stop() || !self.emit(row, visit)) {
                return false;
            }
        }
        !stop()
    }

    fn visit_parallel(
        &self,
        pool: &ThreadPool,
        first: usize,
        needle: &Needle,
        stop: &dyn Fn() -> bool,
        visit: &mut CandidateVisitor<'_>,
    ) -> bool {
        let matches_name = self.name_matcher(needle);
        let mut masks = [0_u64; WORDS_PER_WINDOW];
        let window_rows = masks.len() * ROWS_PER_WORD;
        for start in (first..self.ends.len()).step_by(window_rows) {
            if stop() {
                return false;
            }
            let end = self.ends.len().min(start + window_rows);
            let masks = &mut masks[..(end - start).div_ceil(ROWS_PER_WORD)];
            pool.install(|| {
                masks.par_iter_mut().enumerate().for_each(|(word, mask)| {
                    let first = start + word * ROWS_PER_WORD;
                    let last = end.min(first + ROWS_PER_WORD);
                    *mask = (first..last).enumerate().fold(0, |matches, (bit, row)| {
                        matches | (u64::from(matches_name(row)) << bit)
                    });
                });
            });
            for (word, &mask) in masks.iter().enumerate() {
                let mut hits = mask;
                while hits != 0 {
                    let row = start + word * ROWS_PER_WORD + hits.trailing_zeros() as usize;
                    if stop() || !self.emit(row, visit) {
                        return false;
                    }
                    hits &= hits - 1;
                }
            }
        }
        !stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resident_directory_index_reuses_names_and_rejects_conflicting_links() {
        let mut builder = Builder::new(1_024);
        let dir = FILE_ATTRIBUTE_DIRECTORY.0;
        assert!(builder.push_parts(63, 5, dir, &utf16("資料")));
        assert!(builder.push_parts(83, 63, dir, &utf16("2026")));
        assert!(builder.push_parts(83, 63, dir, &utf16("2026")));
        assert!(builder.push_parts(91, 5, dir, &utf16("left")));
        assert!(builder.push_parts(91, 63, dir, &utf16("right")));
        assert!(builder.push_parts(129, 63, 0x20, &utf16("file.txt")));
        let mut resident = builder.finish();
        let before = resident.memory();
        let directory_bytes = 5 * size_of::<u32>();
        resident.index_directories(5, before + directory_bytes - 1, &|| false);
        assert_eq!(resident.directory_path(83), None);
        resident.index_directories(5, before + directory_bytes, &|| true);
        assert_eq!(resident.directory_path(83), None);
        resident.index_directories(5, before + directory_bytes, &|| false);
        assert_eq!(resident.memory(), before + directory_bytes);
        assert_eq!(resident.directory_path(5), Some(PathBuf::new()));
        assert_eq!(
            resident.directory_path(83),
            Some(PathBuf::from(r"資料\2026"))
        );
        assert_eq!(resident.directory_path(91), None);
        assert_eq!(resident.directory_path(129), None);
    }

    fn utf16(name: &str) -> Vec<u8> {
        name.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn resident_preserves_hard_links_attributes_and_raw_utf16() {
        let name = utf16("K.txt");
        let other: Vec<_> = [0xd800_u16, 0xdc00, 0xd801, u16::from(b'k')]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut builder = Builder::new(4096);
        assert!(builder.push_parts(7, 1, 0x20, &name));
        assert!(builder.push_parts(7, 2, 0x20, &other));
        assert!(builder.push_parts(8, 2, 0x10, &name));
        let resident = builder.finish();
        let mut found = Vec::new();
        assert!(resident.visit(
            &Needle::new("k", true),
            &|| false,
            &mut |file, parent, attrs, name| {
                found.push((file, parent, attrs, name.to_vec()));
                true
            }
        ));
        assert_eq!(
            found,
            [
                (7, 1, 0x20, name.clone()),
                (7, 2, 0x20, other),
                (8, 2, 0x10, name)
            ]
        );
    }

    #[test]
    fn resident_checks_exact_budget_and_rejects_invalid_name_lengths() {
        let name = utf16("a");
        let size = allocation_size(1, name.len());
        let mut too_small = Builder::new(size - 1);
        assert!(!too_small.push_parts(1, 2, 0, &name));
        assert!(too_small.finish().ends.is_empty());

        let mut exact = Builder::new(size);
        assert!(!exact.push_parts(1, 2, 0, &[]));
        assert!(!exact.push_parts(1, 2, 0, &name[..1]));
        assert!(exact.push_parts(1, 2, 0, &name));
        assert!(!exact.push_parts(2, 2, 0, &name));
        let resident = exact.finish();
        assert_eq!(resident.ends, [2]);
        assert_eq!(resident.names, name);
    }

    #[test]
    fn resident_name_index_checks_budget_and_discards_cancelled_work() {
        use std::cell::Cell;

        let mut builder = Builder::new(4_096);
        assert!(builder.push_parts(1, 2, 0, &utf16("abcdefghijklmnop")));
        let mut resident = builder.finish();
        let before = resident.memory();
        let exact = before + size_of::<u32>();
        resident.index_names(exact - 1, &|| false);
        assert!(resident.name_pairs.is_empty());
        assert_eq!(resident.memory(), before);

        let polls = Cell::new(0);
        resident.index_names(exact, &|| {
            polls.set(polls.get() + 1);
            polls.get() >= 3
        });
        assert_eq!(polls.get(), 3);
        assert!(resident.name_pairs.is_empty());
        assert_eq!(resident.memory(), before);

        resident.index_names(exact, &|| false);
        assert_eq!(resident.memory(), exact);
        assert_eq!(resident.name_pairs, [name_pair_mask(resident.name(0))]);
        resident.index_names(usize::MAX, &|| panic!("index already present"));
        assert_eq!(resident.memory(), exact);
    }

    #[test]
    fn resident_name_index_preserves_substring_order_and_unicode() {
        const TERM: &str = "abcdefghijklmnop";
        let gap = "ab!bc!cd!de!ef!fg!gh!hi!ij!jk!kl!lm!mn!no!op";
        let mut builder = Builder::new(64 * 1024);
        let mut invalid = vec![0, 0xd8];
        invalid.extend(utf16(TERM));
        for row in 0..EARLY_ROWS + 2 {
            let name = match row {
                0 => utf16(TERM),
                1 => utf16(gap),
                2 => utf16("pre-ABCDEFGHIJKLMNOP-post"),
                3 => utf16("pre-abcdefghijKlmnop-post"),
                EARLY_ROWS => invalid.clone(),
                _ => utf16("a"),
            };
            assert!(builder.push_parts(row as u64, 1, 0, &name));
        }
        let mut resident = builder.finish();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let collect = |resident: &Resident, needle: &Needle| {
            let mut hits = Vec::new();
            let mut add = |id, _, _, _: &[u8]| {
                hits.push(id);
                true
            };
            assert!(resident.visit_serial(0..EARLY_ROWS, needle, &|| false, &mut add));
            assert!(resident.visit_parallel(&pool, EARLY_ROWS, needle, &|| false, &mut add));
            hits
        };

        let insensitive = Needle::new(TERM, true);
        let sensitive = Needle::new(TERM, false);
        let short = Needle::new("abc", true);
        let baseline = collect(&resident, &insensitive);
        assert_eq!(baseline, [0, 2, 3, EARLY_ROWS as u64]);
        let sensitive_baseline = collect(&resident, &sensitive);
        assert_eq!(sensitive_baseline, [0, EARLY_ROWS as u64]);
        let short_baseline = collect(&resident, &short);
        assert_eq!(short_baseline, baseline);

        resident.index_names(usize::MAX, &|| false);
        let required = insensitive.required_pairs().unwrap();
        assert_eq!(resident.name_pairs[1] & required, required);
        assert_eq!(resident.name_pairs[3], u32::MAX);
        assert_eq!(resident.name_pairs[EARLY_ROWS], u32::MAX);
        assert_eq!(resident.name_pairs[EARLY_ROWS - 1], 0);
        assert!(short.required_pairs().is_none());
        assert!(
            Needle::new("abcdefghijklmnop資料", true)
                .required_pairs()
                .is_none()
        );
        assert_eq!(collect(&resident, &insensitive), baseline);
        assert_eq!(collect(&resident, &sensitive), sensitive_baseline);
        assert_eq!(collect(&resident, &short), short_baseline);
    }

    #[test]
    fn resident_parallel_visit_matches_serial_in_source_order_and_stops() {
        let window = WORDS_PER_WINDOW * ROWS_PER_WORD;
        let count = window + 1;
        let mut builder = Builder::new(4 * 1024 * 1024);
        let matching = utf16("needle");
        let other = utf16("other");
        for row in 0..count {
            let name = if matches!(row, 0 | 63 | 64) || row >= window - 1 {
                &matching
            } else {
                &other
            };
            assert!(builder.push_parts(row as u64, 1, 0, name));
        }
        let resident = builder.finish();
        let needle = Needle::new("needle", false);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let caller = std::thread::current().id();
        let mut serial = Vec::new();
        let mut parallel = Vec::new();
        assert!(
            resident.visit_serial(0..count, &needle, &|| false, &mut |file, _, _, _| {
                serial.push(file);
                true
            })
        );
        assert!(
            resident.visit_parallel(&pool, 0, &needle, &|| false, &mut |file, _, _, _| {
                assert_eq!(caller, std::thread::current().id());
                parallel.push(file);
                true
            })
        );
        assert_eq!(serial, [0, 63, 64, (window - 1) as u64, window as u64]);
        assert_eq!(parallel, serial);
        assert!(
            !resident.visit_parallel(&pool, 0, &needle, &|| true, &mut |_, _, _, _| panic!(
                "cancelled"
            ))
        );
        let mut visited = 0;
        assert!(
            !resident.visit_parallel(&pool, 0, &needle, &|| false, &mut |_, _, _, _| {
                visited += 1;
                false
            })
        );
        assert_eq!(visited, 1);
    }

    #[test]
    #[ignore = "release measurement with 3.2 million synthetic names"]
    fn resident_random_names_hit_and_miss_profile() {
        use std::time::{Duration, Instant};

        const ROWS: usize = 3_200_000;
        const HIT: usize = ROWS * 3 / 4;
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        const DIGIT_BYTES: usize = 32;
        const NAME_BYTES: usize = DIGIT_BYTES + 8;

        struct Measurement {
            first: Option<Duration>,
            first_file: Option<u64>,
            count: usize,
            digest: u64,
        }

        impl Measurement {
            fn new() -> Self {
                Self {
                    first: None,
                    first_file: None,
                    count: 0,
                    digest: 0xcbf2_9ce4_8422_2325,
                }
            }

            fn record(&mut self, started: Instant, file: u64, parent: u64, name: &[u8]) {
                if self.first.is_none() {
                    self.first = Some(started.elapsed());
                    self.first_file = Some(file);
                }
                self.count += 1;
                for byte in file
                    .to_le_bytes()
                    .into_iter()
                    .chain(parent.to_le_bytes())
                    .chain(name.iter().copied())
                {
                    self.digest = (self.digest ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
                }
            }
        }

        let started = Instant::now();
        let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
        let mut hit = String::new();
        let mut builder = Builder::new(usize::MAX);
        let mut name = [0_u8; NAME_BYTES];
        name[DIGIT_BYTES..].copy_from_slice(&utf16(".log"));
        for row in 0..ROWS {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            for (index, digit) in rng.to_be_bytes().into_iter().enumerate() {
                name[index * 4] = DIGITS[(digit >> 4) as usize];
                name[index * 4 + 2] = DIGITS[(digit & 0xf) as usize];
            }
            assert!(builder.push_parts(row as u64, (row / 128) as u64, 0x20, &name));
            if row == HIT {
                hit = format!("{rng:016x}");
            }
        }
        let mut resident = builder.finish();
        assert_eq!(resident.len(), ROWS);
        println!(
            "resident rows={} build={:?} logical_bytes_per_row={:.2} allocated_bytes_per_row={:.2}",
            resident.len(),
            started.elapsed(),
            allocation_size(ROWS, resident.names.len()) as f64 / ROWS as f64,
            resident.memory() as f64 / ROWS as f64,
        );

        let before = resident.memory();
        let started = Instant::now();
        resident.index_names(usize::MAX, &|| false);
        assert_eq!(resident.name_pairs.len(), ROWS);
        println!(
            "resident rows={ROWS} name_index_build={:?} name_index_bytes={}",
            started.elapsed(),
            resident.memory() - before,
        );
        let mut inactive = std::mem::take(&mut resident.name_pairs);
        for (case, term, expected) in [
            ("hit", hit.as_str(), Some(HIT as u64)),
            ("miss", "3a5c2e7190b4d6f8", None),
        ] {
            let needle = Needle::new(term, false);
            assert!(needle.required_pairs().is_some());

            let prefix = utf16(term);
            let started = Instant::now();
            let mut raw = Measurement::new();
            for (row, name) in resident.names.chunks_exact(NAME_BYTES).enumerate() {
                if name.starts_with(&prefix) {
                    let [file, parent] = resident.references[row];
                    raw.record(started, file, parent, name);
                }
            }
            let raw_total = started.elapsed();
            assert_eq!(raw.first_file, expected);
            assert_eq!(raw.count, usize::from(expected.is_some()));
            println!(
                "resident {case} raw_first={:?} raw_total={raw_total:?}",
                raw.first,
            );

            for enabled in [false, true, true, false] {
                if enabled == resident.name_pairs.is_empty() {
                    std::mem::swap(&mut resident.name_pairs, &mut inactive);
                }
                let started = Instant::now();
                let mut found = Measurement::new();
                assert!(
                    resident.visit(&needle, &|| false, &mut |file, parent, _, name| {
                        found.record(started, file, parent, name);
                        true
                    })
                );
                let total = started.elapsed();
                assert_eq!(found.first_file, raw.first_file);
                assert_eq!(found.count, raw.count);
                assert_eq!(found.digest, raw.digest);
                println!(
                    "resident {case} indexed={enabled} rows_checked={ROWS} results={} digest={:016x} first={:?} total={total:?}",
                    found.count, found.digest, found.first,
                );
            }
        }
    }
}

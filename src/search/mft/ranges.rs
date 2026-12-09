//! Measures independent NTFS layout cursors against the unfiltered inventory.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    os::windows::io::{AsRawHandle, OwnedHandle},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Instant,
};

use rayon::{ThreadPool, prelude::*};
use windows::Win32::{
    Foundation::HANDLE,
    System::{
        IO::DeviceIoControl,
        Ioctl::{FILE_REFERENCE_RANGE, FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER},
    },
};

use super::{
    layout::{self, LayoutName, ScanOutcome},
    matcher::Needle,
};

const RECORD_SLOTS_LIMIT: u64 = 1 << 48;
const MAX_WORKERS: usize = 8;
const MAX_CANDIDATES: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Geometry {
    serial: i64,
    record_slots: u64,
}

impl Geometry {
    fn read(volume: &OwnedHandle) -> Option<Self> {
        let mut data = NTFS_VOLUME_DATA_BUFFER::default();
        let mut written = 0;
        let size = size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32;
        // The bound volume handle and aligned output are valid until this call returns.
        unsafe {
            DeviceIoControl(
                HANDLE(volume.as_raw_handle()),
                FSCTL_GET_NTFS_VOLUME_DATA,
                None,
                0,
                Some((&raw mut data).cast()),
                size,
                Some(&mut written),
                None,
            )
        }
        .ok()?;
        if written < size {
            return None;
        }
        let length = u64::try_from(data.MftValidDataLength).ok()?;
        let record_bytes = u64::from(data.BytesPerFileRecordSegment);
        if record_bytes == 0 || !length.is_multiple_of(record_bytes) {
            return None;
        }
        let record_slots = length / record_bytes;
        (1..=RECORD_SLOTS_LIMIT)
            .contains(&record_slots)
            .then_some(Self {
                serial: data.VolumeSerialNumber,
                record_slots,
            })
    }
}

fn partition(record_slots: u64, workers: usize) -> Vec<FILE_REFERENCE_RANGE> {
    let workers = (workers as u64).min(record_slots);
    if workers == 0 {
        return Vec::new();
    }
    let width = record_slots / workers;
    let remainder = record_slots % workers;
    let start = |lane| width * lane + remainder.min(lane);
    // Trying slot numbers and inclusive endpoints requires comparison with a
    // full unfiltered walk on the same NTFS volume before accepting any result.
    (0..workers)
        .map(|lane| FILE_REFERENCE_RANGE {
            StartingFileReferenceNumber: start(lane),
            EndingFileReferenceNumber: start(lane + 1) - 1,
        })
        .collect()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Fingerprint {
    names: u64,
    sum: u64,
    mixed_sum: u64,
    xor: u64,
}

impl Fingerprint {
    fn observe(&mut self, entry: &LayoutName<'_>) {
        self.record(
            entry.file_ref,
            entry.parent_ref,
            entry.attributes,
            entry.name_bytes(),
        );
    }

    fn record(&mut self, file: u64, parent: u64, attributes: u32, name: &[u8]) {
        let mut hasher = DefaultHasher::new();
        file.hash(&mut hasher);
        parent.hash(&mut hasher);
        attributes.hash(&mut hasher);
        name.hash(&mut hasher);
        let value = hasher.finish();
        self.names += 1;
        self.sum = self.sum.wrapping_add(value);
        self.mixed_sum = self
            .mixed_sum
            .wrapping_add(value.wrapping_mul(value.rotate_left(29) | 1));
        self.xor ^= value;
    }

    fn merge(&mut self, other: Self) {
        self.names += other.names;
        self.sum = self.sum.wrapping_add(other.sum);
        self.mixed_sum = self.mixed_sum.wrapping_add(other.mixed_sum);
        self.xor ^= other.xor;
    }
}

pub(super) struct Candidate {
    pub(super) file_ref: u64,
    pub(super) parent_ref: u64,
    pub(super) attributes: u32,
    pub(super) name: Box<[u8]>,
}

#[derive(Default)]
struct Shard {
    names: Fingerprint,
    matches: Vec<Candidate>,
}

#[derive(serde::Serialize)]
pub(in crate::search) struct Timing {
    workers: usize,
    record_slots: u64,
    scan_ms: f64,
    reference_ms: f64,
    pub(super) inventory_match: bool,
}

pub(super) struct Audit {
    pub(super) names: u64,
    pub(super) matches: Vec<Candidate>,
    pub(super) timing: Timing,
}

pub(super) fn compare(
    volume: &OwnedHandle,
    open_volume: impl Fn() -> Option<OwnedHandle> + Sync,
    pool: &ThreadPool,
    needle: &Needle,
    stop: impl Fn() -> bool + Sync,
) -> Result<Option<Audit>, String> {
    let geometry = Geometry::read(volume).ok_or("could not read the NTFS record capacity")?;
    let ranges = partition(
        geometry.record_slots,
        pool.current_num_threads().min(MAX_WORKERS),
    );
    let workers = ranges.len();
    if workers < 2 {
        return Err("MFT range audit requires at least two record ranges".into());
    }
    let abort = AtomicBool::new(false);
    let hits = AtomicUsize::new(0);
    let should_stop = || stop() || abort.load(Ordering::Relaxed);
    let started = Instant::now();
    let shards = pool.install(|| {
        ranges
            .into_par_iter()
            .map(|range| {
                let status =
                    compare_shard(range, geometry, &open_volume, needle, &hits, &should_stop);
                if status.is_err() {
                    abort.store(true, Ordering::Relaxed);
                }
                status
            })
            .collect::<Result<Vec<_>, _>>()
    })?;
    let scan_ms = started.elapsed().as_secs_f64() * 1_000.0;
    if hits.load(Ordering::Relaxed) > MAX_CANDIDATES {
        return Err("MFT range audit exceeded the candidate bound".into());
    }
    if should_stop() || shards.iter().any(Option::is_none) {
        return Ok(None);
    }
    let mut names = Fingerprint::default();
    let mut matches = Vec::new();
    for shard in shards.into_iter().flatten() {
        names.merge(shard.names);
        matches.extend(shard.matches);
    }

    let started = Instant::now();
    let mut reference = Fingerprint::default();
    let mut reference_matches = 0;
    let terminal = layout::scan(volume, &stop, |entry| {
        reference.observe(&entry);
        reference_matches += usize::from(needle.matches(entry.name_bytes()));
        true
    })
    .map_err(|error| error.to_string())?;
    let reference_ms = started.elapsed().as_secs_f64() * 1_000.0;
    if terminal != ScanOutcome::Complete || stop() {
        return Ok(None);
    }
    let inventory_match = names.names != 0
        && names == reference
        && matches.len() == reference_matches
        && Geometry::read(volume) == Some(geometry);
    Ok(Some(Audit {
        names: names.names,
        matches,
        timing: Timing {
            workers,
            record_slots: geometry.record_slots,
            scan_ms,
            reference_ms,
            inventory_match,
        },
    }))
}

fn compare_shard(
    range: FILE_REFERENCE_RANGE,
    geometry: Geometry,
    open_volume: &impl Fn() -> Option<OwnedHandle>,
    needle: &Needle,
    hits: &AtomicUsize,
    stop: &impl Fn() -> bool,
) -> Result<Option<Shard>, String> {
    if stop() {
        return Ok(None);
    }
    let volume = open_volume().ok_or("could not open an independent NTFS cursor")?;
    if Geometry::read(&volume) != Some(geometry) {
        return Err("the NTFS cursor opened a different volume or record capacity".into());
    }
    let mut shard = Shard::default();
    let mut outside_range = false;
    let terminal = layout::scan_range(&volume, range, stop, |entry| {
        // Keep all sequence bits in the fingerprint. They do not identify
        // the MFT record slot used to check a range's boundaries.
        let slot = entry.file_ref & (RECORD_SLOTS_LIMIT - 1);
        if !(range.StartingFileReferenceNumber..=range.EndingFileReferenceNumber).contains(&slot) {
            outside_range = true;
            return false;
        }
        shard.names.observe(&entry);
        if needle.matches(entry.name_bytes()) {
            if hits.fetch_add(1, Ordering::Relaxed) >= MAX_CANDIDATES {
                return false;
            }
            shard.matches.push(Candidate {
                file_ref: entry.file_ref,
                parent_ref: entry.parent_ref,
                attributes: entry.attributes,
                name: entry.name_bytes().into(),
            });
        }
        true
    })
    .map_err(|error| error.to_string())?;
    if outside_range {
        return Err("the NTFS cursor returned a name outside its record-slot range".into());
    }
    Ok((terminal == ScanOutcome::Complete && !stop()).then_some(shard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_mft_record_ranges_balance_without_gaps_or_empty_lanes() {
        let bounds = |slots, workers| {
            partition(slots, workers)
                .into_iter()
                .map(|range| {
                    (
                        range.StartingFileReferenceNumber,
                        range.EndingFileReferenceNumber,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(bounds(0, 8), []);
        assert_eq!(bounds(3, 0), []);
        assert_eq!(bounds(1, 8), [(0, 0)]);
        assert_eq!(bounds(3, 8), [(0, 0), (1, 1), (2, 2)]);
        assert_eq!(bounds(10, 4), [(0, 2), (3, 5), (6, 7), (8, 9)]);
        assert_eq!(bounds(RECORD_SLOTS_LIMIT, 8)[7].1, RECORD_SLOTS_LIMIT - 1);
    }

    #[test]
    fn inventory_fingerprint_ignores_shard_order_but_keeps_distinct_links() {
        let mut reference = Fingerprint::default();
        reference.record(42, 5, 0x20, b"a\0");
        reference.record(42, 6, 0x20, b"b\0");

        let mut later = Fingerprint::default();
        later.record(42, 6, 0x20, b"b\0");
        let mut earlier = Fingerprint::default();
        earlier.record(42, 5, 0x20, b"a\0");
        later.merge(earlier);
        assert_eq!(later, reference);

        // A duplicate cannot replace the other link of the same file ID.
        let mut duplicate = Fingerprint::default();
        duplicate.record(42, 5, 0x20, b"a\0");
        duplicate.record(42, 5, 0x20, b"a\0");
        assert_ne!(duplicate, reference);
    }
}

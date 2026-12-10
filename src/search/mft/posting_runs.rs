//! Bounded external merge for an NTFS inventory that exceeds the raw posting
//! budget. Scratch files contain LE48 record numbers in 256 consecutive runs.

use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use super::postings::{BUCKETS, EncodedBlock, Hashes, MAX_BLOCK_ROWS, PostingBuilder};

const READ_BUFFER: usize = 4 * 1024;
const WRITE_BUFFER: usize = 64 * 1024;
const MAX_RUNS: usize = 128;
const WORKSPACE: usize =
    WRITE_BUFFER + MAX_RUNS * (READ_BUFFER + BUCKETS * size_of::<u64>()) + 64 * 1024;
// Reserve the offset directory and whole-generation footer in the output quota.
const DIRECTORY_BYTES: u64 = 31;
const FOOTER_BYTES: u64 = 64;
static SCRATCH_ID: AtomicU64 = AtomicU64::new(0);

pub(super) struct Runs {
    directory: PathBuf,
    builder: PostingBuilder,
    runs: Vec<Run>,
    bytes: u64,
    disk_limit: u64,
}

impl Runs {
    pub(super) fn new(directory: &Path, memory_limit: usize, disk_limit: u64) -> io::Result<Self> {
        let builder_limit = memory_limit
            .checked_sub(WORKSPACE)
            .filter(|&bytes| bytes >= 64 * 1024)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "MFT merge working budget exhausted",
                )
            })?;
        Ok(Self {
            directory: directory.to_owned(),
            builder: PostingBuilder::new(builder_limit),
            runs: Vec::new(),
            bytes: 0,
            disk_limit,
        })
    }

    pub(super) fn push(&mut self, record: u64, hashes: Hashes) -> io::Result<()> {
        match self.builder.push(record, hashes) {
            Err(error) if error.kind() == io::ErrorKind::OutOfMemory => {
                self.spill()?;
                self.builder.push(record, hashes)
            }
            attempt => attempt,
        }
    }

    fn spill(&mut self) -> io::Result<()> {
        if self.runs.len() == MAX_RUNS {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "too many MFT sorted runs",
            ));
        }
        let mut run = Run::create(&self.directory)?;
        let start = self.bytes;
        let mut size = start;
        let mut writer =
            BufWriter::with_capacity(WRITE_BUFFER, run.file.as_mut().ok_or_else(invalid)?);
        self.builder.drain_sorted_buckets(|bucket, records| {
            size = size
                .checked_add(records.len() as u64 * 6)
                .filter(|&end| end <= self.disk_limit)
                .ok_or_else(quota)?;
            run.counts[usize::from(bucket)] = records.len() as u64;
            for &record in records {
                writer.write_all(&record.to_le_bytes()[..6])?;
            }
            Ok(())
        })?;
        writer.flush()?;
        drop(writer);
        if size != start {
            self.runs.push(run);
            self.bytes = size;
        }
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        block_rows: usize,
        stop: impl Fn() -> bool,
        mut append: impl FnMut(u8, &EncodedBlock) -> io::Result<()>,
    ) -> io::Result<bool> {
        if !(128..=MAX_BLOCK_ROWS).contains(&block_rows) {
            return Err(invalid());
        }
        if stop() {
            return Ok(false);
        }
        if !self.runs.is_empty() {
            self.spill()?;
        }
        let mut used = self.bytes.saturating_add(FOOTER_BYTES);
        let mut emit = |bucket, records: &[u64]| {
            if stop() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let block = EncodedBlock::encode(records)?;
            used = used
                .checked_add(block.bytes.len() as u64 + DIRECTORY_BYTES)
                .filter(|&end| end <= self.disk_limit)
                .ok_or_else(quota)?;
            append(bucket, &block)
        };
        let result = if self.runs.is_empty() {
            self.builder.drain_sorted_buckets(|bucket, records| {
                for batch in records.chunks(block_rows) {
                    emit(bucket, batch)?;
                }
                Ok(())
            })
        } else {
            merge(&mut self.runs, block_rows, &stop, emit)
        };
        match result {
            Err(error) if error.kind() == io::ErrorKind::Interrupted && stop() => Ok(false),
            other => other.map(|()| !stop()),
        }
    }
}

struct Run {
    path: PathBuf,
    file: Option<File>,
    counts: [u64; BUCKETS],
}

impl Run {
    fn create(directory: &Path) -> io::Result<Self> {
        for _ in 0..16 {
            let identity = scratch_id();
            let path = directory.join(format!("mft-postings-{identity:032x}.run"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        counts: [0; BUCKETS],
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

fn scratch_id() -> u128 {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let ordinal = SCRATCH_ID.fetch_add(1, Ordering::Relaxed);
    (timestamp << 48) ^ (u128::from(std::process::id()) << 32) ^ u128::from(ordinal)
}

struct Reader<'a> {
    input: BufReader<&'a mut File>,
    counts: &'a [u64; BUCKETS],
    remaining: u64,
}

impl Reader<'_> {
    fn next(&mut self) -> io::Result<Option<u64>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let mut bytes = [0; 8];
        self.input.read_exact(&mut bytes[..6])?;
        self.remaining -= 1;
        Ok(Some(u64::from_le_bytes(bytes)))
    }
}

fn merge(
    runs: &mut [Run],
    block_rows: usize,
    stop: &impl Fn() -> bool,
    mut emit: impl FnMut(u8, &[u64]) -> io::Result<()>,
) -> io::Result<()> {
    let mut readers = Vec::with_capacity(runs.len());
    for run in runs {
        let file = run.file.as_mut().ok_or_else(invalid)?;
        file.rewind()?;
        readers.push(Reader {
            input: BufReader::with_capacity(READ_BUFFER, file),
            counts: &run.counts,
            remaining: 0,
        });
    }
    let mut pending = BinaryHeap::with_capacity(readers.len());
    let mut block = Vec::with_capacity(block_rows);
    for bucket in 0..BUCKETS {
        if stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        for (index, reader) in readers.iter_mut().enumerate() {
            reader.remaining = reader.counts[bucket];
            if let Some(record) = reader.next()? {
                pending.push(Reverse((record, index)));
            }
        }
        let mut last = None;
        while let Some(Reverse((record, index))) = pending.pop() {
            if last != Some(record) {
                block.push(record);
                last = Some(record);
            }
            if block.len() == block_rows {
                emit(bucket as u8, &block)?;
                block.clear();
            }
            if let Some(record) = readers[index].next()? {
                pending.push(Reverse((record, index)));
            }
        }
        if !block.is_empty() {
            emit(bucket as u8, &block)?;
            block.clear();
        }
    }
    Ok(())
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid MFT sorted run")
}

fn quota() -> io::Error {
    io::Error::new(
        io::ErrorKind::StorageFull,
        "MFT merge disk budget exhausted",
    )
}

#[cfg(test)]
mod tests {
    use super::super::postings::{DEFAULT_BLOCK_ROWS, MAX_RECORD, decode_block};
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("altove-mft-runs-{:032x}", scratch_id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn external_runs_merge_unordered_batches_and_remove_duplicate_records() {
        let location = Scratch::new();
        let mut runs = Runs::new(location.path(), 2 * 1024 * 1024, 1024 * 1024).unwrap();
        runs.builder = PostingBuilder::new(1024);
        let hashes = Hashes::from_text("a");
        for round in 0..2 {
            for record in (0..900).rev() {
                runs.push(record + round, hashes).unwrap();
            }
        }
        runs.push(MAX_RECORD, hashes).unwrap();
        assert!(runs.runs.len() > 1);
        let mut records = Vec::new();
        let mut decoded = Vec::new();
        assert!(
            runs.finish(
                DEFAULT_BLOCK_ROWS,
                || false,
                |bucket, block| {
                    assert!(hashes.contains(bucket));
                    decode_block(&block.bytes, block.meta, &mut decoded)?;
                    records.extend_from_slice(&decoded);
                    Ok(())
                }
            )
            .unwrap()
        );
        let expected = (0..=900)
            .chain(std::iter::once(MAX_RECORD))
            .collect::<Vec<_>>();
        assert_eq!(records, expected);
        assert_eq!(fs::read_dir(location.path()).unwrap().count(), 0);
    }

    #[test]
    fn failed_or_cancelled_external_generation_removes_scratch() {
        let location = Scratch::new();
        let mut runs = Runs::new(location.path(), 2 * 1024 * 1024, 200).unwrap();
        runs.builder = PostingBuilder::new(64);
        let hashes = Hashes::from_text("a");
        for record in 0..32 {
            runs.push(record, hashes).unwrap();
        }
        assert_eq!(
            runs.finish(128, || false, |_, _| Ok(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::StorageFull
        );
        assert_eq!(fs::read_dir(location.path()).unwrap().count(), 0);

        let mut runs = Runs::new(location.path(), 2 * 1024 * 1024, 1024 * 1024).unwrap();
        runs.builder = PostingBuilder::new(64);
        for record in 0..32 {
            runs.push(record, hashes).unwrap();
        }
        assert!(
            !runs
                .finish(
                    128,
                    || true,
                    |_, _| panic!("cancelled generation published")
                )
                .unwrap()
        );
        assert_eq!(fs::read_dir(location.path()).unwrap().count(), 0);
    }
}

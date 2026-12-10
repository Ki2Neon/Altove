//! Live NTFS volume enumeration. Results stay untrusted until the caller
//! checks the search scope, permissions, and changes during the walk.

use std::{
    fmt, io,
    mem::offset_of,
    os::windows::io::{AsRawHandle, OwnedHandle},
    thread,
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER, HANDLE},
        System::{
            IO::DeviceIoControl,
            Ioctl::{
                FILE_LAYOUT_ENTRY, FILE_LAYOUT_NAME_ENTRY, FILE_LAYOUT_NAME_ENTRY_DOS,
                FILE_LAYOUT_NAME_ENTRY_PRIMARY, FSCTL_QUERY_FILE_LAYOUT,
                QUERY_FILE_LAYOUT_FILTER_TYPE_NONE, QUERY_FILE_LAYOUT_INCLUDE_NAMES,
                QUERY_FILE_LAYOUT_INPUT, QUERY_FILE_LAYOUT_OUTPUT, QUERY_FILE_LAYOUT_RESTART,
                QUERY_FILE_LAYOUT_SINGLE_INSTANCED,
            },
            Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN},
        },
    },
    core::Error,
};

#[cfg(feature = "search-perf")]
use rayon::{ThreadPool, prelude::*};
use windows::Win32::System::Ioctl::{
    FILE_REFERENCE_RANGE, QUERY_FILE_LAYOUT_FILTER_TYPE, QUERY_FILE_LAYOUT_FILTER_TYPE_FILEID,
};

const BATCH_BYTES: usize = 1024 * 1024;
const MAX_BATCH_BYTES: usize = 8 * BATCH_BYTES;
const PIPELINE_BUFFERS: usize = 2;
const CANCEL_POLL: Duration = Duration::from_millis(10);
const OUTPUT_BYTES: usize = size_of::<QUERY_FILE_LAYOUT_OUTPUT>();
const FILE_BYTES: usize = size_of::<FILE_LAYOUT_ENTRY>();
const NAME_BYTES: usize = offset_of!(FILE_LAYOUT_NAME_ENTRY, FileName);
const FILE_VERSION: u32 = 1;
pub(super) const LAYOUT_RANGES: usize = 64;
pub(super) const RANGE_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const INITIAL_RANGE_BUFFER_BYTES: usize = 128 * 1024;

pub(super) struct LayoutName<'a> {
    pub(super) file_ref: u64,
    pub(super) parent_ref: u64,
    pub(super) attributes: u32,
    name: &'a [u8],
}

impl<'a> LayoutName<'a> {
    pub(super) fn name_bytes(&self) -> &'a [u8] {
        self.name
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScanOutcome {
    Complete,
    Stopped,
}

#[derive(Debug)]
pub(super) enum LayoutError {
    InvalidData,
    BufferLimit,
    System(Error),
    Worker(io::Error),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidData => formatter.write_str("invalid NTFS file layout data"),
            Self::BufferLimit => formatter.write_str("NTFS file layout buffer limit exceeded"),
            Self::System(error) => fmt::Display::fmt(error, formatter),
            Self::Worker(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

/// The handle must refer to the verified local NTFS volume and be dedicated to
/// this walk. The kernel tracks its enumeration cursor on the open file.
/// A stopped or failed scan may already have emitted a prefix of the names.
pub(super) fn scan(
    volume: &OwnedHandle,
    stop: impl Fn() -> bool,
    visit: impl FnMut(LayoutName<'_>) -> bool,
) -> Result<ScanOutcome, LayoutError> {
    scan_with(
        |restart, output| read_layout(volume, restart, output),
        stop,
        visit,
    )
}

/// Each range has its own volume file object and therefore its own cursor.
#[cfg(feature = "search-perf")]
pub(super) fn scan_range(
    volume: &OwnedHandle,
    range: FILE_REFERENCE_RANGE,
    stop: impl Fn() -> bool,
    visit: impl FnMut(LayoutName<'_>) -> bool,
) -> Result<ScanOutcome, LayoutError> {
    scan_ranges(volume, &[range], stop, visit)
}

/// Open a single filtered layout cursor over a set of disjoint slot ranges.
pub(super) fn scan_ranges(
    volume: &OwnedHandle,
    ranges: &[FILE_REFERENCE_RANGE],
    stop: impl Fn() -> bool,
    mut visit: impl FnMut(LayoutName<'_>) -> bool,
) -> Result<ScanOutcome, LayoutError> {
    #[repr(C)]
    struct Input {
        count: u32,
        flags: u32,
        filter: QUERY_FILE_LAYOUT_FILTER_TYPE,
        reserved: u32,
        ranges: [FILE_REFERENCE_RANGE; LAYOUT_RANGES],
    }
    const RANGE_OFFSET: usize = offset_of!(Input, ranges);
    const _: () = assert!(RANGE_OFFSET == offset_of!(QUERY_FILE_LAYOUT_INPUT, Filter));
    if ranges.is_empty() || ranges.len() > LAYOUT_RANGES {
        return Err(LayoutError::InvalidData);
    }
    let mut input = Input {
        count: ranges.len() as u32,
        flags: QUERY_FILE_LAYOUT_INCLUDE_NAMES,
        filter: QUERY_FILE_LAYOUT_FILTER_TYPE_FILEID,
        reserved: 0,
        ranges: [FILE_REFERENCE_RANGE::default(); LAYOUT_RANGES],
    };
    input.ranges[..ranges.len()].copy_from_slice(ranges);
    let bytes = RANGE_OFFSET + size_of_val(ranges);
    // Restricted queries already run on a search worker. Reuse one aligned
    // buffer without creating a producer thread for every sparse batch.
    let mut batch = Batch {
        output: Vec::new(),
        written: 0,
    };
    reserve_batch(&mut batch.output, INITIAL_RANGE_BUFFER_BYTES)?;
    let mut restart = true;
    while !stop() {
        input.flags =
            QUERY_FILE_LAYOUT_INCLUDE_NAMES | (u32::from(restart) * QUERY_FILE_LAYOUT_RESTART);
        let capacity = size_of_val(batch.output.as_slice());
        match read_layout_input(
            volume,
            std::ptr::from_ref(&input).cast(),
            bytes,
            &mut batch.output,
        )? {
            ReadBatch::Data(written) if written <= capacity => {
                batch.written = written;
                if !decode_batch(batch.bytes(), &stop, &mut visit)? {
                    return Ok(ScanOutcome::Stopped);
                }
                restart = false;
            }
            ReadBatch::Data(_) => return Err(LayoutError::InvalidData),
            ReadBatch::Grow if capacity < RANGE_BUFFER_BYTES => {
                reserve_batch(&mut batch.output, capacity * 2)?;
            }
            ReadBatch::Grow => return Err(LayoutError::BufferLimit),
            ReadBatch::Eof => return Ok(ScanOutcome::Complete),
        }
    }
    Ok(ScanOutcome::Stopped)
}

/// Called only on the dedicated cache builder. Its I/O producer also lowers
/// resource priority because the producer owns the synchronous NTFS requests.
pub(super) fn scan_background(
    volume: &OwnedHandle,
    stop: impl Fn() -> bool,
    visit: impl FnMut(LayoutName<'_>) -> bool,
) -> Result<ScanOutcome, LayoutError> {
    background_priority();
    let mut started = false;
    scan_with(
        |restart, output| {
            if !started {
                background_priority();
                started = true;
            }
            read_layout(volume, restart, output)
        },
        stop,
        visit,
    )
}

fn background_priority() {
    // The pseudo-handle refers only to this dedicated thread.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

/// Shares validation and name matching across an existing search pool. Only
/// the calling thread receives matches, so it can apply the caller's token.
#[cfg(feature = "search-perf")]
pub(super) fn scan_matching_parallel(
    volume: &OwnedHandle,
    pool: &ThreadPool,
    stop: impl Fn() -> bool,
    matches: impl Fn(&[u8]) -> bool + Sync,
    visit: impl FnMut(LayoutName<'_>) -> bool,
) -> Result<(ScanOutcome, u64), LayoutError> {
    scan_matching_with(
        |restart, output| read_layout(volume, restart, output),
        pool,
        stop,
        matches,
        visit,
    )
}

enum ReadBatch {
    Data(usize),
    Grow,
    Eof,
}

struct Batch {
    output: Vec<u64>,
    written: usize,
}

impl Batch {
    fn bytes(&self) -> &[u8] {
        // The producer checks the written length against this initialized,
        // aligned buffer. It cannot overwrite these words until recycling.
        unsafe { std::slice::from_raw_parts(self.output.as_ptr().cast(), self.written) }
    }
}

fn scan_with(
    read: impl FnMut(bool, &mut [u64]) -> Result<ReadBatch, LayoutError> + Send,
    stop: impl Fn() -> bool,
    mut visit: impl FnMut(LayoutName<'_>) -> bool,
) -> Result<ScanOutcome, LayoutError> {
    scan_batches(read, PIPELINE_BUFFERS, &stop, |incoming, recycle| {
        consume_batches(incoming, recycle, &stop, &mut visit)
    })
}

fn scan_batches(
    read: impl FnMut(bool, &mut [u64]) -> Result<ReadBatch, LayoutError> + Send,
    buffers: usize,
    stop: &impl Fn() -> bool,
    consume: impl FnOnce(
        &flume::Receiver<Batch>,
        &flume::Sender<Vec<u64>>,
    ) -> Result<Option<ScanOutcome>, LayoutError>,
) -> Result<ScanOutcome, LayoutError> {
    if stop() {
        return Ok(ScanOutcome::Stopped);
    }
    thread::scope(|scope| {
        let (recycle, reusable) = flume::bounded(buffers);
        let (outgoing, incoming) = flume::bounded(buffers - 1);
        let producer = thread::Builder::new()
            .name("altove-mft-layout".into())
            .spawn_scoped(scope, move || {
                produce_batches(read, buffers, reusable, outgoing)
            })
            .map_err(LayoutError::Worker)?;
        let consumed = consume(&incoming, &recycle);
        // Closing both ends releases a worker waiting on the queue or on a
        // free buffer. A synchronous call already underway must finish.
        drop(incoming);
        drop(recycle);
        let produced = producer.join().unwrap_or_else(|_| {
            Err(LayoutError::Worker(io::Error::other(
                "NTFS file layout producer panicked",
            )))
        });
        match consumed? {
            Some(outcome) => Ok(outcome),
            None if stop() => Ok(ScanOutcome::Stopped),
            None => produced,
        }
    })
}

fn produce_batches(
    mut read: impl FnMut(bool, &mut [u64]) -> Result<ReadBatch, LayoutError>,
    buffers: usize,
    reusable: flume::Receiver<Vec<u64>>,
    outgoing: flume::Sender<Batch>,
) -> Result<ScanOutcome, LayoutError> {
    let mut initial = std::iter::repeat_with(Vec::new).take(buffers);
    let mut restart = true;
    while let Some(mut output) = initial.next().or_else(|| reusable.recv().ok()) {
        loop {
            if outgoing.is_disconnected() {
                return Ok(ScanOutcome::Stopped);
            }
            if output.is_empty() {
                reserve_batch(&mut output, BATCH_BYTES)?;
            }
            let capacity = size_of_val(output.as_slice());
            match read(restart, &mut output)? {
                ReadBatch::Data(written) if written <= capacity => {
                    restart = false;
                    if outgoing.send(Batch { output, written }).is_err() {
                        return Ok(ScanOutcome::Stopped);
                    }
                    break;
                }
                ReadBatch::Data(_) => return Err(LayoutError::InvalidData),
                ReadBatch::Grow => reserve_batch(&mut output, capacity * 2)?,
                ReadBatch::Eof => return Ok(ScanOutcome::Complete),
            }
        }
    }
    Ok(ScanOutcome::Stopped)
}

fn consume_batches(
    incoming: &flume::Receiver<Batch>,
    recycle: &flume::Sender<Vec<u64>>,
    stop: &impl Fn() -> bool,
    visit: &mut impl FnMut(LayoutName<'_>) -> bool,
) -> Result<Option<ScanOutcome>, LayoutError> {
    while !stop() {
        match incoming.recv_timeout(CANCEL_POLL) {
            Ok(batch) => {
                if !decode_batch(batch.bytes(), stop, visit)? || stop() {
                    return Ok(Some(ScanOutcome::Stopped));
                }
                // The recycle queue can hold every buffer in the pipeline.
                let _ = recycle.send(batch.output);
            }
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
    Ok(Some(ScanOutcome::Stopped))
}

#[cfg(feature = "search-perf")]
fn scan_matching_with(
    read: impl FnMut(bool, &mut [u64]) -> Result<ReadBatch, LayoutError> + Send,
    pool: &ThreadPool,
    stop: impl Fn() -> bool,
    matches: impl Fn(&[u8]) -> bool + Sync,
    mut visit: impl FnMut(LayoutName<'_>) -> bool,
) -> Result<(ScanOutcome, u64), LayoutError> {
    const MAX_PARALLEL_BATCHES: usize = 8;
    let width = pool.current_num_threads().min(MAX_PARALLEL_BATCHES);
    let mut visited = 0;
    let outcome = scan_batches(read, width + 1, &stop, |incoming, recycle| {
        let mut group = Vec::with_capacity(width);
        while !stop() {
            match incoming.recv_timeout(CANCEL_POLL) {
                Ok(first) => group.push(first),
                Err(flume::RecvTimeoutError::Timeout) => continue,
                Err(flume::RecvTimeoutError::Disconnected) => return Ok(None),
            }
            // Workers take the available backlog without delaying the first
            // batch for the sake of a fuller group.
            group.extend(incoming.try_iter().take(width - 1));
            if !visit_matching_group(&group, pool, &stop, &matches, &mut visit, &mut visited)? {
                return Ok(Some(ScanOutcome::Stopped));
            }
            for batch in group.drain(..) {
                let _ = recycle.send(batch.output);
            }
        }
        Ok(Some(ScanOutcome::Stopped))
    })?;
    Ok((outcome, visited))
}

#[cfg(feature = "search-perf")]
const MAX_BATCH_MATCHES: usize = 512;

#[cfg(feature = "search-perf")]
struct MatchingBatch<'a> {
    visited: u64,
    names: Vec<LayoutName<'a>>,
}

#[cfg(feature = "search-perf")]
fn match_batch<'a>(
    batch: &'a Batch,
    matches: &impl Fn(&[u8]) -> bool,
) -> Result<Option<MatchingBatch<'a>>, LayoutError> {
    // A narrow query needs a small buffer of names per kernel batch. A dense
    // prefilter falls back without letting the parallel stage grow unchecked.
    let mut result = MatchingBatch {
        visited: 0,
        names: Vec::new(),
    };
    let complete = decode_batch(batch.bytes(), &|| false, &mut |name| {
        result.visited += 1;
        if matches(name.name_bytes()) {
            if result.names.len() == MAX_BATCH_MATCHES {
                return false;
            }
            result.names.push(name);
        }
        true
    })?;
    Ok(complete.then_some(result))
}

#[cfg(feature = "search-perf")]
fn visit_matching_group(
    group: &[Batch],
    pool: &ThreadPool,
    stop: &impl Fn() -> bool,
    matches: &(impl Fn(&[u8]) -> bool + Sync),
    visit: &mut impl FnMut(LayoutName<'_>) -> bool,
    visited: &mut u64,
) -> Result<bool, LayoutError> {
    if stop() {
        return Ok(false);
    }
    let mut emit = |batch: MatchingBatch<'_>| {
        if stop() {
            return false;
        }
        *visited += batch.visited;
        for name in batch.names {
            if stop() || !visit(name) {
                return false;
            }
        }
        !stop()
    };
    if let [batch] = group {
        return Ok(match_batch(batch, matches)?.is_some_and(emit));
    }

    // Indexed collection preserves source order even when a later batch
    // finishes first. No permission check runs until validation completes.
    let batches = pool.install(|| {
        group
            .par_iter()
            .map(|batch| match_batch(batch, matches))
            .collect::<Vec<_>>()
    });
    let batches = batches.into_iter().collect::<Result<Vec<_>, _>>()?;
    if batches.iter().any(Option::is_none) {
        return Ok(false);
    }
    Ok(batches.into_iter().flatten().all(&mut emit))
}

fn read_layout(
    volume: &OwnedHandle,
    restart: bool,
    output: &mut [u64],
) -> Result<ReadBatch, LayoutError> {
    let input = QUERY_FILE_LAYOUT_INPUT {
        Flags: QUERY_FILE_LAYOUT_INCLUDE_NAMES | (u32::from(restart) * QUERY_FILE_LAYOUT_RESTART),
        FilterType: QUERY_FILE_LAYOUT_FILTER_TYPE_NONE,
        ..Default::default()
    };
    read_layout_input(
        volume,
        std::ptr::from_ref(&input).cast(),
        size_of::<QUERY_FILE_LAYOUT_INPUT>(),
        output,
    )
}

fn read_layout_input(
    volume: &OwnedHandle,
    input: *const std::ffi::c_void,
    bytes: usize,
    output: &mut [u64],
) -> Result<ReadBatch, LayoutError> {
    let mut written = 0;
    // The aligned input and output remain live for the synchronous call.
    let result = unsafe {
        DeviceIoControl(
            HANDLE(volume.as_raw_handle()),
            FSCTL_QUERY_FILE_LAYOUT,
            Some(input),
            bytes as u32,
            Some(output.as_mut_ptr().cast()),
            size_of_val(output) as u32,
            Some(&mut written),
            None,
        )
    };
    match result {
        Ok(()) => Ok(ReadBatch::Data(written as usize)),
        Err(error) if error.code() == ERROR_HANDLE_EOF.to_hresult() => Ok(ReadBatch::Eof),
        Err(error) if error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => Ok(ReadBatch::Grow),
        Err(error) => Err(LayoutError::System(error)),
    }
}

fn reserve_batch(output: &mut Vec<u64>, bytes: usize) -> Result<(), LayoutError> {
    if bytes > MAX_BATCH_BYTES {
        return Err(LayoutError::BufferLimit);
    }
    let words = bytes / size_of::<u64>();
    output
        .try_reserve_exact(words - output.len())
        .map_err(|_| LayoutError::BufferLimit)?;
    output.resize(words, 0);
    Ok(())
}

fn decode_batch<'a>(
    batch: &'a [u8],
    stop: &impl Fn() -> bool,
    visit: &mut impl FnMut(LayoutName<'a>) -> bool,
) -> Result<bool, LayoutError> {
    let count = number(batch, offset_of!(QUERY_FILE_LAYOUT_OUTPUT, FileEntryCount))? as usize;
    let first = number(batch, offset_of!(QUERY_FILE_LAYOUT_OUTPUT, FirstFileOffset))? as usize;
    let flags = number(batch, offset_of!(QUERY_FILE_LAYOUT_OUTPUT, Flags))?;
    if count == 0 || first < OUTPUT_BYTES || flags & QUERY_FILE_LAYOUT_SINGLE_INSTANCED == 0 {
        return Err(LayoutError::InvalidData);
    }
    let mut files = batch.get(first..).ok_or(LayoutError::InvalidData)?;
    if count > files.len() / FILE_BYTES {
        return Err(LayoutError::InvalidData);
    }
    for index in 0..count {
        if index.is_multiple_of(64) && stop() {
            return Ok(false);
        }
        let next = number(files, offset_of!(FILE_LAYOUT_ENTRY, NextFileOffset))? as usize;
        let (file, remaining) = if index + 1 == count && next == 0 {
            (files, &[][..])
        } else if index + 1 != count && next >= FILE_BYTES {
            files
                .split_at_checked(next)
                .ok_or(LayoutError::InvalidData)?
        } else {
            return Err(LayoutError::InvalidData);
        };
        if !decode_names(file, stop, visit)? {
            return Ok(false);
        }
        files = remaining;
    }
    Ok(true)
}

fn decode_names<'a>(
    file: &'a [u8],
    stop: &impl Fn() -> bool,
    visit: &mut impl FnMut(LayoutName<'a>) -> bool,
) -> Result<bool, LayoutError> {
    if file.len() < FILE_BYTES
        || number(file, offset_of!(FILE_LAYOUT_ENTRY, Version))? != FILE_VERSION
        || number(file, offset_of!(FILE_LAYOUT_ENTRY, FirstStreamOffset))? != 0
        || number(file, offset_of!(FILE_LAYOUT_ENTRY, ExtraInfoOffset))? != 0
    {
        return Err(LayoutError::InvalidData);
    }
    let first = number(file, offset_of!(FILE_LAYOUT_ENTRY, FirstNameOffset))? as usize;
    if first == 0 {
        return Ok(true);
    }
    if first < FILE_BYTES {
        return Err(LayoutError::InvalidData);
    }
    let file_ref = u64::from_le_bytes(field(
        file,
        offset_of!(FILE_LAYOUT_ENTRY, FileReferenceNumber),
    )?);
    let attributes = number(file, offset_of!(FILE_LAYOUT_ENTRY, FileAttributes))?;
    let mut names = file.get(first..).ok_or(LayoutError::InvalidData)?;
    let mut index = 0_usize;
    let mut has_long_name = false;
    loop {
        if index.is_multiple_of(64) && stop() {
            return Ok(false);
        }
        let next = number(names, offset_of!(FILE_LAYOUT_NAME_ENTRY, NextNameOffset))? as usize;
        let length = number(names, offset_of!(FILE_LAYOUT_NAME_ENTRY, FileNameLength))? as usize;
        let end = NAME_BYTES
            .checked_add(length)
            .ok_or(LayoutError::InvalidData)?;
        if length == 0 || !length.is_multiple_of(2) || (next != 0 && next < end) {
            return Err(LayoutError::InvalidData);
        }
        let name = names.get(NAME_BYTES..end).ok_or(LayoutError::InvalidData)?;
        if name.chunks_exact(2).any(|unit| unit == [0, 0]) {
            return Err(LayoutError::InvalidData);
        }
        let flags = number(names, offset_of!(FILE_LAYOUT_NAME_ENTRY, Flags))?;
        if flags & !(FILE_LAYOUT_NAME_ENTRY_PRIMARY | FILE_LAYOUT_NAME_ENTRY_DOS) != 0 {
            return Err(LayoutError::InvalidData);
        }
        // A name flagged both PRIMARY and DOS is also its real name. Only
        // a DOS-only alias is excluded from the visible directory entries.
        if flags != FILE_LAYOUT_NAME_ENTRY_DOS {
            has_long_name = true;
            let parent_ref = u64::from_le_bytes(field(
                names,
                offset_of!(FILE_LAYOUT_NAME_ENTRY, ParentFileReferenceNumber),
            )?);
            if !visit(LayoutName {
                file_ref,
                parent_ref,
                attributes,
                name,
            }) {
                return Ok(false);
            }
        }
        if next == 0 {
            return if has_long_name {
                Ok(true)
            } else {
                Err(LayoutError::InvalidData)
            };
        }
        names = names.get(next..).ok_or(LayoutError::InvalidData)?;
        index += 1;
    }
}

fn number(bytes: &[u8], offset: usize) -> Result<u32, LayoutError> {
    Ok(u32::from_le_bytes(field(bytes, offset)?))
}

fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], LayoutError> {
    bytes
        .get(offset..offset.checked_add(N).ok_or(LayoutError::InvalidData)?)
        .and_then(|field| field.try_into().ok())
        .ok_or(LayoutError::InvalidData)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        collections::HashSet,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn put(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn file(file_ref: u64, attributes: u32, links: &[(u64, u32, &[u16])]) -> Vec<u8> {
        let mut file = vec![0; FILE_BYTES];
        put(
            &mut file,
            offset_of!(FILE_LAYOUT_ENTRY, Version),
            FILE_VERSION,
        );
        put(
            &mut file,
            offset_of!(FILE_LAYOUT_ENTRY, FileAttributes),
            attributes,
        );
        let file_ref_offset = offset_of!(FILE_LAYOUT_ENTRY, FileReferenceNumber);
        file[file_ref_offset..file_ref_offset + 8].copy_from_slice(&file_ref.to_le_bytes());
        if !links.is_empty() {
            put(
                &mut file,
                offset_of!(FILE_LAYOUT_ENTRY, FirstNameOffset),
                FILE_BYTES as u32,
            );
        }
        for (index, &(parent, flags, name)) in links.iter().enumerate() {
            let units = name.len() * 2;
            let length = (NAME_BYTES + units).next_multiple_of(8);
            let mut link = vec![0; length];
            if index + 1 < links.len() {
                put(
                    &mut link,
                    offset_of!(FILE_LAYOUT_NAME_ENTRY, NextNameOffset),
                    length as u32,
                );
            }
            put(&mut link, offset_of!(FILE_LAYOUT_NAME_ENTRY, Flags), flags);
            put(
                &mut link,
                offset_of!(FILE_LAYOUT_NAME_ENTRY, FileNameLength),
                units as u32,
            );
            let parent_offset = offset_of!(FILE_LAYOUT_NAME_ENTRY, ParentFileReferenceNumber);
            link[parent_offset..parent_offset + 8].copy_from_slice(&parent.to_le_bytes());
            for (offset, unit) in name.iter().enumerate() {
                let start = NAME_BYTES + offset * 2;
                link[start..start + 2].copy_from_slice(&unit.to_le_bytes());
            }
            file.extend(link);
        }
        file
    }

    fn batch(mut files: Vec<Vec<u8>>) -> Vec<u8> {
        let mut output = vec![0; OUTPUT_BYTES];
        put(
            &mut output,
            offset_of!(QUERY_FILE_LAYOUT_OUTPUT, FileEntryCount),
            files.len() as u32,
        );
        put(
            &mut output,
            offset_of!(QUERY_FILE_LAYOUT_OUTPUT, FirstFileOffset),
            OUTPUT_BYTES as u32,
        );
        put(
            &mut output,
            offset_of!(QUERY_FILE_LAYOUT_OUTPUT, Flags),
            QUERY_FILE_LAYOUT_SINGLE_INSTANCED,
        );
        let len = files.len();
        for (index, file) in files.iter_mut().enumerate() {
            if index + 1 < len {
                let length = file.len() as u32;
                put(file, offset_of!(FILE_LAYOUT_ENTRY, NextFileOffset), length);
            }
            output.extend_from_slice(file);
        }
        output
    }

    fn fake_batch(bytes: &[u8], output: &mut [u64]) -> ReadBatch {
        assert!(bytes.len() <= size_of_val(output));
        for (part, word) in bytes.chunks(8).zip(output) {
            let mut encoded = [0; 8];
            encoded[..part.len()].copy_from_slice(part);
            *word = u64::from_le_bytes(encoded);
        }
        ReadBatch::Data(bytes.len())
    }

    #[cfg(feature = "search-perf")]
    fn owned_batch(bytes: &[u8]) -> Batch {
        let mut output = vec![0; bytes.len().div_ceil(8)];
        let _ = fake_batch(bytes, &mut output);
        Batch {
            output,
            written: bytes.len(),
        }
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_matching_batches_run_in_parallel_and_deliver_visible_names_in_order() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let group = [
            owned_batch(&batch(vec![file(
                42,
                32,
                &[
                    (7, FILE_LAYOUT_NAME_ENTRY_PRIMARY, &[65]),
                    (7, FILE_LAYOUT_NAME_ENTRY_DOS, &[88]),
                    (8, 0, &[67]),
                ],
            )])),
            owned_batch(&batch(vec![file(9, 32, &[(11, 0, &[66]), (11, 0, &[68])])])),
        ];
        let (finished_later_batch, later_batch_finished) = flume::bounded(1);
        let worker_mask = AtomicUsize::new(0);
        let caller = thread::current().id();
        let mut visited = 0;
        let mut matched = Vec::new();
        assert!(
            visit_matching_group(
                &group,
                &pool,
                &|| false,
                &|name| {
                    let worker = rayon::current_thread_index().unwrap();
                    worker_mask.fetch_or(1 << worker, Ordering::Relaxed);
                    match name[0] {
                        b'A' => later_batch_finished
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap(),
                        b'B' => finished_later_batch.send(()).unwrap(),
                        _ => {}
                    }
                    name[0] != b'D'
                },
                &mut |name| {
                    assert_eq!(thread::current().id(), caller);
                    matched.push((name.file_ref, name.parent_ref, name.name_bytes()[0]));
                    true
                },
                &mut visited,
            )
            .unwrap()
        );
        assert_eq!(worker_mask.load(Ordering::Relaxed).count_ones(), 2);
        assert_eq!(visited, 4);
        assert_eq!(matched, [(42, 7, b'A'), (42, 8, b'C'), (9, 11, b'B')]);
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_matching_batches_validate_unmatched_records_before_any_delivery() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let valid = batch(vec![file(1, 0, &[(7, 0, &[65])])]);
        let mut corrupt = batch(vec![file(2, 0, &[(7, 0, &[66])])]);
        corrupt[OUTPUT_BYTES + offset_of!(FILE_LAYOUT_ENTRY, Version)] = 2;
        let mut visited = 0;
        let result = visit_matching_group(
            &[owned_batch(&valid), owned_batch(&corrupt)],
            &pool,
            &|| false,
            &|name| name[0] == b'A',
            &mut |_| panic!("a group with an invalid batch cannot emit"),
            &mut visited,
        );
        assert!(matches!(result, Err(LayoutError::InvalidData)));
        assert_eq!(visited, 0);
    }

    #[cfg(feature = "search-perf")]
    #[test]
    fn mft_matching_batches_cancel_and_reject_dense_matches_at_the_boundary() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let bytes = batch(vec![file(1, 0, &[(7, 0, &[65])])]);
        let cancelled = Cell::new(false);
        let mut calls = 0;
        let outcome = scan_matching_with(
            |_, output| Ok(fake_batch(&bytes, output)),
            &pool,
            || cancelled.get(),
            |_| true,
            |_| {
                calls += 1;
                cancelled.set(true);
                true
            },
        );
        assert_eq!(outcome.unwrap().0, ScanOutcome::Stopped);
        assert_eq!(calls, 1);

        for count in [MAX_BATCH_MATCHES, MAX_BATCH_MATCHES + 1] {
            let source = batch(
                (1..=count)
                    .map(|id| file(id as u64, 0, &[(7, 0, &[65])]))
                    .collect(),
            );
            let mut calls = 0;
            let mut visited = 0;
            let complete = visit_matching_group(
                &[owned_batch(&source)],
                &pool,
                &|| false,
                &|_| true,
                &mut |_| {
                    calls += 1;
                    true
                },
                &mut visited,
            )
            .unwrap();
            assert_eq!(
                (complete, calls, visited),
                if count == MAX_BATCH_MATCHES {
                    (true, count, count as u64)
                } else {
                    (false, 0, 0)
                }
            );
        }
    }

    #[cfg(feature = "search-perf")]
    #[test]
    #[ignore = "release measurement with 3.2 million synthetic layout rows"]
    fn mft_matching_layout_random_names_profile() {
        use super::super::matcher::Needle;
        use std::time::Instant;

        const BATCH_COUNT: usize = 400;
        const ROWS_PER_BATCH: usize = 8_000;
        const PATTERNS: usize = 8;
        const HIT: &str = "197f49a0eedf495fb9e16fa2b1d3f082.txt";
        const MISS: &str = "c699c80d033c4b83af30267ca513f850.txt";
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .build()
            .unwrap();
        let templates: Vec<_> = (0..=PATTERNS)
            .map(|pattern| {
                let files = (0..ROWS_PER_BATCH)
                    .map(|row| {
                        let id = (pattern * ROWS_PER_BATCH + row + 1) as u64;
                        let random = id.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(23);
                        let name: Vec<_> = if pattern == PATTERNS && row == 0 {
                            HIT.encode_utf16().collect()
                        } else {
                            format!("{random:016x}.txt").encode_utf16().collect()
                        };
                        file(id, 32, &[(19, 0, &name)])
                    })
                    .collect();
                owned_batch(&batch(files))
            })
            .collect();
        for (term, expected) in [(HIT, 1), (MISS, 0)] {
            let needle = Needle::new(term, true);
            for parallel in [false, true, true, false] {
                let mut position = 0;
                let read = |restart, output: &mut [u64]| {
                    assert_eq!(restart, position == 0);
                    if position == BATCH_COUNT {
                        return Ok(ReadBatch::Eof);
                    }
                    let index = if position == BATCH_COUNT / 2 {
                        PATTERNS
                    } else {
                        position % PATTERNS
                    };
                    position += 1;
                    let source = &templates[index];
                    output[..source.output.len()].copy_from_slice(&source.output);
                    Ok(ReadBatch::Data(source.written))
                };
                let started = Instant::now();
                let mut delivered = 0;
                let mut first = None;
                let mut matched = |_: LayoutName<'_>| {
                    delivered += 1;
                    first.get_or_insert_with(|| started.elapsed());
                    true
                };
                let (outcome, visited) = if parallel {
                    scan_matching_with(read, &pool, || false, |name| needle.matches(name), matched)
                        .unwrap()
                } else {
                    let mut visited = 0;
                    let outcome = scan_with(
                        read,
                        || false,
                        |name| {
                            visited += 1;
                            !needle.matches(name.name_bytes()) || matched(name)
                        },
                    )
                    .unwrap();
                    (outcome, visited)
                };
                assert_eq!(outcome, ScanOutcome::Complete);
                assert_eq!(visited, (BATCH_COUNT * ROWS_PER_BATCH) as u64);
                assert_eq!(delivered, expected);
                eprintln!(
                    "layout parallel={parallel} rows={visited} hits={delivered} first={first:?} total={:?}",
                    started.elapsed()
                );
            }
        }
    }

    #[test]
    fn layout_pipeline_reads_ahead_with_two_buffers_and_drains_in_order() {
        let (reading_ahead, read_started) = flume::bounded(1);
        let mut buffers = HashSet::new();
        let mut offset = 0_u64;
        let mut entries = Vec::new();
        let result = scan_with(
            move |restart, output| {
                buffers.insert(output.as_ptr() as usize);
                assert!(buffers.len() <= PIPELINE_BUFFERS);
                assert_eq!(restart, offset == 0);
                offset += 1;
                if offset == 2 {
                    assert_eq!(buffers.len(), PIPELINE_BUFFERS);
                    reading_ahead.send(()).unwrap();
                }
                if offset > 6 {
                    return Ok(ReadBatch::Eof);
                }
                let bytes = batch(vec![file(offset, 0, &[(1, 0, &[65])])]);
                Ok(fake_batch(&bytes, output))
            },
            || false,
            |name| {
                if entries.is_empty() {
                    read_started.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                entries.push(name.file_ref);
                true
            },
        );
        assert_eq!(result.unwrap(), ScanOutcome::Complete);
        assert_eq!(entries, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn layout_pipeline_errors_after_a_valid_batch_without_claiming_completion() {
        for reader_fails in [false, true] {
            let valid = batch(vec![file(42, 0, &[(1, 0, &[65])])]);
            let mut sent_invalid = false;
            let mut visited = 0;
            let result = scan_with(
                move |restart, output| {
                    if restart {
                        Ok(fake_batch(&valid, output))
                    } else if reader_fails {
                        Err(LayoutError::BufferLimit)
                    } else if !sent_invalid {
                        sent_invalid = true;
                        Ok(fake_batch(&[0; OUTPUT_BYTES], output))
                    } else {
                        Ok(ReadBatch::Eof)
                    }
                },
                || false,
                |_| {
                    visited += 1;
                    true
                },
            );
            match result {
                Err(LayoutError::BufferLimit) => assert!(reader_fails),
                Err(LayoutError::InvalidData) => assert!(!reader_fails),
                other => panic!("expected a layout error after the valid batch, got {other:?}"),
            }
            assert_eq!(visited, 1);
        }
    }

    #[test]
    fn layout_pipeline_cancellation_and_visitor_stop_release_the_reader() {
        for decline in [false, true] {
            let valid = batch(vec![file(42, 0, &[(1, 0, &[65])])]);
            let cancelled = Cell::new(false);
            let reads = AtomicUsize::new(0);
            let mut visited = 0;
            let result = scan_with(
                |_, output| {
                    reads.fetch_add(1, Ordering::Relaxed);
                    Ok(fake_batch(&valid, output))
                },
                || cancelled.get(),
                |_| {
                    visited += 1;
                    cancelled.set(!decline);
                    !decline
                },
            );
            assert_eq!(result.unwrap(), ScanOutcome::Stopped);
            assert_eq!(visited, 1);
            assert!((1..=PIPELINE_BUFFERS).contains(&reads.load(Ordering::Relaxed)));
        }
    }

    #[test]
    fn layout_retains_all_long_links_and_preserves_utf16_units() {
        let primary = FILE_LAYOUT_NAME_ENTRY_PRIMARY;
        let dos = FILE_LAYOUT_NAME_ENTRY_DOS;
        let output = batch(vec![
            file(9, 16, &[(4, primary | dos, &[65])]),
            file(
                42,
                32,
                &[(9, primary, &[66]), (11, 0, &[0xd800, 67]), (9, dos, &[68])],
            ),
        ]);
        let mut names = Vec::new();
        assert!(
            decode_batch(&output, &|| false, &mut |name| {
                names.push((
                    name.file_ref,
                    name.parent_ref,
                    name.attributes,
                    name.name_bytes().to_vec(),
                ));
                true
            })
            .unwrap()
        );
        assert_eq!(
            names,
            [
                (9, 4, 16, vec![65, 0]),
                (42, 9, 32, vec![66, 0]),
                (42, 11, 32, vec![0, 0xd8, 67, 0])
            ],
        );
    }

    #[test]
    fn layout_rejects_bad_batch_counts_and_overlapping_name_offsets() {
        let output = batch(vec![file(42, 32, &[(9, 0, &[65]), (11, 0, &[66])])]);
        let mut bad_count = output.clone();
        put(
            &mut bad_count,
            offset_of!(QUERY_FILE_LAYOUT_OUTPUT, FileEntryCount),
            2,
        );
        assert!(matches!(
            decode_batch(&bad_count, &|| false, &mut |_| true),
            Err(LayoutError::InvalidData)
        ));
        let mut bad_name = output.clone();
        put(&mut bad_name, OUTPUT_BYTES + FILE_BYTES, NAME_BYTES as u32);
        assert!(matches!(
            decode_batch(&bad_name, &|| false, &mut |_| true),
            Err(LayoutError::InvalidData)
        ));
        let mut bad_file = output.clone();
        put(
            &mut bad_file,
            OUTPUT_BYTES + offset_of!(FILE_LAYOUT_ENTRY, NextFileOffset),
            FILE_BYTES as u32,
        );
        assert!(matches!(
            decode_batch(&bad_file, &|| false, &mut |_| true),
            Err(LayoutError::InvalidData)
        ));
        assert!(matches!(
            decode_batch(&output[..output.len() - 7], &|| false, &mut |_| true),
            Err(LayoutError::InvalidData)
        ));
        for flags in [FILE_LAYOUT_NAME_ENTRY_DOS, 4] {
            let output = batch(vec![file(42, 32, &[(9, flags, &[65])])]);
            assert!(matches!(
                decode_batch(&output, &|| false, &mut |_| panic!("untrusted name")),
                Err(LayoutError::InvalidData)
            ));
        }
    }

    #[test]
    fn layout_stops_on_cancellation_or_a_declined_candidate() {
        let output = batch(vec![file(42, 32, &[(9, 0, &[65]), (11, 0, &[66])])]);
        assert!(!decode_batch(&output, &|| true, &mut |_| panic!("cancelled")).unwrap());
        let mut visited = 0;
        assert!(
            !decode_batch(&output, &|| false, &mut |_| {
                visited += 1;
                false
            })
            .unwrap()
        );
        assert_eq!(visited, 1);
    }
}

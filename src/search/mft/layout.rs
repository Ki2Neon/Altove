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

const BATCH_BYTES: usize = 1024 * 1024;
const MAX_BATCH_BYTES: usize = 8 * BATCH_BYTES;
const PIPELINE_BUFFERS: usize = 2;
const CANCEL_POLL: Duration = Duration::from_millis(10);
const OUTPUT_BYTES: usize = size_of::<QUERY_FILE_LAYOUT_OUTPUT>();
const FILE_BYTES: usize = size_of::<FILE_LAYOUT_ENTRY>();
const NAME_BYTES: usize = offset_of!(FILE_LAYOUT_NAME_ENTRY, FileName);
const FILE_VERSION: u32 = 1;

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
    if stop() {
        return Ok(ScanOutcome::Stopped);
    }
    thread::scope(|scope| {
        let (recycle, reusable) = flume::bounded(PIPELINE_BUFFERS);
        let (outgoing, incoming) = flume::bounded(PIPELINE_BUFFERS - 1);
        let producer = thread::Builder::new()
            .name("altove-mft-layout".into())
            .spawn_scoped(scope, move || produce_batches(read, reusable, outgoing))
            .map_err(LayoutError::Worker)?;
        let consumed = consume_batches(&incoming, &recycle, &stop, &mut visit);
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
    reusable: flume::Receiver<Vec<u64>>,
    outgoing: flume::Sender<Batch>,
) -> Result<ScanOutcome, LayoutError> {
    let mut initial = std::iter::repeat_with(Vec::new).take(PIPELINE_BUFFERS);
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
    let mut written = 0;
    // The aligned input and output remain live for the synchronous call.
    let result = unsafe {
        DeviceIoControl(
            HANDLE(volume.as_raw_handle()),
            FSCTL_QUERY_FILE_LAYOUT,
            Some((&raw const input).cast()),
            size_of::<QUERY_FILE_LAYOUT_INPUT>() as u32,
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

fn decode_batch(
    batch: &[u8],
    stop: &impl Fn() -> bool,
    visit: &mut impl FnMut(LayoutName<'_>) -> bool,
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

fn decode_names(
    file: &[u8],
    stop: &impl Fn() -> bool,
    visit: &mut impl FnMut(LayoutName<'_>) -> bool,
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

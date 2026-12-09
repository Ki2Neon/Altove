//! The anonymous NTFS journal supplies extra invalidation hints during a
//! continuous directory watch. Its cursor is not a substitute for that watch.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Position {
    id: u64,
    offset: i64,
}

pub(super) struct Change {
    pub(super) file: u64,
    pub(super) parent: u64,
    pub(super) subtree: bool,
    pub(super) hard_links: bool,
}

#[cfg(windows)]
pub(super) use windows_journal::{position, read};

#[cfg(not(windows))]
pub(super) fn position(_: &Path) -> Option<Position> {
    None
}

#[cfg(not(windows))]
pub(super) fn read(_: &Path, _: Position, _: impl Fn() -> bool) -> Option<Vec<Change>> {
    None
}

#[cfg(windows)]
mod windows_journal {
    use std::{
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };

    use windows::{
        Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
                FILE_TRAVERSE, OPEN_EXISTING,
            },
            System::{
                IO::DeviceIoControl,
                Ioctl::{
                    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, USN_REASON_CLOSE,
                    USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE, USN_REASON_HARD_LINK_CHANGE,
                    USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME,
                    USN_REASON_REPARSE_POINT_CHANGE, USN_REASON_SECURITY_CHANGE,
                },
            },
        },
        core::PCWSTR,
    };

    use super::{Change, Path, Position};

    const MAX_RECORDS: usize = 32_768;
    const DIRECTORY: u32 = 0x10;
    const SUBTREE_REASONS: u32 = USN_REASON_FILE_CREATE
        | USN_REASON_FILE_DELETE
        | USN_REASON_RENAME_OLD_NAME
        | USN_REASON_RENAME_NEW_NAME
        | USN_REASON_REPARSE_POINT_CHANGE
        | USN_REASON_SECURITY_CHANGE;

    fn volume(root: &Path) -> Option<OwnedHandle> {
        let drive = crate::browser::drive_letter(root)?;
        let path: Vec<u16> = format!(r"\\.\{}:", char::from(drive))
            .encode_utf16()
            .chain([0])
            .collect();
        // FILE_TRAVERSE lets an ordinary user query the existing journal.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                FILE_TRAVERSE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .ok()?;
        Some(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    fn call(volume: &OwnedHandle, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
        let mut returned = 0;
        // The input and output slices remain allocated until the synchronous call returns.
        unsafe {
            DeviceIoControl(
                HANDLE(volume.as_raw_handle()),
                code,
                (!input.is_empty()).then_some(input.as_ptr().cast()),
                input.len() as u32,
                Some(output.as_mut_ptr().cast()),
                output.len() as u32,
                Some(&mut returned),
                None,
            )
        }
        .map_err(io::Error::other)?;
        usize::try_from(returned)
            .ok()
            .filter(|&size| size <= output.len())
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    fn value<const N: usize>(bytes: &[u8], offset: usize) -> Option<[u8; N]> {
        bytes.get(offset..offset + N)?.try_into().ok()
    }

    fn bounds(volume: &OwnedHandle) -> Option<(Position, i64)> {
        let mut bytes = [0_u8; 128];
        let size = call(volume, FSCTL_QUERY_USN_JOURNAL, &[], &mut bytes).ok()?;
        let bytes = &bytes[..size];
        let id = u64::from_le_bytes(value(bytes, 0)?);
        let first = i64::from_le_bytes(value(bytes, 8)?);
        let offset = i64::from_le_bytes(value(bytes, 16)?);
        let lowest = i64::from_le_bytes(value(bytes, 24)?);
        Some((Position { id, offset }, first.max(lowest)))
    }

    pub(in crate::search) fn position(root: &Path) -> Option<Position> {
        Some(bounds(&volume(root)?)?.0)
    }

    pub(in crate::search) fn read(
        root: &Path,
        from: Position,
        stop: impl Fn() -> bool,
    ) -> Option<Vec<Change>> {
        let volume = volume(root)?;
        let (to, lowest) = bounds(&volume)?;
        if to.id != from.id || !(lowest..=to.offset).contains(&from.offset) {
            return None;
        }
        let mut cursor = from.offset;
        let mut input = [0_u8; 40];
        input[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        input[32..40].copy_from_slice(&to.id.to_le_bytes());
        let mut output = vec![0_u8; 64 * 1024];
        let mut changes = Vec::new();
        while cursor < to.offset {
            if stop() || changes.len() >= MAX_RECORDS {
                return None;
            }
            input[..8].copy_from_slice(&cursor.to_le_bytes());
            let used = call(
                &volume,
                FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                &input,
                &mut output,
            )
            .ok()?;
            let bytes = &output[..used];
            let next = i64::from_le_bytes(value(bytes, 0)?);
            if next <= cursor {
                return None;
            }
            parse(&bytes[8..], cursor, to.offset, &mut changes)?;
            cursor = next;
        }
        let (end, oldest) = bounds(&volume)?;
        (end.id == to.id && oldest <= from.offset).then_some(changes)
    }

    fn parse(mut records: &[u8], start: i64, end: i64, changes: &mut Vec<Change>) -> Option<()> {
        let mut previous = start.checked_sub(1)?;
        while !records.is_empty() {
            let length = u32::from_le_bytes(value(records, 0)?) as usize;
            if length < 60
                || !length.is_multiple_of(8)
                || u16::from_le_bytes(value(records, 4)?) != 2
            {
                return None;
            }
            let (record, rest) = records.split_at_checked(length)?;
            records = rest;
            let offset = i64::from_le_bytes(value(record, 24)?);
            if offset <= previous {
                return None;
            }
            previous = offset;
            let reason = u32::from_le_bytes(value(record, 40)?) & !USN_REASON_CLOSE;
            if offset >= end || reason == 0 {
                continue;
            }
            let attributes = u32::from_le_bytes(value(record, 52)?);
            if changes.len() >= MAX_RECORDS {
                return None;
            }
            changes.push(Change {
                file: u64::from_le_bytes(value(record, 8)?),
                parent: u64::from_le_bytes(value(record, 16)?),
                subtree: attributes & DIRECTORY != 0 && reason & SUBTREE_REASONS != 0,
                hard_links: reason & USN_REASON_HARD_LINK_CHANGE != 0,
            });
        }
        Some(())
    }

    #[cfg(test)]
    #[test]
    fn record_versions_bounds_and_checkpoint_are_checked() {
        let mut record = [0_u8; 64];
        record[..4].copy_from_slice(&64_u32.to_le_bytes());
        record[4..6].copy_from_slice(&2_u16.to_le_bytes());
        record[8..16].copy_from_slice(&11_u64.to_le_bytes());
        record[16..24].copy_from_slice(&4_u64.to_le_bytes());
        record[24..32].copy_from_slice(&100_i64.to_le_bytes());
        record[40..44].copy_from_slice(&USN_REASON_SECURITY_CHANGE.to_le_bytes());
        record[52..56].copy_from_slice(&DIRECTORY.to_le_bytes());
        let mut changes = Vec::new();
        assert!(parse(&record[..63], 100, 101, &mut changes).is_none());
        assert!(parse(&record, 101, 110, &mut changes).is_none());
        parse(&record, 100, 100, &mut changes).unwrap();
        assert!(changes.is_empty());
        parse(&record, 100, 101, &mut changes).unwrap();
        assert!(matches!(
            changes.as_slice(),
            [Change {
                file: 11,
                parent: 4,
                subtree: true,
                ..
            }]
        ));
        record[4] = 3;
        assert!(parse(&record, 100, 101, &mut changes).is_none());
    }
}

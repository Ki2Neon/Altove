//! The anonymous NTFS journal supplies extra invalidation hints during a
//! continuous directory watch. Its cursor is not a substitute for that watch.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Position {
    id: u64,
    offset: i64,
}

#[cfg(windows)]
impl Position {
    pub(super) fn from_parts(id: u64, offset: i64) -> Self {
        Self { id, offset }
    }

    pub(super) fn parts(self) -> (u64, i64) {
        (self.id, self.offset)
    }
}

#[cfg(windows)]
pub(super) struct NameChange {
    pub(super) file: u64,
    pub(super) parent: u64,
}

#[cfg(test)]
pub(super) struct Change {
    pub(super) file: u64,
    pub(super) parent: u64,
    pub(super) subtree: bool,
    pub(super) hard_links: bool,
}

#[cfg(all(windows, any(test, feature = "search-perf")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NameStability {
    Stable,
    Changed,
    Unavailable,
}

#[cfg(all(windows, feature = "search-perf", test))]
pub(super) use windows_journal::history_covers;
#[cfg(all(windows, test))]
pub(super) use windows_journal::read;
#[cfg(windows)]
pub(super) use windows_journal::{index_name_changes, position};
#[cfg(all(windows, feature = "search-perf"))]
pub(super) use windows_journal::{leaf_parent_changes, name_stability};

#[cfg(not(windows))]
pub(super) fn position(_: &Path) -> Option<Position> {
    None
}

#[cfg(all(test, not(windows)))]
pub(super) fn read(_: &Path, _: Position, _: impl Fn() -> bool) -> Option<Vec<Change>> {
    None
}

#[cfg(windows)]
mod windows_journal {
    use std::{
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };

    use std::time::{Duration, Instant};
    #[cfg(any(test, feature = "search-perf"))]
    use windows::Win32::{
        Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
        System::Ioctl::{
            USN_REASON_DATA_EXTEND, USN_REASON_DATA_OVERWRITE, USN_REASON_DATA_TRUNCATION,
        },
    };
    use windows::{
        Win32::{
            Foundation::{GENERIC_READ, HANDLE},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
                FILE_TRAVERSE, OPEN_EXISTING,
            },
            System::{
                IO::DeviceIoControl,
                Ioctl::{
                    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                    FSCTL_READ_USN_JOURNAL, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
                    USN_REASON_HARD_LINK_CHANGE, USN_REASON_RENAME_NEW_NAME,
                    USN_REASON_RENAME_OLD_NAME,
                },
            },
        },
        core::PCWSTR,
    };

    #[cfg(test)]
    use super::Change;
    #[cfg(any(test, feature = "search-perf"))]
    use super::NameStability;
    use super::{NameChange, Path, Position};
    #[cfg(any(test, feature = "search-perf"))]
    use windows::Win32::System::Ioctl::USN_REASON_CLOSE;
    #[cfg(test)]
    use windows::Win32::System::Ioctl::{
        USN_REASON_REPARSE_POINT_CHANGE, USN_REASON_SECURITY_CHANGE,
    };

    const MAX_RECORDS: usize = 32_768;
    const MAX_STABILITY_TIME: Duration = Duration::from_millis(100);
    const INDEX_REPLAY_TIME: Duration = Duration::from_secs(2);
    const MAX_INDEX_CHANGES: usize = 16_384;
    #[cfg(any(test, feature = "search-perf"))]
    const DIRECTORY: u32 = 0x10;
    #[cfg(any(test, feature = "search-perf"))]
    const DATA_REASONS: u32 =
        USN_REASON_DATA_OVERWRITE | USN_REASON_DATA_EXTEND | USN_REASON_DATA_TRUNCATION;
    const LEAF_NAME_REASONS: u32 = USN_REASON_FILE_CREATE
        | USN_REASON_FILE_DELETE
        | USN_REASON_RENAME_OLD_NAME
        | USN_REASON_RENAME_NEW_NAME;
    #[cfg(any(test, feature = "search-perf"))]
    const MAX_LEAF_PARENTS: usize = 64;
    #[cfg(test)]
    const SUBTREE_REASONS: u32 = USN_REASON_FILE_CREATE
        | USN_REASON_FILE_DELETE
        | USN_REASON_RENAME_OLD_NAME
        | USN_REASON_RENAME_NEW_NAME
        | USN_REASON_REPARSE_POINT_CHANGE
        | USN_REASON_SECURITY_CHANGE;

    fn volume(root: &Path) -> Option<OwnedHandle> {
        open_volume(root, FILE_TRAVERSE.0)
    }

    fn open_volume(root: &Path, access: u32) -> Option<OwnedHandle> {
        let drive = crate::browser::drive_letter(root)?;
        let path: Vec<u16> = format!(r"\\.\{}:", char::from(drive))
            .encode_utf16()
            .chain([0])
            .collect();
        // FILE_TRAVERSE lets an ordinary user query the existing journal.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                access,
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

    fn journal_input(id: u64) -> [u8; 40] {
        let mut input = [0_u8; 40];
        // READ_USN_JOURNAL_DATA_V0. Keep every reason and don't wait for more data.
        input[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        input[32..40].copy_from_slice(&id.to_le_bytes());
        input
    }

    fn covers_window(before: Position, after: Position, (head, oldest): (Position, i64)) -> bool {
        before.id != 0
            && before.id == after.id
            && after.id == head.id
            && 0 <= oldest
            && oldest <= before.offset
            && before.offset <= after.offset
            && after.offset <= head.offset
    }

    pub(in crate::search) fn position(root: &Path) -> Option<Position> {
        Some(bounds(&volume(root)?)?.0)
    }

    #[cfg(all(test, feature = "search-perf"))]
    pub(in crate::search) fn history_covers(
        root: &Path,
        before: Position,
        after: Position,
    ) -> bool {
        volume(root)
            .and_then(|volume| bounds(&volume))
            .is_some_and(|window| covers_window(before, after, window))
    }

    /// Observe the available journal records within `[before, after)`. NTFS
    /// can aggregate repeated reasons, so this accompanies a live directory watch.
    #[cfg(any(test, feature = "search-perf"))]
    pub(in crate::search) fn name_stability(
        root: &Path,
        before: Position,
        after: Position,
        stop: impl Fn() -> bool,
    ) -> NameStability {
        match read_name_window(root, before, after, false, stop, stability_page) {
            Some(true) => NameStability::Stable,
            Some(false) => NameStability::Changed,
            None => NameStability::Unavailable,
        }
    }

    /// Read the identities changed in the journal window, on the elevated side.
    pub(in crate::search) fn index_name_changes(
        root: &Path,
        before: Position,
        after: Position,
        stop: impl Fn() -> bool,
    ) -> Option<Vec<NameChange>> {
        let mut changes = Vec::new();
        read_name_window(
            root,
            before,
            after,
            true,
            stop,
            |bytes, start, end, remaining| {
                checked_name_page(bytes, start, end, remaining, true, |record, shift| {
                    let reasons = u32::from_le_bytes(value(record, 40 + shift)?);
                    if reasons & (LEAF_NAME_REASONS | USN_REASON_HARD_LINK_CHANGE) == 0 {
                        return Some(true);
                    }
                    let file = u64::from_le_bytes(value(record, 8)?);
                    let parent =
                        u64::from_le_bytes(value(record, if shift == 0 { 16 } else { 24 })?);
                    if matches!(file, 0 | u64::MAX)
                        || matches!(parent, 0 | u64::MAX)
                        || (shift != 0
                            && (value::<8>(record, 16)? != [0; 8]
                                || value::<8>(record, 32)? != [0; 8]))
                        || changes.len() >= MAX_INDEX_CHANGES
                    {
                        return None;
                    }
                    changes.push(NameChange { file, parent });
                    Some(true)
                })
            },
        )?
        .then_some(changes)
    }

    /// Additional parent references to replay alongside an independently drained
    /// directory watcher. The journal can aggregate changes, so it cannot prove
    /// completeness by itself.
    #[cfg(feature = "search-perf")]
    pub(in crate::search) fn leaf_parent_changes(
        root: &Path,
        before: Position,
        after: Position,
        stop: impl Fn() -> bool,
    ) -> Option<Vec<u64>> {
        let mut parents = Vec::new();
        read_name_window(
            root,
            before,
            after,
            false,
            stop,
            |bytes, start, end, remaining| {
                leaf_parent_page(bytes, start, end, remaining, &mut parents)
            },
        )?
        .then_some(parents)
    }

    fn read_name_window(
        root: &Path,
        before: Position,
        after: Position,
        names: bool,
        stop: impl Fn() -> bool,
        mut inspect: impl FnMut(&[u8], i64, i64, &mut usize) -> Option<(i64, bool)>,
    ) -> Option<bool> {
        let started = Instant::now();
        let budget = if names {
            INDEX_REPLAY_TIME
        } else {
            MAX_STABILITY_TIME
        };
        let expired = || stop() || started.elapsed() >= budget;
        if expired() || before.id != after.id || before.offset > after.offset {
            return None;
        }
        let (volume, ioctl) = if names {
            (open_volume(root, GENERIC_READ.0)?, FSCTL_READ_USN_JOURNAL)
        } else {
            (volume(root)?, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL)
        };
        if expired() || !covers_window(before, after, bounds(&volume)?) || expired() {
            return None;
        }
        if before.offset == after.offset {
            return Some(true);
        }

        let mut cursor = before.offset;
        let mut input = journal_input(before.id);
        if names {
            input[8..12]
                .copy_from_slice(&(LEAF_NAME_REASONS | USN_REASON_HARD_LINK_CHANGE).to_le_bytes());
        }
        let mut output = vec![0_u8; 64 * 1024];
        let mut remaining = MAX_RECORDS;
        while cursor < after.offset {
            if expired() {
                return None;
            }
            input[..8].copy_from_slice(&cursor.to_le_bytes());
            let used = call(&volume, ioctl, &input, &mut output).ok()?;
            if expired() {
                return None;
            }
            let (next, accepted) = inspect(&output[..used], cursor, after.offset, &mut remaining)?;
            if !accepted {
                return Some(false);
            }
            cursor = next;
        }
        let (head, oldest) = bounds(&volume)?;
        (!expired() && cursor <= head.offset && covers_window(before, after, (head, oldest)))
            .then_some(true)
    }

    #[cfg(any(test, feature = "search-perf"))]
    fn stability_page(
        bytes: &[u8],
        start: i64,
        end: i64,
        remaining: &mut usize,
    ) -> Option<(i64, bool)> {
        checked_name_page(bytes, start, end, remaining, false, |record, shift| {
            let reason = u32::from_le_bytes(value(record, 40 + shift)?);
            let attributes = u32::from_le_bytes(value(record, 52 + shift)?);
            Some(
                reason & DATA_REASONS != 0
                    && reason & !(DATA_REASONS | USN_REASON_CLOSE) == 0
                    && attributes & (DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT.0) == 0,
            )
        })
    }

    #[cfg(any(test, feature = "search-perf"))]
    fn leaf_parent_page(
        bytes: &[u8],
        start: i64,
        end: i64,
        remaining: &mut usize,
        parents: &mut Vec<u64>,
    ) -> Option<(i64, bool)> {
        checked_name_page(bytes, start, end, remaining, false, |record, shift| {
            let reason = u32::from_le_bytes(value(record, 40 + shift)?);
            let attributes = u32::from_le_bytes(value(record, 52 + shift)?);
            // V3 widens both references to 128 bits. NTFS uses the low 64 bits.
            let wide_ids = shift != 0;
            let parent_offset = if wide_ids { 24 } else { 16 };
            let file = u64::from_le_bytes(value(record, 8)?);
            let parent = u64::from_le_bytes(value(record, parent_offset)?);
            let leaf_or_data = DATA_REASONS | LEAF_NAME_REASONS;
            if reason & leaf_or_data == 0
                || reason & !(leaf_or_data | USN_REASON_CLOSE) != 0
                || attributes & (DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                || matches!(file, 0 | u64::MAX)
                || matches!(parent, 0 | u64::MAX)
                || file == parent
                || (wide_ids
                    && (value::<8>(record, 16)? != [0; 8]
                        || value::<8>(record, parent_offset + 8)? != [0; 8]))
            {
                return None;
            }
            if reason & LEAF_NAME_REASONS != 0
                && let Err(index) = parents.binary_search(&parent)
            {
                if parents.len() >= MAX_LEAF_PARENTS {
                    return None;
                }
                parents.insert(index, parent);
            }
            Some(true)
        })
    }

    fn checked_name_page(
        bytes: &[u8],
        start: i64,
        end: i64,
        remaining: &mut usize,
        filtered: bool,
        mut inspect: impl FnMut(&[u8], usize) -> Option<bool>,
    ) -> Option<(i64, bool)> {
        let (next, mut records) = bytes.split_first_chunk::<8>()?;
        let next = i64::from_le_bytes(*next);
        // The kernel can advance through a page without returning a record
        // when none match the selected reasons. A stationary cursor proves nothing.
        if next <= start || (records.is_empty() && !filtered) {
            return None;
        }
        let mut previous = start.checked_sub(1)?;
        let mut accepted = true;
        while !records.is_empty() {
            *remaining = remaining.checked_sub(1)?;
            let (version, record, rest) = split_record(records)?;
            records = rest;
            let field_shift = match version {
                2 if record.len() >= 60 => 0,
                3 if record.len() >= 76 => 16,
                _ => return None,
            };
            if u16::from_le_bytes(value(record, 6)?) != 0 {
                return None;
            }
            let name_length = usize::from(u16::from_le_bytes(value(record, 56 + field_shift)?));
            let name_offset = usize::from(u16::from_le_bytes(value(record, 58 + field_shift)?));
            if (name_length != 0 || name_offset != 0)
                && (!name_length.is_multiple_of(2)
                    || !name_offset.is_multiple_of(2)
                    || name_offset < 60 + field_shift
                    || name_offset + name_length > record.len())
            {
                return None;
            }
            let offset = i64::from_le_bytes(value(record, 24 + field_shift)?);
            if offset <= previous || offset >= next {
                return None;
            }
            previous = offset;
            if offset < end {
                accepted &= inspect(record, field_shift)?;
            }
        }
        Some((next, accepted))
    }

    #[cfg(test)]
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
        let mut input = journal_input(to.id);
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

    #[cfg(test)]
    fn parse(mut records: &[u8], start: i64, end: i64, changes: &mut Vec<Change>) -> Option<()> {
        let mut previous = start.checked_sub(1)?;
        while !records.is_empty() {
            let (version, record, rest) = split_record(records)?;
            if version != 2 || record.len() < 60 {
                return None;
            }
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

    fn split_record(bytes: &[u8]) -> Option<(u16, &[u8], &[u8])> {
        let length = u32::from_le_bytes(value(bytes, 0)?) as usize;
        if length < 8 || !length.is_multiple_of(8) {
            return None;
        }
        let (record, rest) = bytes.split_at_checked(length)?;
        Some((u16::from_le_bytes(value(record, 4)?), record, rest))
    }

    #[cfg(test)]
    mod stability_tests {
        use windows::Win32::System::Ioctl::USN_REASON_BASIC_INFO_CHANGE;

        use super::*;

        #[test]
        fn filtered_index_page_requires_an_advancing_cursor_even_without_matching_records() {
            let start = 100_i64;
            let next = 200_i64;
            let mut remaining = 1;
            fn no_records(_: &[u8], _: usize) -> Option<bool> {
                panic!("unexpected record in cursor-only response");
            }
            assert_eq!(
                checked_name_page(
                    &next.to_le_bytes(),
                    start,
                    next,
                    &mut remaining,
                    true,
                    no_records
                ),
                Some((next, true))
            );
            assert_eq!(remaining, 1);
            assert!(
                checked_name_page(
                    &start.to_le_bytes(),
                    start,
                    next,
                    &mut remaining,
                    true,
                    no_records
                )
                .is_none()
            );
            assert!(
                checked_name_page(
                    &next.to_le_bytes(),
                    start,
                    next,
                    &mut remaining,
                    false,
                    no_records
                )
                .is_none()
            );
        }

        fn record(version: u16, offset: i64, reason: u32, attributes: u32) -> Vec<u8> {
            let shift = if version == 3 { 16 } else { 0 };
            let length = 64 + shift;
            let mut record = vec![0; length];
            record[..4].copy_from_slice(&(length as u32).to_le_bytes());
            record[4..6].copy_from_slice(&version.to_le_bytes());
            record[24 + shift..32 + shift].copy_from_slice(&offset.to_le_bytes());
            record[40 + shift..44 + shift].copy_from_slice(&reason.to_le_bytes());
            record[52 + shift..56 + shift].copy_from_slice(&attributes.to_le_bytes());
            record
        }

        fn identified_record(version: u16, offset: i64, reason: u32, parent: u64) -> Vec<u8> {
            let mut row = record(version, offset, reason, FILE_ATTRIBUTE_NORMAL.0);
            let parent_start = if version == 3 { 24 } else { 16 };
            row[8..16].copy_from_slice(&77_u64.to_le_bytes());
            row[parent_start..parent_start + 8].copy_from_slice(&parent.to_le_bytes());
            row
        }

        #[test]
        fn leaf_parent_pages_keep_sorted_unique_rename_parents_and_ignore_safe_data() {
            let mut first = 130_i64.to_le_bytes().to_vec();
            first.extend(identified_record(2, 100, USN_REASON_RENAME_OLD_NAME, 9));
            first.extend(identified_record(3, 110, USN_REASON_RENAME_NEW_NAME, 4));
            first.extend(identified_record(
                2,
                120,
                USN_REASON_DATA_OVERWRITE | USN_REASON_CLOSE,
                8,
            ));
            let mut second = 180_i64.to_le_bytes().to_vec();
            second.extend(identified_record(
                3,
                130,
                USN_REASON_FILE_CREATE | USN_REASON_DATA_EXTEND | USN_REASON_CLOSE,
                4,
            ));
            second.extend(identified_record(2, 140, USN_REASON_FILE_DELETE, 6));
            second.extend(identified_record(3, 155, USN_REASON_SECURITY_CHANGE, 2));
            let mut parents = Vec::new();
            let mut remaining = 6;
            assert_eq!(
                leaf_parent_page(&first, 100, 155, &mut remaining, &mut parents),
                Some((130, true))
            );
            assert_eq!(
                leaf_parent_page(&second, 130, 155, &mut remaining, &mut parents),
                Some((180, true))
            );
            assert_eq!(parents, [4, 6, 9]);
            assert_eq!(remaining, 0);
        }

        #[test]
        fn leaf_parent_page_rejects_special_or_ambiguous_records() {
            let check = |row| {
                let mut bytes = 130_i64.to_le_bytes().to_vec();
                bytes.extend(row);
                assert_eq!(
                    leaf_parent_page(&bytes, 100, 125, &mut 1, &mut Vec::new()),
                    None
                );
            };

            for reason in [
                0,
                USN_REASON_CLOSE,
                USN_REASON_BASIC_INFO_CHANGE,
                USN_REASON_HARD_LINK_CHANGE,
                USN_REASON_REPARSE_POINT_CHANGE,
                USN_REASON_SECURITY_CHANGE,
                USN_REASON_RENAME_NEW_NAME | (1 << 30),
            ] {
                check(identified_record(2, 100, reason, 4));
            }
            for attributes in [DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT.0] {
                let mut row = identified_record(2, 100, USN_REASON_FILE_CREATE, 4);
                row[52..56].copy_from_slice(&attributes.to_le_bytes());
                check(row);
            }
            for parent in [0, u64::MAX, 77] {
                check(identified_record(3, 100, USN_REASON_FILE_DELETE, parent));
            }
            for file in [0_u64, u64::MAX] {
                let mut row = identified_record(2, 100, USN_REASON_DATA_EXTEND, 4);
                row[8..16].copy_from_slice(&file.to_le_bytes());
                check(row);
            }
            for high_identifier in [16, 32] {
                let mut row = identified_record(3, 100, USN_REASON_FILE_CREATE, 4);
                row[high_identifier] = 1;
                check(row);
            }
        }

        #[test]
        fn leaf_parent_page_caps_distinct_parents_and_preserves_cursor_checks() {
            let mut bytes = 300_i64.to_le_bytes().to_vec();
            for index in 0..MAX_LEAF_PARENTS {
                bytes.extend(identified_record(
                    2,
                    100 + index as i64,
                    USN_REASON_FILE_CREATE,
                    100 + index as u64,
                ));
            }
            bytes.extend(identified_record(2, 200, USN_REASON_FILE_DELETE, 100));
            let mut parents = Vec::new();
            assert_eq!(
                leaf_parent_page(&bytes, 100, 250, &mut (MAX_LEAF_PARENTS + 1), &mut parents),
                Some((300, true))
            );
            assert_eq!(parents.len(), MAX_LEAF_PARENTS);
            assert_eq!(
                leaf_parent_page(
                    &bytes,
                    101,
                    250,
                    &mut (MAX_LEAF_PARENTS + 1),
                    &mut Vec::new()
                ),
                None
            );
            bytes.extend(identified_record(2, 201, USN_REASON_FILE_CREATE, 999));
            assert_eq!(
                leaf_parent_page(
                    &bytes,
                    100,
                    250,
                    &mut (MAX_LEAF_PARENTS + 2),
                    &mut Vec::new()
                ),
                None
            );
        }

        #[test]
        fn stability_ignores_only_ordinary_leaf_data_within_the_window() {
            let content = USN_REASON_DATA_EXTEND | USN_REASON_DATA_TRUNCATION | USN_REASON_CLOSE;
            let check = |reason, attributes| {
                let mut page = 250_i64.to_le_bytes().to_vec();
                page.extend(record(2, 100, reason, attributes));
                page.extend(record(3, 175, USN_REASON_RENAME_NEW_NAME, 0));
                stability_page(&page, 100, 175, &mut 2)
            };
            assert_eq!(check(content, FILE_ATTRIBUTE_NORMAL.0), Some((250, true)));
            for reason in [
                0,
                USN_REASON_CLOSE,
                USN_REASON_FILE_CREATE,
                USN_REASON_FILE_DELETE,
                USN_REASON_RENAME_OLD_NAME,
                USN_REASON_RENAME_NEW_NAME,
                USN_REASON_BASIC_INFO_CHANGE,
                USN_REASON_HARD_LINK_CHANGE,
                USN_REASON_REPARSE_POINT_CHANGE,
                USN_REASON_SECURITY_CHANGE,
                1 << 30,
            ] {
                let reason = if reason == 0 || reason == USN_REASON_CLOSE {
                    reason
                } else {
                    content | reason
                };
                assert_eq!(check(reason, 0), Some((250, false)));
            }
            assert_eq!(check(content, DIRECTORY), Some((250, false)));
            assert_eq!(
                check(content, FILE_ATTRIBUTE_REPARSE_POINT.0),
                Some((250, false))
            );
        }

        #[test]
        fn stability_page_rejects_malformed_or_uncovered_ranges() {
            let mut page = 300_i64.to_le_bytes().to_vec();
            page.extend(record(2, 100, USN_REASON_DATA_OVERWRITE, 0));
            page.extend(record(3, 180, USN_REASON_DATA_EXTEND, 0));
            assert_eq!(stability_page(&page, 100, 240, &mut 2), Some((300, true)));
            assert_eq!(stability_page(&page, 100, 240, &mut 1), None);
            assert_eq!(stability_page(&page, 101, 240, &mut 2), None);
            assert_eq!(stability_page(&page[..8], 100, 240, &mut 2), None);
            assert_eq!(
                stability_page(&page[..page.len() - 1], 100, 240, &mut 2),
                None
            );
            page[..8].copy_from_slice(&180_i64.to_le_bytes());
            assert_eq!(stability_page(&page, 100, 240, &mut 2), None);
            page[..8].copy_from_slice(&300_i64.to_le_bytes());
            page[12..14].copy_from_slice(&4_u16.to_le_bytes());
            assert_eq!(stability_page(&page, 100, 240, &mut 2), None);
            page[12..14].copy_from_slice(&2_u16.to_le_bytes());
            page[64..66].copy_from_slice(&8_u16.to_le_bytes());
            page[66..68].copy_from_slice(&60_u16.to_le_bytes());
            assert_eq!(stability_page(&page, 100, 240, &mut 2), None);
        }

        #[test]
        fn stability_window_requires_retention_and_same_journal() {
            let at = |offset| Position { id: 7, offset };
            assert!(covers_window(at(100), at(120), (at(140), 100)));
            assert!(covers_window(at(100), at(100), (at(100), 100)));
            assert!(!covers_window(at(100), at(120), (at(140), 101)));
            assert!(!covers_window(at(100), at(120), (at(119), 100)));
            assert!(!covers_window(at(120), at(100), (at(140), 100)));
            assert!(!covers_window(
                at(100),
                at(120),
                (Position { id: 8, offset: 140 }, 100)
            ));
            assert_eq!(
                name_stability(Path::new("invalid"), at(120), at(100), || false),
                NameStability::Unavailable
            );
        }

        #[test]
        #[ignore = "requires an active USN journal on the Windows temporary volume"]
        fn stability_detects_a_live_ntfs_file_creation() {
            let root = std::env::temp_dir();
            let name = format!(
                "altove-journal-stability-{}-{}.tmp",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let path = root.join(name);
            let before = position(&root).expect("capture the temporary volume's journal");
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .expect("create the journal fixture");
            let identity = crate::search::local_directory::file_id(&path);
            let observed =
                position(&root).map(|after| name_stability(&root, before, after, || false));
            let records = read(&root, before, || false);
            std::fs::remove_file(&path).expect("remove the journal fixture");

            let identity = identity.expect("read the fixture's NTFS file ID");
            assert_eq!(observed, Some(NameStability::Changed));
            assert!(
                records
                    .expect("read the retained journal window")
                    .iter()
                    .any(|record| record.file == identity)
            );
        }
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

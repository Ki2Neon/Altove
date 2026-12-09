//! Packed NTFS directory links. Resolving a path here says nothing about the
//! permissions, visibility, or current identity of the directory on disk.

use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};

use smallvec::SmallVec;
#[cfg(any(test, feature = "search-perf"))]
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

#[cfg(feature = "search-perf")]
use super::layout::LayoutName;

const MAX_PATH_UNITS: usize = 32_767;

#[cfg(any(test, feature = "search-perf"))]
pub(super) struct Builder {
    graph: DirectoryGraph,
    limit: usize,
}

#[cfg(any(test, feature = "search-perf"))]
impl Builder {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            graph: DirectoryGraph::default(),
            limit,
        }
    }

    #[cfg(feature = "search-perf")]
    pub(super) fn push(&mut self, record: &LayoutName<'_>) -> bool {
        self.push_parts(
            record.file_ref,
            record.parent_ref,
            record.attributes,
            record.name_bytes(),
        )
    }

    fn push_parts(&mut self, file: u64, parent: u64, attributes: u32, name: &[u8]) -> bool {
        if attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 || file == 0 {
            return true;
        }
        if name.is_empty() || !name.len().is_multiple_of(2) {
            return false;
        }
        let start = self.graph.names.len();
        let Some(end) = start
            .checked_add(name.len())
            .and_then(|size| u32::try_from(size).ok())
        else {
            return false;
        };
        if !self.reserve(self.graph.links.len() + 1, end as usize) {
            return false;
        }
        self.graph.names.extend_from_slice(name);
        self.graph.links.push(Link {
            file,
            // Keep malformed component entries ambiguous. The caller supplies
            // the volume root ID, whose record need not contain a usable name.
            parent: if normal_component(name) { parent } else { 0 },
            start: start as u32,
            end,
        });
        true
    }

    fn reserve(&mut self, rows: usize, names: usize) -> bool {
        let link_capacity = self.graph.links.capacity();
        let name_capacity = self.graph.names.capacity();
        if rows <= link_capacity && names <= name_capacity {
            return true;
        }
        let minimum_rows = rows.max(link_capacity);
        let minimum_names = names.max(name_capacity);
        let extra_rows = growth(rows, link_capacity, 256);
        let extra_names = growth(names, name_capacity, 4_096).min(u32::MAX as usize);
        let (rows, names) = if allocation_size(extra_rows, extra_names) <= self.limit {
            (extra_rows, extra_names)
        } else if allocation_size(minimum_rows, minimum_names) <= self.limit {
            (minimum_rows, minimum_names)
        } else {
            return false;
        };
        reserve_to(&mut self.graph.links, rows) && reserve_to(&mut self.graph.names, names)
    }

    /// The caller may use unknown ancestry as a fallback, and must reach EOF
    /// before treating the links as an inventory of the volume.
    pub(super) fn finish(mut self) -> DirectoryGraph {
        let names = &self.graph.names;
        self.graph.links.sort_unstable_by_key(|link| link.file);
        self.graph.links.dedup_by(|later, earlier| {
            if later.file != earlier.file {
                return false;
            }
            if later.parent != earlier.parent || later.name(names) != earlier.name(names) {
                earlier.parent = 0;
            }
            true
        });
        self.graph
    }
}

#[cfg(any(test, feature = "search-perf"))]
#[derive(Default)]
pub(super) struct DirectoryGraph {
    links: Vec<Link>,
    names: Vec<u8>,
}

#[cfg(any(test, feature = "search-perf"))]
#[derive(Clone, Copy)]
struct Link {
    file: u64,
    parent: u64,
    start: u32,
    end: u32,
}

#[cfg(any(test, feature = "search-perf"))]
impl Link {
    fn name<'a>(&self, names: &'a [u8]) -> &'a [u8] {
        &names[self.start as usize..self.end as usize]
    }
}

#[cfg(any(test, feature = "search-perf"))]
impl DirectoryGraph {
    #[cfg(feature = "search-perf")]
    pub(super) fn len(&self) -> usize {
        self.links.len()
    }

    #[cfg(feature = "search-perf")]
    pub(super) fn memory(&self) -> usize {
        allocation_size(self.links.capacity(), self.names.capacity())
    }

    pub(super) fn directory_path(&self, parent: u64, volume_root: u64) -> Option<PathBuf> {
        directory_path(parent, volume_root, |current| {
            let link = self.link(current)?;
            Some((link.parent, link.name(&self.names)))
        })
    }

    fn link(&self, id: u64) -> Option<&Link> {
        let index = self
            .links
            .binary_search_by_key(&id, |link| link.file)
            .ok()?;
        let link = &self.links[index];
        (link.parent != 0).then_some(link)
    }
}

/// Resolve through a sorted directory index, borrowing names from its arena.
/// `find` must reject non-directory IDs and multiple distinct links.
pub(super) fn directory_path<'a>(
    parent: u64,
    volume_root: u64,
    mut find: impl FnMut(u64) -> Option<(u64, &'a [u8])>,
) -> Option<PathBuf> {
    if parent == 0 || volume_root == 0 {
        return None;
    }
    let mut components = SmallVec::<[&[u8]; 16]>::new();
    let mut units = 0;
    let mut current = parent;
    let mut slower = parent;
    while current != volume_root {
        let (next, name) = find(current)?;
        if next == 0 || !normal_component(name) {
            return None;
        }
        units += name.len() / 2 + usize::from(!components.is_empty());
        if units > MAX_PATH_UNITS {
            return None;
        }
        components.push(name);
        current = next;
        // Each directory has one known parent. Advancing this pointer
        // every second hop detects cycles without allocating a set of IDs.
        if components.len().is_multiple_of(2) {
            slower = find(slower)?.0;
        }
        if current == slower {
            return None;
        }
    }

    let mut wide = Vec::with_capacity(units);
    for name in components.into_iter().rev() {
        if !wide.is_empty() {
            wide.push(u16::from(b'\\'));
        }
        wide.extend(
            name.chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
        );
    }
    Some(PathBuf::from(OsString::from_wide(&wide)))
}

fn normal_component(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len().is_multiple_of(2)
        && !matches!(bytes, [46, 0] | [46, 0, 46, 0])
        && bytes.chunks_exact(2).all(|unit| {
            let unit = u16::from_le_bytes([unit[0], unit[1]]);
            !matches!(unit, 0 | 47 | 58 | 92)
        })
}

#[cfg(any(test, feature = "search-perf"))]
fn allocation_size(rows: usize, names: usize) -> usize {
    rows.saturating_mul(size_of::<Link>()).saturating_add(names)
}

#[cfg(any(test, feature = "search-perf"))]
fn growth(minimum: usize, capacity: usize, initial: usize) -> usize {
    if minimum > capacity {
        minimum.max(capacity.saturating_mul(2)).max(initial)
    } else {
        capacity
    }
}

#[cfg(any(test, feature = "search-perf"))]
fn reserve_to<T>(values: &mut Vec<T>, capacity: usize) -> bool {
    capacity <= values.capacity() || values.try_reserve_exact(capacity - values.len()).is_ok()
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    use super::*;

    const DIRECTORY: u32 = FILE_ATTRIBUTE_DIRECTORY.0;

    fn bytes(name: &str) -> Vec<u8> {
        name.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn push(builder: &mut Builder, file: u64, parent: u64, name: &str) {
        assert!(builder.push_parts(file, parent, DIRECTORY, &bytes(name)));
    }

    #[test]
    fn resolves_out_of_order_and_preserves_utf16_and_reparse_directories() {
        let mut builder = Builder::new(4_096);
        let unpaired_surrogate = 0xd800_u16.to_le_bytes();
        assert!(builder.push_parts(
            7,
            6,
            DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT.0,
            &unpaired_surrogate
        ));
        push(&mut builder, 6, 5, "日本語");
        push(&mut builder, 5, 5, ".");
        let graph = builder.finish();
        assert_eq!(graph.directory_path(5, 5), Some(PathBuf::new()));
        assert_eq!(graph.directory_path(6, 5), Some(PathBuf::from("日本語")));
        assert_eq!(
            graph
                .directory_path(7, 5)
                .unwrap()
                .as_os_str()
                .encode_wide()
                .collect::<Vec<_>>(),
            "日本語\\"
                .encode_utf16()
                .chain([0xd800])
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            graph
                .directory_path(7, 6)
                .unwrap()
                .as_os_str()
                .encode_wide()
                .collect::<Vec<_>>(),
            [0xd800]
        );
        assert!(graph.directory_path(0, 0).is_none());
    }

    #[test]
    fn refuses_ambiguous_links_cycles_missing_parents_and_invalid_components() {
        let mut builder = Builder::new(4_096);
        push(&mut builder, 6, 5, "same");
        push(&mut builder, 6, 5, "same");
        push(&mut builder, 7, 6, "child");
        push(&mut builder, 7, 5, "other-link");
        push(&mut builder, 8, 7, "under-ambiguous");
        push(&mut builder, 9, 9, "self-cycle");
        push(&mut builder, 10, 11, "cycle-a");
        push(&mut builder, 11, 10, "cycle-b");
        push(&mut builder, 12, 13, "non-directory-parent");
        assert!(builder.push_parts(13, 5, 0, &bytes("file.txt")));
        push(&mut builder, 14, 5, "a\\b");
        push(&mut builder, 15, 5, "..");
        let graph = builder.finish();
        assert_eq!(graph.directory_path(6, 5), Some(PathBuf::from("same")));
        for id in 7..=16 {
            assert!(graph.directory_path(id, 5).is_none(), "id {id}");
        }
    }

    #[test]
    fn building_checks_exact_memory_and_record_boundaries() {
        let name = bytes("a");
        let needed = size_of::<Link>() + name.len();
        let mut too_small = Builder::new(needed - 1);
        assert!(!too_small.push_parts(6, 5, DIRECTORY, &name));
        assert!(too_small.finish().directory_path(6, 5).is_none());

        let mut exact = Builder::new(needed);
        assert!(!exact.push_parts(6, 5, DIRECTORY, &name[..1]));
        assert!(exact.push_parts(6, 5, DIRECTORY, &name));
        assert!(!exact.push_parts(7, 5, DIRECTORY, &name));
        let graph = exact.finish();
        assert_eq!(graph.directory_path(6, 5), Some(PathBuf::from("a")));
        assert!(graph.directory_path(7, 5).is_none());
        assert_eq!(
            allocation_size(graph.links.capacity(), graph.names.capacity()),
            needed
        );
    }

    #[test]
    fn stitched_path_checks_separator_inclusive_windows_limit() {
        let mut builder = Builder::new(128 * 1_024);
        let long = "x".repeat(255);
        for id in 2..=129 {
            push(&mut builder, id, id - 1, &long);
        }
        push(&mut builder, 130, 129, "y");
        let graph = builder.finish();
        assert_eq!(
            graph
                .directory_path(129, 1)
                .unwrap()
                .as_os_str()
                .encode_wide()
                .count(),
            MAX_PATH_UNITS
        );
        assert!(graph.directory_path(130, 1).is_none());
    }
}

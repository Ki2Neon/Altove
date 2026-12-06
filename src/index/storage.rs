use std::{
    collections::{BTreeMap, HashSet},
    error::Error as StdError,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use redb::{
    Database, DatabaseError, ReadableDatabase, ReadableTable, StorageError, TableDefinition,
    TableError,
};

use super::{Changes, EntryKind, Record, Root, Snapshot};

pub(super) type Error = Box<dyn StdError>;
type Loaded = (Store, BTreeMap<u64, Root>, Option<String>);

const ROOTS: TableDefinition<u64, &[u8]> = TableDefinition::new("roots");
const REVISIONS: TableDefinition<u64, u64> = TableDefinition::new("revisions");
const ROWS: TableDefinition<(u64, u64), &[u8]> = TableDefinition::new("entries");
const CACHE_SIZE: usize = 32 * 1024 * 1024;

pub(super) struct Store {
    database: Database,
}

impl Store {
    pub(super) fn open_in(directory: &Path) -> Result<Loaded, Error> {
        fs::create_dir_all(directory)?;
        let path = directory.join("index-v1.redb");
        match Self::open(&path) {
            Ok((store, roots)) => Ok((store, roots, None)),
            Err(error) if is_corrupt(&*error) => {
                let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
                let backup = directory.join(format!("index-v1.damaged-{stamp}.redb"));
                fs::rename(&path, &backup)?;
                let (store, roots) = Self::open(&path)?;
                Ok((
                    store,
                    roots,
                    Some(format!(
                        "The damaged index was saved to {}. Select folders to rebuild it.",
                        backup.display()
                    )),
                ))
            }
            Err(error) => Err(error),
        }
    }

    fn open(path: &Path) -> Result<(Self, BTreeMap<u64, Root>), Error> {
        let database = Database::builder()
            .set_cache_size(CACHE_SIZE)
            .set_check_integrity_on_open(true)
            .create(path)?;
        let store = Self { database };
        let txn = store.database.begin_write()?;
        txn.open_table(ROOTS)?;
        txn.open_table(REVISIONS)?;
        txn.open_table(ROWS)?;
        txn.commit()?;
        let roots = store.load()?;
        Ok((store, roots))
    }

    fn load(&self) -> Result<BTreeMap<u64, Root>, Error> {
        let txn = self.database.begin_read()?;
        let roots = txn.open_table(ROOTS)?;
        let revisions = txn.open_table(REVISIONS)?;
        let rows = txn.open_table(ROWS)?;
        let mut loaded = BTreeMap::new();
        let mut unique_paths = HashSet::new();
        for root in roots.iter()? {
            let (id, path) = root?;
            let id = id.value();
            let path = PathBuf::from(decode_os(path.value())?);
            if id == 0
                || id == u64::MAX
                || !path.is_absolute()
                || !unique_paths.insert(path.clone())
            {
                return Err(invalid("Invalid index root").into());
            }
            let mut snapshot = Snapshot::empty(path.clone());
            for row in rows.range((id, 0)..=(id, u64::MAX))? {
                let (key, value) = row?;
                let (_, row_id) = key.value();
                let record = decode_record(value.value())?;
                if row_id == 0 || row_id == u64::MAX || record.parent == row_id {
                    return Err(invalid("Invalid index row identifier").into());
                }
                snapshot.insert(row_id, record);
            }
            if snapshot.records().any(|(_, record)| {
                record.parent != 0
                    && snapshot
                        .record(record.parent)
                        .is_none_or(|parent| parent.kind != EntryKind::Directory)
            }) {
                return Err(invalid("Invalid index parent").into());
            }
            let revision = revisions.get(id)?.map_or(0, |revision| revision.value());
            loaded.insert(id, Root::new(path, revision, Arc::new(snapshot)));
        }
        Ok(loaded)
    }

    pub(super) fn add(&self, id: u64, root: &Path) -> Result<(), Error> {
        let txn = self.database.begin_write()?;
        txn.open_table(ROOTS)?
            .insert(id, &*encode_os(root.as_os_str()))?;
        txn.open_table(REVISIONS)?.insert(id, 0)?;
        txn.commit()?;
        Ok(())
    }

    pub(super) fn remove(&self, id: u64) -> Result<(), Error> {
        let txn = self.database.begin_write()?;
        txn.open_table(ROWS)?
            .retain_in((id, 0)..=(id, u64::MAX), |_, _| false)?;
        txn.open_table(ROOTS)?.remove(id)?;
        txn.open_table(REVISIONS)?.remove(id)?;
        txn.commit()?;
        Ok(())
    }

    pub(super) fn apply(&self, root: u64, revision: u64, changes: &Changes) -> Result<(), Error> {
        let txn = self.database.begin_write()?;
        {
            let mut rows = txn.open_table(ROWS)?;
            for id in &changes.deletes {
                rows.remove((root, *id))?;
            }
            let mut data = Vec::new();
            for id in &changes.upserts {
                let record = changes
                    .snapshot
                    .record(*id)
                    .ok_or_else(|| invalid("Missing upsert"))?;
                encode_record(record, &mut data);
                rows.insert((root, *id), data.as_slice())?;
            }
        }
        txn.open_table(REVISIONS)?.insert(root, revision)?;
        txn.commit()?;
        Ok(())
    }
}

fn is_corrupt(error: &(dyn StdError + 'static)) -> bool {
    matches!(
        error.downcast_ref::<DatabaseError>(),
        Some(
            DatabaseError::Storage(StorageError::Corrupted(_)) | DatabaseError::UpgradeRequired(_)
        )
    ) || matches!(
        error.downcast_ref::<TableError>(),
        Some(
            TableError::TableTypeMismatch(_)
                | TableError::TableIsMultimap(_)
                | TableError::TypeDefinitionChanged(_)
        )
    ) || matches!(
        error.downcast_ref::<io::Error>(),
        Some(error) if error.kind() == io::ErrorKind::InvalidData
    )
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn encode_record(record: &Record, data: &mut Vec<u8>) {
    data.clear();
    data.extend_from_slice(&record.parent.to_le_bytes());
    data.push(match record.kind {
        EntryKind::Directory => 0,
        EntryKind::File => 1,
        EntryKind::Other => 2,
    });
    append_os(&record.name, data);
}

fn decode_record(data: &[u8]) -> Result<Record, io::Error> {
    let Some((parent, rest)) = data.split_first_chunk::<8>() else {
        return Err(invalid("Truncated index row"));
    };
    let Some((&kind, name)) = rest.split_first() else {
        return Err(invalid("Missing index entry kind"));
    };
    let kind = match kind {
        0 => EntryKind::Directory,
        1 => EntryKind::File,
        2 => EntryKind::Other,
        _ => return Err(invalid("Invalid index entry kind")),
    };
    let name = decode_os(name)?;
    let mut components = Path::new(&name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Err(invalid("Invalid index entry name"));
    }
    Ok(Record::new(u64::from_le_bytes(*parent), name, kind))
}

fn encode_os(name: &OsStr) -> Vec<u8> {
    let mut data = Vec::new();
    append_os(name, &mut data);
    data
}

#[cfg(windows)]
fn append_os(name: &OsStr, data: &mut Vec<u8>) {
    use std::os::windows::ffi::OsStrExt;

    data.extend(name.encode_wide().flat_map(u16::to_le_bytes));
}

#[cfg(windows)]
fn decode_os(data: &[u8]) -> Result<OsString, io::Error> {
    use std::os::windows::ffi::OsStringExt;

    let (units, remaining) = data.as_chunks::<2>();
    if !remaining.is_empty() {
        return Err(invalid("Truncated UTF-16 path"));
    }
    let wide: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
    if wide.contains(&0) {
        return Err(invalid("Null character in index path"));
    }
    Ok(OsString::from_wide(&wide))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::{Fixture, walk};

    #[test]
    fn reopen_uses_committed_rows_and_reconciles_offline_changes() -> Result<(), Error> {
        let fixture = Fixture::new()?;
        let root = fixture.path().join("root");
        fs::create_dir(&root)?;
        fs::write(root.join("元.txt"), b"old")?;
        let database = fixture.path().join("test.redb");
        {
            let (store, _) = Store::open(&database)?;
            store.add(1, &root)?;
            let original = walk(Arc::new(Snapshot::empty(root.clone())));
            store.apply(1, 1, &original)?;
            let aborted = store.database.begin_write()?;
            aborted.open_table(REVISIONS)?.insert(1, 99)?;
            aborted.abort()?;
        }
        fs::remove_file(root.join("元.txt"))?;
        fs::write(root.join("新.txt"), b"new")?;
        let (store, roots) = Store::open(&database)?;
        let saved = &roots[&1];
        assert_eq!(saved.revision, 1);
        assert!(saved.view.snapshot.is_empty());
        assert!(
            saved
                .baseline
                .candidates()
                .any(|(_, name)| name == "元.txt")
        );
        let changes = walk(saved.baseline.clone());
        assert_eq!(changes.snapshot.len(), 1);
        assert!(
            changes
                .snapshot
                .candidates()
                .any(|(_, name)| name == "新.txt")
        );
        store.apply(1, 2, &changes)?;
        assert_eq!(store.load()?[&1].revision, 2);
        store.remove(1)?;
        assert!(store.load()?.is_empty());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn path_encoding_preserves_unpaired_utf16() -> Result<(), Error> {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let wide = [0x3042, 0xd800, 0x0062];
        let name = OsString::from_wide(&wide);
        let restored = decode_os(&encode_os(&name))?;
        assert_eq!(restored.encode_wide().collect::<Vec<_>>(), wide);
        Ok(())
    }
}

#[cfg(not(windows))]
fn append_os(name: &OsStr, data: &mut Vec<u8>) {
    data.extend_from_slice(name.as_encoded_bytes());
}

#[cfg(not(windows))]
fn decode_os(data: &[u8]) -> Result<OsString, io::Error> {
    std::str::from_utf8(data)
        .map(OsString::from)
        .map_err(|_| invalid("Invalid path encoding"))
}

//! Immutable generations of name-free MFT postings.
//!
//! The caller owns and validates the protected directory and volume identity.
//! This module verifies storage integrity, not live journal continuity or ACLs.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use windows::{
    Win32::{
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            MOVEFILE_WRITE_THROUGH, MoveFileExW,
        },
        System::Com::CoCreateGuid,
    },
    core::PCWSTR,
};

use super::postings::{self as posting, BlockMeta, EncodedBlock, PostingRead};

const HEADER_MAGIC: &[u8; 8] = b"ATPOST01";
const DELTA_MAGIC: &[u8; 8] = b"ATPDEL01";
const FOOTER_MAGIC: &[u8; 8] = b"ATPFTR01";
const HEADER_BYTES: usize = 26;
const DELTA_HEADER_BYTES: usize = 24;
const PACKED_RECORD_BYTES: usize = 6;
const DIRECTORY_ROW_BYTES: usize = 31;
const FOOTER_BYTES: usize = 44;
const MANIFEST_BYTES: usize = 40;
const MAX_SCOPE_BYTES: usize = 256;
const MAX_STAMP_BYTES: usize = 512;
const FILE_PREFIX: &str = "mft-postings-";
const FILE_SUFFIX: &str = ".idx";
const TEMP_SUFFIX: &str = ".part";
const RUN_SUFFIX: &str = ".run";
const IO_BUFFER_BYTES: usize = 64 * 1024;
const DB_CACHE_BYTES: usize = 1024 * 1024;
const MANIFESTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("mft_postings_v1");
const DELTAS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("mft_posting_deltas_v1");

pub(super) struct Store {
    directory: PathBuf,
    quota: u64,
    database: Database,
    writer: Mutex<()>,
    publication: Mutex<()>,
}

impl Store {
    /// The directory must already be secured against untrusted writes,
    /// including replacement of its ancestors, for the lifetime of the store.
    pub(super) fn open(directory: &Path, quota: u64) -> io::Result<Self> {
        if quota == 0 {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir() || is_reparse(&metadata) {
            return Err(invalid());
        }
        let manifest = directory.join("mft-postings.redb");
        match fs::symlink_metadata(&manifest) {
            Ok(metadata) if !metadata.is_file() || is_reparse(&metadata) => return Err(invalid()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut builder = Database::builder();
        builder.set_cache_size(DB_CACHE_BYTES);
        let database = builder.create(manifest).map_err(other)?;
        // Create the table before the read-only paths start using it.
        let transaction = database.begin_write().map_err(other)?;
        transaction.open_table(MANIFESTS).map_err(other)?;
        transaction.open_table(DELTAS).map_err(other)?;
        transaction.commit().map_err(other)?;
        let store = Self {
            directory: directory.to_owned(),
            quota,
            database,
            writer: Mutex::new(()),
            publication: Mutex::new(()),
        };
        store.collect_orphans()?;
        Ok(store)
    }

    pub(super) fn begin(&self, scope: &[u8], directory_budget: usize) -> io::Result<Writer<'_>> {
        let lease = self.writer_lease()?;
        self.begin_segment(scope, directory_budget, lease, None)
    }

    pub(super) fn clear(&self) -> io::Result<()> {
        let _writer = self.writer_lease()?;
        {
            let _publish = self.publication.lock().map_err(other)?;
            let transaction = self.database.begin_write().map_err(other)?;
            transaction.delete_table(MANIFESTS).map_err(other)?;
            transaction.delete_table(DELTAS).map_err(other)?;
            transaction.open_table(MANIFESTS).map_err(other)?;
            transaction.open_table(DELTAS).map_err(other)?;
            transaction.commit().map_err(other)?;
        }
        self.collect_orphans()
    }

    /// Replaces the cumulative sparse overlay for a base, whose identity and
    /// latest committed head the caller observed before applying changes.
    pub(super) fn begin_delta(
        &self,
        scope: &[u8],
        base_id: u128,
        expected_head: u128,
        masked_records: &[u64],
        directory_budget: usize,
    ) -> io::Result<Writer<'_>> {
        check_scope(scope)?;
        let lease = self.writer_lease()?;
        let head = self.delta_head(scope, base_id)?;
        if expected_head != head.id {
            return Err(changed());
        }
        let link = DeltaLink::new(base_id, masked_records)?;
        let pending = PendingDelta {
            link,
            records: masked_records,
            journal_id: head.journal_id,
            next_usn: head.next_usn,
        };
        self.begin_segment(scope, directory_budget, lease, Some(pending))
    }

    fn writer_lease(&self) -> io::Result<MutexGuard<'_, ()>> {
        self.writer
            .try_lock()
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))
    }

    fn delta_head(&self, scope: &[u8], base_id: u128) -> io::Result<Manifest> {
        let transaction = self.database.begin_read().map_err(other)?;
        let bases = transaction.open_table(MANIFESTS).map_err(other)?;
        let base = bases.get(scope).map_err(other)?.ok_or_else(changed)?;
        let base = Manifest::parse(base.value())?;
        if base.id != base_id {
            return Err(changed());
        }
        let deltas = transaction.open_table(DELTAS).map_err(other)?;
        match deltas.get(scope).map_err(other)? {
            Some(value) => {
                let (link, head) = DeltaLink::parse_manifest(value.value())?;
                if link.base_id != base.id || !head.follows(&base) {
                    return Err(invalid());
                }
                Ok(head)
            }
            None => Ok(base),
        }
    }

    fn begin_segment<'a>(
        &'a self,
        scope: &[u8],
        budget: usize,
        lease: MutexGuard<'a, ()>,
        delta: Option<PendingDelta<'_>>,
    ) -> io::Result<Writer<'a>> {
        check_scope(scope)?;
        let directory = BlockDirectory::new(budget)?;
        self.collect_orphans()?;
        let available = self
            .quota
            .checked_sub(self.sidecar_bytes()?)
            .ok_or_else(full)?;
        let written = payload_start(scope, delta.as_ref().map(|delta| delta.link));
        if written + FOOTER_BYTES as u64 > available {
            return Err(full());
        }
        // CoCreateGuid produces an independent file name for each immutable generation.
        let id = unsafe { CoCreateGuid() }.map_err(other)?.to_u128();
        let temporary = self.directory.join(file_name(id, TEMP_SUFFIX));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        let mut writer = Writer {
            store: self,
            _lease: lease,
            file: Some(BufWriter::with_capacity(IO_BUFFER_BYTES, file)),
            temporary,
            generation: id,
            scope: scope.to_vec(),
            directory,
            available,
            written,
            failed: false,
            delta_checkpoint: delta
                .as_ref()
                .map(|delta| (delta.link, delta.journal_id, delta.next_usn)),
        };
        writer.file().write_all(if delta.is_some() {
            DELTA_MAGIC
        } else {
            HEADER_MAGIC
        })?;
        writer.file().write_all(&id.to_le_bytes())?;
        writer
            .file()
            .write_all(&(scope.len() as u16).to_le_bytes())?;
        writer.file().write_all(scope)?;
        if let Some(delta) = delta {
            writer.file().write_all(&delta.link.encode())?;
            for &record in delta.records {
                writer
                    .file()
                    .write_all(&record.to_le_bytes()[..PACKED_RECORD_BYTES])?;
            }
        }
        Ok(writer)
    }

    pub(super) fn open_generation(
        &self,
        scope: &[u8],
        directory_budget: usize,
    ) -> io::Result<Option<Generation>> {
        check_scope(scope)?;
        let (manifest, file) = {
            let _publication = self.publication.lock().map_err(other)?;
            let transaction = self.database.begin_read().map_err(other)?;
            let table = transaction.open_table(MANIFESTS).map_err(other)?;
            let Some(value) = table.get(scope).map_err(other)? else {
                return Ok(None);
            };
            let manifest = Manifest::parse(value.value())?;
            if manifest.bytes > self.quota {
                return Ok(None);
            }
            let file = self.lease_segment(manifest.id)?;
            (manifest, file)
        };
        let (segment, _) = Generation::read(scope, manifest, file, directory_budget, None)?;
        Ok(Some(segment))
    }

    pub(super) fn open_delta(
        &self,
        scope: &[u8],
        base_id: u128,
        budget: usize,
    ) -> io::Result<Option<DeltaGeneration>> {
        check_scope(scope)?;
        let (manifest, file, link) = {
            let _publication = self.publication.lock().map_err(other)?;
            let transaction = self.database.begin_read().map_err(other)?;
            let bases = transaction.open_table(MANIFESTS).map_err(other)?;
            let base = bases.get(scope).map_err(other)?.ok_or_else(changed)?;
            let base = Manifest::parse(base.value())?;
            if base.id != base_id {
                return Err(changed());
            }
            let deltas = transaction.open_table(DELTAS).map_err(other)?;
            let Some(value) = deltas.get(scope).map_err(other)? else {
                return Ok(None);
            };
            let (link, manifest) = DeltaLink::parse_manifest(value.value())?;
            if link.base_id != base_id || !manifest.follows(&base) || manifest.bytes > self.quota {
                return Err(invalid());
            }
            let file = self.lease_segment(manifest.id)?;
            (manifest, file, link)
        };
        let (segment, masked_records) =
            Generation::read(scope, manifest, file, budget, Some(link))?;
        Ok(Some(DeltaGeneration {
            segment,
            masked_records,
        }))
    }

    fn lease_segment(&self, id: u128) -> io::Result<File> {
        // A reader's handle is its lease. Windows prevents cleanup from
        // unlinking its generation until the last reader closes the file.
        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(self.directory.join(file_name(id, FILE_SUFFIX)))
    }

    fn sidecar_bytes(&self) -> io::Result<u64> {
        let mut occupied = 0_u64;
        for entry in self.directory.read_dir()? {
            let entry = entry?;
            if named_generation(&entry.file_name()).is_some() {
                let metadata = entry.metadata()?;
                if !metadata.is_file() || is_reparse(&metadata) {
                    return Err(invalid());
                }
                occupied = occupied.checked_add(metadata.len()).ok_or_else(full)?;
            }
        }
        Ok(occupied)
    }

    fn collect_orphans(&self) -> io::Result<()> {
        // Startup holds the database's process lock. During use either this
        // store's writer or initialization owns the only unpublished file.
        let mut active = HashSet::new();
        let transaction = self.database.begin_read().map_err(other)?;
        for (definition, is_delta) in [(MANIFESTS, false), (DELTAS, true)] {
            let table = transaction.open_table(definition).map_err(other)?;
            for entry in table.iter().map_err(other)? {
                let (key, value) = entry.map_err(other)?;
                check_scope(key.value())?;
                let manifest = if is_delta {
                    DeltaLink::parse_manifest(value.value())?.1
                } else {
                    Manifest::parse(value.value())?
                };
                active.insert(manifest.id);
            }
        }
        drop(transaction);
        for entry in self.directory.read_dir()? {
            let entry = entry?;
            let Some((id, temporary)) = named_generation(&entry.file_name()) else {
                continue;
            };
            if !temporary && active.contains(&id) {
                continue;
            }
            let metadata = entry.metadata()?;
            if !metadata.is_file() || is_reparse(&metadata) {
                return Err(invalid());
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || matches!(error.raw_os_error(), Some(5 | 32)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

pub(super) struct Writer<'a> {
    store: &'a Store,
    _lease: MutexGuard<'a, ()>,
    file: Option<BufWriter<File>>,
    temporary: PathBuf,
    generation: u128,
    scope: Vec<u8>,
    directory: BlockDirectory,
    available: u64,
    written: u64,
    failed: bool,
    delta_checkpoint: Option<(DeltaLink, u64, i64)>,
}

impl Writer<'_> {
    /// Space available for subsequent blocks, including their directory rows,
    /// and any temporary sort runs owned by this writer's caller.
    pub(super) fn remaining_bytes(&self) -> u64 {
        match complete_bytes(self.written, self.directory.metas.len()) {
            Ok(committed) => self.available.saturating_sub(committed),
            Err(_) => 0,
        }
    }

    pub(super) fn append(&mut self, bucket: u8, block: &EncodedBlock) -> io::Result<()> {
        if self.failed {
            return Err(invalid());
        }
        let result = self.append_block(bucket, block);
        self.failed = result.is_err();
        result
    }

    fn append_block(&mut self, bucket: u8, block: &EncodedBlock) -> io::Result<()> {
        let location = Location::new(self.written, block.bytes.len())?;
        let after = self
            .written
            .checked_add(u64::from(location.length))
            .ok_or_else(full)?;
        let count = self.directory.metas.len().checked_add(1).ok_or_else(full)?;
        if complete_bytes(after, count)? > self.available {
            return Err(full());
        }
        self.directory.push(bucket, block.meta, location)?;
        self.file().write_all(&block.bytes)?;
        self.written = after;
        Ok(())
    }

    pub(super) fn commit(mut self, journal_id: u64, next_usn: i64, stamp: &[u8]) -> io::Result<()> {
        if self.failed || journal_id == 0 || next_usn < 0 || stamp.len() > MAX_STAMP_BYTES {
            return Err(invalid());
        }
        let count = self.directory.metas.len();
        let bytes = complete_bytes(self.written, count)?;
        if bytes > self.available {
            return Err(full());
        }
        let manifest = Manifest {
            id: self.generation,
            bytes,
            journal_id,
            next_usn,
            stamp: stamp.to_vec(),
        };
        if let Some((_, expected_journal, min_usn)) = self.delta_checkpoint
            && (journal_id != expected_journal || next_usn < min_usn)
        {
            return Err(changed());
        }
        let mut file = self.file.take().expect("staging file is present");
        let mut checksum = crc32fast::Hasher::new();
        for (id, bucket) in self.directory.buckets.iter().enumerate() {
            for index in bucket.start..bucket.end {
                let row = directory_row(
                    id as u8,
                    self.directory.metas[index],
                    self.directory.locations[index],
                );
                checksum.update(&row);
                file.write_all(&row)?;
            }
        }
        let footer = Footer {
            offset: self.written,
            count: u32::try_from(count).map_err(other)?,
            checksum: checksum.finalize(),
            journal_id,
            next_usn,
        };
        file.write_all(&footer.encode())?;
        file.flush()?;
        file.get_ref().sync_all()?;
        drop(file);

        let path = self
            .store
            .directory
            .join(file_name(self.generation, FILE_SUFFIX));
        move_generation(&self.temporary, &path)?;
        {
            let _publication = self.store.publication.lock().map_err(other)?;
            let mut transaction = self.store.database.begin_write().map_err(other)?;
            if let Some((link, _, _)) = self.delta_checkpoint {
                transaction
                    .open_table(DELTAS)
                    .map_err(other)?
                    .insert(
                        self.scope.as_slice(),
                        link.encode_manifest(&manifest).as_slice(),
                    )
                    .map_err(other)?;
            } else {
                transaction
                    .open_table(MANIFESTS)
                    .map_err(other)?
                    .insert(self.scope.as_slice(), manifest.encode().as_slice())
                    .map_err(other)?;
                transaction
                    .open_table(DELTAS)
                    .map_err(other)?
                    .remove(self.scope.as_slice())
                    .map_err(other)?;
            }
            transaction.set_quick_repair(true);
            // A commit error can have an indeterminate outcome. Leave the
            // complete file intact until the next manifest-driven recovery.
            transaction.commit().map_err(other)?;
        }
        let _ = self.store.collect_orphans();
        Ok(())
    }

    fn file(&mut self) -> &mut BufWriter<File> {
        self.file.as_mut().expect("staging file is present")
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        if let Some(writer) = self.file.take() {
            // Discard buffered staging data when construction is canceled.
            // BufWriter::drop would otherwise attempt to flush it first.
            drop(writer.into_parts());
        }
        let _ = fs::remove_file(&self.temporary);
    }
}

pub(super) struct Generation {
    manifest: Manifest,
    directory: BlockDirectory,
    reader: Mutex<BlockReader>,
}

impl Generation {
    pub(super) fn usn(&self) -> (u64, i64) {
        (self.manifest.journal_id, self.manifest.next_usn)
    }

    pub(super) fn id(&self) -> u128 {
        self.manifest.id
    }

    pub(super) fn stamp(&self) -> &[u8] {
        &self.manifest.stamp
    }

    fn read(
        scope: &[u8],
        manifest: Manifest,
        mut file: File,
        budget: usize,
        delta: Option<DeltaLink>,
    ) -> io::Result<(Self, Vec<u64>)> {
        let metadata = file.metadata()?;
        let header_bytes = payload_start(scope, delta);
        if !metadata.is_file()
            || is_reparse(&metadata)
            || metadata.len() != manifest.bytes
            || manifest.bytes < header_bytes + FOOTER_BYTES as u64
        {
            return Err(invalid());
        }
        let mut directory = BlockDirectory::new(match delta {
            Some(link) => budget
                .checked_sub(link.memory_bytes()?)
                .ok_or_else(memory)?,
            None => budget,
        })?;
        let scope_end = HEADER_BYTES + scope.len();
        let mut header = [0; HEADER_BYTES + MAX_SCOPE_BYTES];
        file.read_exact(&mut header[..scope_end])?;
        let expected_magic = if delta.is_some() {
            DELTA_MAGIC
        } else {
            HEADER_MAGIC
        };
        if &header[..8] != expected_magic
            || u128::from_le_bytes(read_field(&header, 8)?) != manifest.id
            || usize::from(u16::from_le_bytes(read_field(&header, 24)?)) != scope.len()
            || &header[HEADER_BYTES..scope_end] != scope
        {
            return Err(invalid());
        }
        file.seek(SeekFrom::Start(manifest.bytes - FOOTER_BYTES as u64))?;
        let mut encoded = [0; FOOTER_BYTES];
        file.read_exact(&mut encoded)?;
        let footer = Footer::parse(&encoded)?;
        let count = footer.count as usize;
        if footer.offset < header_bytes
            || complete_bytes(footer.offset, count)? != manifest.bytes
            || footer.journal_id != manifest.journal_id
            || footer.next_usn != manifest.next_usn
        {
            return Err(invalid());
        }
        directory.reserve(count)?;
        // Only the mask and directory benefit from buffered linear reads.
        let mut file = BufReader::with_capacity(IO_BUFFER_BYTES, file);
        let masked_records = match delta {
            Some(link) => {
                file.seek(SeekFrom::Start(scope_end as u64))?;
                link.read_records(&mut file)?
            }
            None => Vec::new(),
        };
        file.seek(SeekFrom::Start(footer.offset))?;
        let mut checksum = crc32fast::Hasher::new();
        let mut expected_offset = header_bytes;
        for _ in 0..count {
            let mut row = [0; DIRECTORY_ROW_BYTES];
            file.read_exact(&mut row)?;
            checksum.update(&row);
            let (bucket, meta, location) = parse_directory_row(&row)?;
            if location.offset != expected_offset {
                return Err(invalid());
            }
            expected_offset = expected_offset
                .checked_add(u64::from(location.length))
                .ok_or_else(invalid)?;
            if expected_offset > footer.offset {
                return Err(invalid());
            }
            directory.push(bucket, meta, location)?;
        }
        if expected_offset != footer.offset || checksum.finalize() != footer.checksum {
            return Err(invalid());
        }
        let segment = Self {
            manifest,
            directory,
            reader: Mutex::new(BlockReader {
                file: file.into_inner(),
                position: None,
                scratch: Vec::new(),
            }),
        };
        Ok((segment, masked_records))
    }
}

pub(super) struct DeltaGeneration {
    segment: Generation,
    masked_records: Vec<u64>,
}

impl DeltaGeneration {
    pub(super) fn generation(&self) -> &Generation {
        &self.segment
    }

    pub(super) fn masked_records(&self) -> &[u64] {
        &self.masked_records
    }
}

struct PendingDelta<'a> {
    link: DeltaLink,
    records: &'a [u64],
    journal_id: u64,
    next_usn: i64,
}

#[derive(Clone, Copy)]
struct DeltaLink {
    base_id: u128,
    count: u32,
    checksum: u32,
}

impl DeltaLink {
    fn new(base_id: u128, records: &[u64]) -> io::Result<Self> {
        let count = u32::try_from(records.len()).map_err(other)?;
        if records
            .last()
            .is_some_and(|&last| last > posting::MAX_RECORD)
            || records.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(invalid());
        }
        let mut checksum = crc32fast::Hasher::new();
        for &record in records {
            checksum.update(&record.to_le_bytes()[..PACKED_RECORD_BYTES]);
        }
        Ok(Self {
            base_id,
            count,
            checksum: checksum.finalize(),
        })
    }

    fn memory_bytes(self) -> io::Result<usize> {
        (self.count as usize)
            .checked_mul(size_of::<u64>())
            .ok_or_else(memory)
    }

    fn encode(self) -> [u8; DELTA_HEADER_BYTES] {
        let mut bytes = [0; DELTA_HEADER_BYTES];
        bytes[..16].copy_from_slice(&self.base_id.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.count.to_le_bytes());
        bytes[20..].copy_from_slice(&self.checksum.to_le_bytes());
        bytes
    }

    fn encode_manifest(self, manifest: &Manifest) -> Vec<u8> {
        let mut bytes =
            Vec::with_capacity(DELTA_HEADER_BYTES + MANIFEST_BYTES + manifest.stamp.len());
        bytes.extend_from_slice(&self.encode());
        manifest.write_into(&mut bytes);
        bytes
    }

    fn parse_manifest(bytes: &[u8]) -> io::Result<(Self, Manifest)> {
        let link = Self {
            base_id: u128::from_le_bytes(read_field(bytes, 0)?),
            count: u32::from_le_bytes(read_field(bytes, 16)?),
            checksum: u32::from_le_bytes(read_field(bytes, 20)?),
        };
        Ok((link, Manifest::parse(&bytes[DELTA_HEADER_BYTES..])?))
    }

    fn read_records(self, file: &mut impl Read) -> io::Result<Vec<u64>> {
        let mut delta_header = [0; DELTA_HEADER_BYTES];
        file.read_exact(&mut delta_header)?;
        if delta_header != self.encode() {
            return Err(invalid());
        }
        let mut values = Vec::new();
        values
            .try_reserve_exact(self.count as usize)
            .map_err(other)?;
        let mut checksum = crc32fast::Hasher::new();
        for _ in 0..self.count {
            let mut packed = [0; 8];
            file.read_exact(&mut packed[..PACKED_RECORD_BYTES])?;
            checksum.update(&packed[..PACKED_RECORD_BYTES]);
            let value = u64::from_le_bytes(packed);
            if values.last().is_some_and(|&previous| previous >= value) {
                return Err(invalid());
            }
            values.push(value);
        }
        if checksum.finalize() != self.checksum {
            return Err(invalid());
        }
        Ok(values)
    }
}

struct BlockReader {
    file: File,
    position: Option<u64>,
    scratch: Vec<u8>,
}

impl PostingRead for Generation {
    fn count(&self, bucket: u8) -> u64 {
        self.directory.buckets[usize::from(bucket)].rows
    }

    fn blocks(&self, bucket: u8) -> &[BlockMeta] {
        let bucket = self.directory.buckets[usize::from(bucket)];
        &self.directory.metas[bucket.start..bucket.end]
    }

    fn decode(&self, bucket: u8, index: usize, rows: &mut Vec<u64>) -> io::Result<()> {
        let bucket = self.directory.buckets[usize::from(bucket)];
        let index = bucket
            .start
            .checked_add(index)
            .filter(|&index| index < bucket.end)
            .ok_or_else(invalid)?;
        let location = self.directory.locations[index];
        let meta = self.directory.metas[index];
        let mut reader = self.reader.lock().map_err(other)?;
        let BlockReader {
            file,
            position,
            scratch,
        } = &mut *reader;
        if scratch.capacity() == 0 {
            scratch
                .try_reserve_exact(posting::MAX_BLOCK_BYTES)
                .map_err(other)?;
        }
        scratch.resize(location.length as usize, 0);
        if position.take() != Some(location.offset) {
            file.seek(SeekFrom::Start(location.offset))?;
        }
        file.read_exact(scratch)?;
        *position = Some(location.offset + u64::from(location.length));
        posting::decode_block(scratch, meta, rows)
    }
}

#[derive(Clone, Copy, Default)]
struct Bucket {
    start: usize,
    end: usize,
    rows: u64,
}

#[derive(Clone, Copy)]
struct Location {
    offset: u64,
    length: u32,
}

impl Location {
    fn new(offset: u64, length: usize) -> io::Result<Self> {
        if length == 0 || length > posting::MAX_BLOCK_BYTES {
            return Err(invalid());
        }
        Ok(Self {
            offset,
            length: u32::try_from(length).map_err(other)?,
        })
    }
}

struct BlockDirectory {
    metas: Vec<BlockMeta>,
    locations: Vec<Location>,
    buckets: [Bucket; posting::BUCKETS],
    last: Option<u8>,
    block_limit: usize,
}

impl BlockDirectory {
    fn new(budget: usize) -> io::Result<Self> {
        let block_limit = budget
            .checked_sub(directory_fixed_bytes())
            .ok_or_else(memory)?
            / (size_of::<BlockMeta>() + size_of::<Location>());
        Ok(Self {
            metas: Vec::new(),
            locations: Vec::new(),
            buckets: [Bucket::default(); posting::BUCKETS],
            last: None,
            block_limit: block_limit.min(u32::MAX as usize),
        })
    }

    fn reserve(&mut self, count: usize) -> io::Result<()> {
        if count > self.block_limit {
            return Err(memory());
        }
        if self.metas.capacity() < count {
            self.metas
                .try_reserve_exact(count - self.metas.len())
                .map_err(other)?;
        }
        if self.locations.capacity() < count {
            self.locations
                .try_reserve_exact(count - self.locations.len())
                .map_err(other)?;
        }
        if self.metas.capacity().max(self.locations.capacity()) > self.block_limit {
            return Err(memory());
        }
        Ok(())
    }

    fn push(&mut self, id: u8, meta: BlockMeta, location: Location) -> io::Result<()> {
        if !(1..=posting::MAX_BLOCK_ROWS).contains(&usize::from(meta.count))
            || meta.first > meta.last
            || meta.last > posting::MAX_RECORD
            || u64::from(meta.count) > meta.last - meta.first + 1
            || self.last.is_some_and(|prior| prior > id)
        {
            return Err(invalid());
        }
        let index = self.metas.len();
        if self.last == Some(id) && self.metas[index - 1].last >= meta.first {
            return Err(invalid());
        }
        if index == self.block_limit {
            return Err(memory());
        }
        if index == self.metas.capacity().min(self.locations.capacity()) {
            let capacity = index.saturating_mul(2).max(64).min(self.block_limit);
            self.reserve(capacity)?;
        }
        let bucket = &mut self.buckets[usize::from(id)];
        if self.last != Some(id) {
            bucket.start = index;
        }
        bucket.end = index + 1;
        bucket.rows = bucket
            .rows
            .checked_add(u64::from(meta.count))
            .ok_or_else(invalid)?;
        self.last = Some(id);
        self.metas.push(meta);
        self.locations.push(location);
        Ok(())
    }
}

const fn directory_fixed_bytes() -> usize {
    size_of::<BlockDirectory>()
        + IO_BUFFER_BYTES
        + posting::MAX_BLOCK_BYTES
        + MAX_SCOPE_BYTES
        + MAX_STAMP_BYTES
}

struct Manifest {
    id: u128,
    bytes: u64,
    journal_id: u64,
    next_usn: i64,
    stamp: Vec<u8>,
}

impl Manifest {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(MANIFEST_BYTES + self.stamp.len());
        self.write_into(&mut bytes);
        bytes
    }

    fn write_into(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.id.to_le_bytes());
        bytes.extend_from_slice(&self.bytes.to_le_bytes());
        bytes.extend_from_slice(&self.journal_id.to_le_bytes());
        bytes.extend_from_slice(&self.next_usn.to_le_bytes());
        bytes.extend_from_slice(&self.stamp);
    }

    fn follows(&self, previous: &Self) -> bool {
        self.journal_id == previous.journal_id && self.next_usn >= previous.next_usn
    }

    fn parse(bytes: &[u8]) -> io::Result<Self> {
        if !(MANIFEST_BYTES..=MANIFEST_BYTES + MAX_STAMP_BYTES).contains(&bytes.len()) {
            return Err(invalid());
        }
        let manifest = Self {
            id: u128::from_le_bytes(read_field(bytes, 0)?),
            bytes: u64::from_le_bytes(read_field(bytes, 16)?),
            journal_id: u64::from_le_bytes(read_field(bytes, 24)?),
            next_usn: i64::from_le_bytes(read_field(bytes, 32)?),
            stamp: bytes[MANIFEST_BYTES..].to_vec(),
        };
        if manifest.journal_id == 0 || manifest.next_usn < 0 {
            return Err(invalid());
        }
        Ok(manifest)
    }
}

struct Footer {
    offset: u64,
    count: u32,
    checksum: u32,
    journal_id: u64,
    next_usn: i64,
}

impl Footer {
    fn encode(self) -> [u8; FOOTER_BYTES] {
        let mut bytes = [0; FOOTER_BYTES];
        bytes[..8].copy_from_slice(FOOTER_MAGIC);
        bytes[8..16].copy_from_slice(&self.offset.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.count.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.checksum.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.journal_id.to_le_bytes());
        bytes[32..40].copy_from_slice(&self.next_usn.to_le_bytes());
        let checksum = crc32fast::hash(&bytes[..40]);
        bytes[40..].copy_from_slice(&checksum.to_le_bytes());
        bytes
    }

    fn parse(bytes: &[u8; FOOTER_BYTES]) -> io::Result<Self> {
        if &bytes[..8] != FOOTER_MAGIC
            || crc32fast::hash(&bytes[..40]) != u32::from_le_bytes(read_field(bytes, 40)?)
        {
            return Err(invalid());
        }
        Ok(Self {
            offset: u64::from_le_bytes(read_field(bytes, 8)?),
            count: u32::from_le_bytes(read_field(bytes, 16)?),
            checksum: u32::from_le_bytes(read_field(bytes, 20)?),
            journal_id: u64::from_le_bytes(read_field(bytes, 24)?),
            next_usn: i64::from_le_bytes(read_field(bytes, 32)?),
        })
    }
}

fn directory_row(bucket: u8, meta: BlockMeta, location: Location) -> [u8; DIRECTORY_ROW_BYTES] {
    let mut row = [0; DIRECTORY_ROW_BYTES];
    row[0] = bucket;
    row[1..3].copy_from_slice(&meta.count.to_le_bytes());
    row[3..11].copy_from_slice(&meta.first.to_le_bytes());
    row[11..19].copy_from_slice(&meta.last.to_le_bytes());
    row[19..27].copy_from_slice(&location.offset.to_le_bytes());
    row[27..].copy_from_slice(&location.length.to_le_bytes());
    row
}

fn parse_directory_row(row: &[u8; DIRECTORY_ROW_BYTES]) -> io::Result<(u8, BlockMeta, Location)> {
    let meta = BlockMeta {
        count: u16::from_le_bytes(read_field(row, 1)?),
        first: u64::from_le_bytes(read_field(row, 3)?),
        last: u64::from_le_bytes(read_field(row, 11)?),
    };
    let location = Location::new(
        u64::from_le_bytes(read_field(row, 19)?),
        u32::from_le_bytes(read_field(row, 27)?) as usize,
    )?;
    Ok((row[0], meta, location))
}

fn move_generation(source: &Path, destination: &Path) -> io::Result<()> {
    let source: Vec<_> = source.as_os_str().encode_wide().chain([0]).collect();
    let destination: Vec<_> = destination.as_os_str().encode_wide().chain([0]).collect();
    // Both paths are in the same protected directory. Omit the replace and
    // copy flags. Publish only after Windows reports a successful move.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(destination.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(other)
}

fn complete_bytes(directory_offset: u64, count: usize) -> io::Result<u64> {
    let count = u32::try_from(count).map_err(other)?;
    directory_offset
        .checked_add(u64::from(count) * DIRECTORY_ROW_BYTES as u64 + FOOTER_BYTES as u64)
        .ok_or_else(full)
}

fn payload_start(scope: &[u8], delta: Option<DeltaLink>) -> u64 {
    let header = (HEADER_BYTES + scope.len()) as u64;
    match delta {
        Some(link) => {
            header + DELTA_HEADER_BYTES as u64 + u64::from(link.count) * PACKED_RECORD_BYTES as u64
        }
        None => header,
    }
}

fn file_name(id: u128, suffix: &str) -> String {
    format!("{FILE_PREFIX}{id:032x}{suffix}")
}

fn named_generation(name: &OsStr) -> Option<(u128, bool)> {
    let name = name.to_str()?.strip_prefix(FILE_PREFIX)?;
    let (id, temporary) = if let Some(id) = name.strip_suffix(FILE_SUFFIX) {
        (id, false)
    } else {
        (
            name.strip_suffix(TEMP_SUFFIX)
                .or_else(|| name.strip_suffix(RUN_SUFFIX))?,
            true,
        )
    };
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    Some((u128::from_str_radix(id, 16).ok()?, temporary))
}

fn read_field<const N: usize>(bytes: &[u8], start: usize) -> io::Result<[u8; N]> {
    bytes
        .get(start..)
        .and_then(|bytes| bytes.first_chunk())
        .copied()
        .ok_or_else(invalid)
}

fn check_scope(scope: &[u8]) -> io::Result<()> {
    if scope.is_empty() || scope.len() > MAX_SCOPE_BYTES {
        return Err(invalid());
    }
    Ok(())
}

fn is_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "MFT posting generation is inconsistent",
    )
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "MFT posting base or journal checkpoint changed",
    )
}

fn full() -> io::Error {
    io::Error::new(
        io::ErrorKind::StorageFull,
        "MFT posting generations exceed their disk quota",
    )
}

fn memory() -> io::Error {
    io::Error::new(
        io::ErrorKind::OutOfMemory,
        "MFT posting directory exceeds its memory budget",
    )
}

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCOPE: &[u8] = b"test-volume";
    const DIRECTORY_BUDGET: usize = 256 * 1024;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let id = unsafe { CoCreateGuid().unwrap() }.to_u128();
            let directory = std::env::temp_dir().join(format!("altove-mft-postings-{id:032x}"));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }

        fn open(&self, quota: u64) -> Store {
            Store::open(&self.0, quota).unwrap()
        }

        fn sidecar(&self, generation: &Generation) -> PathBuf {
            self.0.join(file_name(generation.id(), FILE_SUFFIX))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Ok(entries) = self.0.read_dir() {
                for entry in entries.flatten() {
                    let _ = fs::remove_file(entry.path());
                }
            }
            let _ = fs::remove_dir(&self.0);
        }
    }

    fn encode(values: &[u64]) -> EncodedBlock {
        EncodedBlock::encode(values).unwrap()
    }

    fn open_generation(store: &Store) -> Generation {
        store
            .open_generation(SCOPE, DIRECTORY_BUDGET)
            .unwrap()
            .unwrap()
    }

    fn decoded(generation: &Generation, bucket: u8, block: usize) -> Vec<u64> {
        let mut values = Vec::new();
        generation.decode(bucket, block, &mut values).unwrap();
        values
    }

    #[test]
    fn generation_round_trips_scope_checkpoint_and_bucket_boundaries() {
        let fixture = Fixture::new();
        let store = fixture.open(u64::MAX);
        let mut writer = store.begin(SCOPE, DIRECTORY_BUDGET).unwrap();
        writer.append(0, &encode(&[1, 5, 23])).unwrap();
        writer.append(0, &encode(&[60, 201])).unwrap();
        writer.append(255, &encode(&[posting::MAX_RECORD])).unwrap();
        let stamp = [251; MAX_STAMP_BYTES];
        writer.commit(119, 787, &stamp).unwrap();
        drop(store);

        let store = fixture.open(u64::MAX);
        let saved = open_generation(&store);
        assert_eq!(saved.usn(), (119, 787));
        assert_eq!(saved.stamp(), stamp);
        assert_eq!(saved.count(0), 5);
        assert_eq!(saved.blocks(0).len(), 2);
        assert_eq!(decoded(&saved, 0, 0), [1, 5, 23]);
        assert_eq!(decoded(&saved, 0, 1), [60, 201]);
        assert_eq!(saved.count(254), 0);
        assert!(saved.blocks(254).is_empty());
        assert_eq!(decoded(&saved, 255, 0), [posting::MAX_RECORD]);
        assert!(saved.decode(255, 1, &mut Vec::new()).is_err());
        assert!(
            store
                .open_generation(b"other-volume", DIRECTORY_BUDGET)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn abandoned_staging_and_invalid_order_keep_last_commit() {
        let fixture = Fixture::new();
        let store = fixture.open(u64::MAX);
        store
            .begin(SCOPE, DIRECTORY_BUDGET)
            .unwrap()
            .commit(19, 0, &[])
            .unwrap();
        let previous = open_generation(&store).id();
        let mut staging = store.begin(SCOPE, DIRECTORY_BUDGET).unwrap();
        staging.append(4, &encode(&[7, 13])).unwrap();
        assert_eq!(
            staging.append(4, &encode(&[13])).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(staging.commit(19, 23, &[]).is_err());
        drop(store);

        let abandoned = [TEMP_SUFFIX, RUN_SUFFIX, FILE_SUFFIX]
            .map(|suffix| fixture.0.join(file_name(u128::MAX, suffix)));
        for path in &abandoned {
            fs::write(path, b"unpublished data").unwrap();
        }
        let store = fixture.open(u64::MAX);
        let saved = open_generation(&store);
        assert!(abandoned.iter().all(|path| !path.exists()));
        assert_eq!(saved.id(), previous);
        assert_eq!(saved.usn(), (19, 0));
        assert_eq!(saved.count(4), 0);
    }

    #[test]
    fn retired_reader_holds_disk_quota_until_closed() {
        let fixture = Fixture::new();
        let block = encode(&[8]);
        let generation_bytes =
            complete_bytes((HEADER_BYTES + SCOPE.len() + block.bytes.len()) as u64, 1).unwrap();
        let store = fixture.open(generation_bytes * 2);
        let put = |next_usn| {
            let mut writer = store.begin(SCOPE, DIRECTORY_BUDGET).unwrap();
            writer.append(10, &block).unwrap();
            writer.commit(5, next_usn, &[]).unwrap();
        };
        put(101);
        let old = open_generation(&store);
        let retired = fixture.sidecar(&old);
        put(102);
        assert_eq!(open_generation(&store).usn(), (5, 102));
        assert!(retired.exists());
        assert_eq!(decoded(&old, 10, 0), [8]);
        assert_eq!(store.sidecar_bytes().unwrap(), generation_bytes * 2);
        assert_eq!(
            store.begin(SCOPE, DIRECTORY_BUDGET).err().unwrap().kind(),
            io::ErrorKind::StorageFull
        );
        drop(old);
        put(103);
        assert!(!retired.exists());
        assert_eq!(store.sidecar_bytes().unwrap(), generation_bytes);
    }

    #[test]
    fn rejected_block_leaves_no_published_generation() {
        let fixture = Fixture::new();
        let block = encode(&[4, 10]);
        let exact =
            complete_bytes((HEADER_BYTES + SCOPE.len() + block.bytes.len()) as u64, 1).unwrap();
        let store = fixture.open(exact - 1);
        let mut writer = store.begin(SCOPE, DIRECTORY_BUDGET).unwrap();
        assert_eq!(
            writer.append(0, &block).unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
        assert!(writer.commit(19, 0, &[]).is_err());
        assert!(
            store
                .open_generation(SCOPE, DIRECTORY_BUDGET)
                .unwrap()
                .is_none()
        );
        assert_eq!(store.sidecar_bytes().unwrap(), 0);
    }

    #[test]
    fn detects_corrupt_selected_block_directory_and_footer() {
        let fixture = Fixture::new();
        let store = fixture.open(u64::MAX);
        let mut writer = store.begin(SCOPE, DIRECTORY_BUDGET).unwrap();
        let encoded = encode(&[9, 11]);
        writer.append(1, &encoded).unwrap();
        writer.commit(19, 1, &[]).unwrap();
        let saved = open_generation(&store);
        let path = fixture.sidecar(&saved);
        drop(saved);
        let header_end = (HEADER_BYTES + SCOPE.len()) as u64;
        fn flip(path: &Path, offset: u64) {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            file.seek(SeekFrom::Start(offset)).unwrap();
            let mut byte = [0];
            file.read_exact(&mut byte).unwrap();
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(&[byte[0] ^ 1]).unwrap();
        }
        flip(&path, header_end + 2);
        let saved = open_generation(&store);
        assert_eq!(
            saved.decode(1, 0, &mut Vec::new()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(saved);
        flip(&path, header_end + encoded.bytes.len() as u64);
        assert_eq!(
            store
                .open_generation(SCOPE, DIRECTORY_BUDGET)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidData
        );
        flip(&path, header_end + encoded.bytes.len() as u64);
        flip(&path, fs::metadata(&path).unwrap().len() - 1);
        assert_eq!(
            store
                .open_generation(SCOPE, DIRECTORY_BUDGET)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn sparse_overlay_reopens_and_optimistic_head_cannot_regress() {
        let fixture = Fixture::new();
        let base_id = {
            let store = fixture.open(u64::MAX);
            let mut base = store.begin(SCOPE, DIRECTORY_BUDGET).unwrap();
            base.append(0, &encode(&[2, 8, 16])).unwrap();
            base.commit(11, 24, b"base").unwrap();
            let base_id = open_generation(&store).id();
            let mut delta = store
                .begin_delta(SCOPE, base_id, base_id, &[8, 16], DIRECTORY_BUDGET)
                .unwrap();
            delta.append(143, &encode(&[16])).unwrap();
            delta.commit(11, 36, b"delta").unwrap();
            base_id
        };
        let store = fixture.open(u64::MAX);
        let base = open_generation(&store);
        assert_eq!(base.id(), base_id);
        assert_eq!(base.usn(), (11, 24));
        assert_eq!(decoded(&base, 0, 0), [2, 8, 16]);
        let overlay = store
            .open_delta(SCOPE, base_id, DIRECTORY_BUDGET)
            .unwrap()
            .unwrap();
        let head = overlay.generation();
        assert_eq!(overlay.masked_records(), [8, 16]);
        assert_eq!(head.usn(), (11, 36));
        assert_eq!(head.stamp(), b"delta");
        assert_eq!(decoded(head, 143, 0), [16]);
        assert!(
            store
                .begin_delta(SCOPE, base_id, base_id, &[], DIRECTORY_BUDGET)
                .is_err()
        );
        assert!(
            store
                .begin_delta(SCOPE, base_id, head.id(), &[8, 8], DIRECTORY_BUDGET)
                .is_err()
        );
        assert!(
            store
                .begin_delta(SCOPE, base_id, head.id(), &[], DIRECTORY_BUDGET)
                .unwrap()
                .commit(11, 35, &[])
                .is_err()
        );

        let overlay_path = fixture.sidecar(head);
        store
            .begin(SCOPE, DIRECTORY_BUDGET)
            .unwrap()
            .commit(33, 47, &[])
            .unwrap();
        assert!(store.open_delta(SCOPE, base_id, DIRECTORY_BUDGET).is_err());
        assert!(
            store
                .open_delta(SCOPE, open_generation(&store).id(), DIRECTORY_BUDGET)
                .unwrap()
                .is_none()
        );
        assert!(overlay_path.exists());
        drop(overlay);
        store.collect_orphans().unwrap();
        assert!(!overlay_path.exists());
    }

    #[test]
    fn sparse_overlay_checks_mask_crc_and_memory_budget() {
        let fixture = Fixture::new();
        let store = fixture.open(u64::MAX);
        store
            .begin(SCOPE, DIRECTORY_BUDGET)
            .unwrap()
            .commit(19, 1, &[])
            .unwrap();
        let base_id = open_generation(&store).id();
        let masks = [4, posting::MAX_RECORD];
        store
            .begin_delta(SCOPE, base_id, base_id, &masks, DIRECTORY_BUDGET)
            .unwrap()
            .commit(19, 2, &[])
            .unwrap();
        let fixed = directory_fixed_bytes();
        assert_eq!(
            store
                .open_delta(SCOPE, base_id, fixed + size_of_val(&masks) - 1)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::OutOfMemory
        );
        let overlay = store
            .open_delta(SCOPE, base_id, fixed + size_of_val(&masks))
            .unwrap()
            .unwrap();
        assert_eq!(overlay.masked_records(), masks);
        let path = fixture.sidecar(overlay.generation());
        drop(overlay);
        let mut file = OpenOptions::new().write(true).open(path).unwrap();
        file.seek(SeekFrom::Start(
            (HEADER_BYTES + SCOPE.len() + DELTA_HEADER_BYTES) as u64,
        ))
        .unwrap();
        file.write_all(&[5]).unwrap();
        drop(file);
        assert_eq!(
            store
                .open_delta(SCOPE, base_id, DIRECTORY_BUDGET)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(open_generation(&store).id(), base_id);
    }
}

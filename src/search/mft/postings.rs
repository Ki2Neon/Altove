//! Compressed, volume-relative NTFS record lists. A posting contains only the
//! low 48 bits of a file reference; callers resolve names and identity afresh.

use std::{cmp::Reverse, collections::BinaryHeap, io, sync::Arc};

use rayon::prelude::*;

pub(super) const BUCKETS: usize = 256;
pub(super) const MAX_RECORD: u64 = (1 << 48) - 1;
pub(super) const DEFAULT_BLOCK_ROWS: usize = 512;
pub(super) const MAX_BLOCK_ROWS: usize = 1024;
pub(super) const MAX_BLOCK_BYTES: usize = 16 * 1024;
const HEADER: usize = 21;
const CRC_OFFSET: usize = 17;
const BITMAP_SPAN: u64 = (MAX_BLOCK_ROWS * 48) as u64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Hashes([u64; 4]);

impl Hashes {
    pub(super) fn single(bucket: u8) -> Self {
        let bucket = usize::from(bucket);
        let mut hashes = Self::default();
        hashes.0[bucket / 64] |= 1 << (bucket % 64);
        hashes
    }

    pub(super) fn from_text(text: &str) -> Self {
        Self::from_chars(text.chars())
    }

    pub(super) fn from_units(units: impl IntoIterator<Item = u16>) -> Self {
        Self::from_chars(
            char::decode_utf16(units).map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER)),
        )
    }

    pub(super) fn from_utf16le(bytes: &[u8]) -> Self {
        Self::from_units(
            bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
        )
    }

    fn from_chars(characters: impl Iterator<Item = char>) -> Self {
        let mut result = Self::default();
        // Use the same scalar lowercase mapping as the name matcher. A
        // case-sensitive query can also use this superset of its matches.
        for character in characters.flat_map(char::to_lowercase) {
            let mut hash = character as u32;
            hash = (hash ^ (hash >> 16)).wrapping_mul(0x85eb_ca6b);
            hash = (hash ^ (hash >> 13)).wrapping_mul(0xc2b2_ae35);
            let bucket = ((hash ^ (hash >> 16)) & 0xff) as usize;
            result.0[bucket / 64] |= 1 << (bucket % 64);
        }
        result
    }

    pub(super) fn extend(&mut self, other: Self) {
        for (word, extra) in self.0.iter_mut().zip(other.0) {
            *word |= extra;
        }
    }

    pub(super) fn contains(self, bucket: u8) -> bool {
        let bucket = usize::from(bucket);
        self.0[bucket / 64] & (1 << (bucket % 64)) != 0
    }

    pub(super) fn intersection(self, other: Self) -> Self {
        Self(std::array::from_fn(|index| self.0[index] & other.0[index]))
    }

    pub(super) fn iter(self) -> impl Iterator<Item = u8> {
        self.0
            .into_iter()
            .enumerate()
            .flat_map(|(index, mut word)| {
                std::iter::from_fn(move || {
                    if word == 0 {
                        return None;
                    }
                    let bit = word.trailing_zeros();
                    word &= word - 1;
                    Some((index * 64 + bit as usize) as u8)
                })
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BlockMeta {
    pub(super) first: u64,
    pub(super) last: u64,
    pub(super) count: u16,
}

#[derive(Clone, Debug)]
pub(super) struct EncodedBlock {
    pub(super) meta: BlockMeta,
    pub(super) bytes: Arc<[u8]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Codec {
    Raw = 0,
    Varint = 1,
    Nibble = 2,
    Packed = 3,
    Patched = 4,
    Runs = 5,
    Bitmap = 6,
}

impl Codec {
    fn from_byte(value: u8) -> io::Result<Self> {
        match value {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Varint),
            2 => Ok(Self::Nibble),
            3 => Ok(Self::Packed),
            4 => Ok(Self::Patched),
            5 => Ok(Self::Runs),
            6 => Ok(Self::Bitmap),
            _ => Err(invalid()),
        }
    }
}

impl EncodedBlock {
    pub(super) fn encode(values: &[u64]) -> io::Result<Self> {
        let meta = block_meta(values)?;
        let mut deltas = [0; MAX_BLOCK_ROWS - 1];
        let deltas = &mut deltas[..values.len() - 1];
        for (delta, pair) in deltas.iter_mut().zip(values.windows(2)) {
            *delta = pair[1] - pair[0];
        }
        let (codec, size, width) = select_codec(meta, deltas);
        Ok(Self::encode_with(meta, values, deltas, codec, size, width))
    }

    fn encode_with(
        meta: BlockMeta,
        values: &[u64],
        deltas: &[u64],
        codec: Codec,
        size: usize,
        width: u8,
    ) -> Self {
        let mut bytes = Vec::with_capacity(HEADER + size);
        write_u48(&mut bytes, meta.first);
        write_u48(&mut bytes, meta.last);
        bytes.extend_from_slice(&meta.count.to_le_bytes());
        bytes.push(codec as u8);
        bytes.extend_from_slice(&(size as u16).to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        match codec {
            Codec::Raw => values[1..].iter().for_each(|&id| write_u48(&mut bytes, id)),
            Codec::Varint => deltas
                .iter()
                .for_each(|&delta| write_varint(&mut bytes, delta)),
            Codec::Nibble => {
                for pair in deltas.chunks(2) {
                    let low = nibble(pair[0]);
                    let high = pair.get(1).copied().map_or(0, nibble);
                    bytes.push(low | (high << 4));
                }
                for &delta in deltas.iter().filter(|&&delta| delta >= 16) {
                    write_varint(&mut bytes, delta);
                }
            }
            Codec::Packed | Codec::Patched => {
                bytes.push(width);
                pack_bits(&mut bytes, deltas, width);
                if codec == Codec::Patched {
                    for (index, &delta) in deltas.iter().enumerate() {
                        if delta >> width != 0 {
                            bytes.extend_from_slice(&(index as u16).to_le_bytes());
                            write_varint(&mut bytes, delta >> width);
                        }
                    }
                }
            }
            Codec::Runs => {
                let mut rest = deltas;
                loop {
                    let run = rest.iter().take_while(|&&delta| delta == 1).count();
                    write_varint(&mut bytes, run as u64);
                    let Some((&gap, tail)) = rest[run..].split_first() else {
                        break;
                    };
                    write_varint(&mut bytes, gap);
                    rest = tail;
                }
            }
            Codec::Bitmap => {
                bytes.resize(HEADER + size, 0);
                for &id in values {
                    let bit = (id - meta.first) as usize;
                    bytes[HEADER + bit / 8] |= 1 << (bit % 8);
                }
            }
        }
        debug_assert_eq!(bytes.len(), HEADER + size);
        let crc = checksum(&bytes[..CRC_OFFSET], &bytes[HEADER..]);
        bytes[CRC_OFFSET..HEADER].copy_from_slice(&crc.to_le_bytes());
        Self {
            meta,
            bytes: bytes.into(),
        }
    }
}

fn block_meta(values: &[u64]) -> io::Result<BlockMeta> {
    let (Some(&first), Some(&last)) = (values.first(), values.last()) else {
        return Err(invalid());
    };
    if values.len() > MAX_BLOCK_ROWS
        || last > MAX_RECORD
        || values.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(invalid());
    }
    Ok(BlockMeta {
        first,
        last,
        count: values.len() as u16,
    })
}

fn select_codec(meta: BlockMeta, deltas: &[u64]) -> (Codec, usize, u8) {
    let mut best = (Codec::Raw, deltas.len() * 6, 0);
    estimate_codecs(meta, deltas, |codec, size, width| {
        if size < best.1 {
            best = (codec, size, width);
        }
    });
    best
}

fn estimate_codecs(meta: BlockMeta, deltas: &[u64], mut consider: impl FnMut(Codec, usize, u8)) {
    consider(Codec::Raw, deltas.len() * 6, 0);
    if deltas.is_empty() {
        return;
    }
    let mut histogram = [0; 49];
    let mut varint_bytes = 0;
    let mut nibble_bytes = deltas.len().div_ceil(2);
    let mut run_bytes = 0;
    let mut run = 0;
    let mut widest = 0;
    for &delta in deltas {
        let bits = (u64::BITS - delta.leading_zeros()) as usize;
        histogram[bits] += 1;
        widest = widest.max(bits);
        let bytes = bits.div_ceil(7);
        varint_bytes += bytes;
        if delta >= 16 {
            nibble_bytes += bytes;
        }
        if delta == 1 {
            run += 1;
        } else {
            run_bytes += varint_size(run) + bytes;
            run = 0;
        }
    }
    consider(Codec::Varint, varint_bytes, 0);
    consider(Codec::Runs, run_bytes + varint_size(run), 0);
    let span = meta.last - meta.first + 1;
    if span <= BITMAP_SPAN {
        consider(Codec::Bitmap, (span as usize).div_ceil(8), 0);
    }
    consider(Codec::Nibble, nibble_bytes, 0);
    consider(
        Codec::Packed,
        1 + packed_bytes(deltas.len(), widest),
        widest as u8,
    );
    for width in [1, 2, 4, 6, 8, 12, 16, 24, 32] {
        if width >= widest {
            break;
        }
        let mut size = 1 + packed_bytes(deltas.len(), width);
        for (bits, &count) in histogram
            .iter()
            .enumerate()
            .take(widest + 1)
            .skip(width + 1)
        {
            size += count * (2 + (bits - width).div_ceil(7));
        }
        consider(Codec::Patched, size, width as u8);
    }
}

fn nibble(delta: u64) -> u8 {
    if delta < 16 { delta as u8 } else { 0 }
}

fn packed_bytes(count: usize, width: usize) -> usize {
    (count * width).div_ceil(8)
}

fn width_mask(width: u8) -> u64 {
    (1_u64 << width) - 1
}

fn pack_bits(output: &mut Vec<u8>, deltas: &[u64], width: u8) {
    let mut buffer = 0_u64;
    let mut bits = 0;
    for &delta in deltas {
        buffer |= (delta & width_mask(width)) << bits;
        bits += width;
        while bits >= 8 {
            output.push(buffer as u8);
            buffer >>= 8;
            bits -= 8;
        }
    }
    if bits != 0 {
        output.push(buffer as u8);
    }
}

fn unpack_bits(input: &[u8], values: &mut [u64], width: u8) -> io::Result<()> {
    let mut buffer = 0_u64;
    let mut bits = 0;
    let mut bytes = input.iter().copied();
    for value in values {
        while bits < width {
            buffer |= u64::from(bytes.next().ok_or_else(invalid)?) << bits;
            bits += 8;
        }
        *value = buffer & width_mask(width);
        buffer >>= width;
        bits -= width;
    }
    if buffer != 0 || bytes.next().is_some() {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn decode_block(
    bytes: &[u8],
    expected: BlockMeta,
    out: &mut Vec<u64>,
) -> io::Result<()> {
    out.clear();
    if !(HEADER..=MAX_BLOCK_BYTES).contains(&bytes.len()) {
        return Err(invalid());
    }
    let mut header = bytes;
    let meta = BlockMeta {
        first: read_u48(&mut header)?,
        last: read_u48(&mut header)?,
        count: read_u16(&mut header)?,
    };
    let codec = Codec::from_byte(read_byte(&mut header)?)?;
    let size = usize::from(read_u16(&mut header)?);
    let crc = u32::from_le_bytes(take(&mut header)?);
    if meta != expected
        || !(1..=MAX_BLOCK_ROWS).contains(&usize::from(meta.count))
        || meta.first > meta.last
        || header.len() != size
        || checksum(&bytes[..CRC_OFFSET], header) != crc
    {
        return Err(invalid());
    }

    decode_payload(codec, meta, header, out)?;
    if block_meta(out)? != meta {
        return Err(invalid());
    }
    Ok(())
}

fn decode_payload(
    codec: Codec,
    meta: BlockMeta,
    mut input: &[u8],
    out: &mut Vec<u64>,
) -> io::Result<()> {
    let count = usize::from(meta.count);
    out.push(meta.first);
    match codec {
        Codec::Raw => {
            for _ in 1..count {
                out.push(read_u48(&mut input)?);
            }
        }
        Codec::Varint => {
            for _ in 1..count {
                append_delta(out, read_varint(&mut input)?)?;
            }
        }
        Codec::Nibble => {
            let (nibbles, exceptions) = input
                .split_at_checked((count - 1).div_ceil(2))
                .ok_or_else(invalid)?;
            input = exceptions;
            for index in 0..count - 1 {
                let raw = (nibbles[index / 2] >> (4 * (index % 2))) & 15;
                let delta = if raw == 0 {
                    let delta = read_varint(&mut input)?;
                    if delta < 16 {
                        return Err(invalid());
                    }
                    delta
                } else {
                    u64::from(raw)
                };
                append_delta(out, delta)?;
            }
            if count.is_multiple_of(2) && nibbles.last().is_some_and(|&last| last >> 4 != 0) {
                return Err(invalid());
            }
        }
        Codec::Packed | Codec::Patched => {
            let width = read_byte(&mut input)?;
            if !(1..=48).contains(&width) {
                return Err(invalid());
            }
            let bytes = packed_bytes(count - 1, usize::from(width));
            let (packed, exceptions) = input.split_at_checked(bytes).ok_or_else(invalid)?;
            input = exceptions;
            out.resize(count, 0);
            unpack_bits(packed, &mut out[1..], width)?;
            if codec == Codec::Patched {
                let mut minimum = 0;
                while !input.is_empty() {
                    let index = usize::from(read_u16(&mut input)?);
                    let high = read_varint(&mut input)?;
                    if index < minimum
                        || index >= count - 1
                        || high == 0
                        || high > MAX_RECORD >> width
                    {
                        return Err(invalid());
                    }
                    out[index + 1] |= high << width;
                    minimum = index + 1;
                }
            }
            for index in 1..count {
                out[index] = advance(out[index - 1], out[index])?;
            }
        }
        Codec::Runs => loop {
            let run = read_varint(&mut input)?;
            if run > (count - out.len()) as u64 {
                return Err(invalid());
            }
            for _ in 0..run {
                append_delta(out, 1)?;
            }
            if out.len() == count {
                break;
            }
            let gap = read_varint(&mut input)?;
            if gap < 2 {
                return Err(invalid());
            }
            append_delta(out, gap)?;
        },
        Codec::Bitmap => {
            let span = meta.last - meta.first + 1;
            if span > BITMAP_SPAN || input.len() != (span as usize).div_ceil(8) || input[0] & 1 == 0
            {
                return Err(invalid());
            }
            out.clear();
            for (byte_index, mut bits) in input.iter().copied().enumerate() {
                while bits != 0 {
                    if out.len() == count {
                        return Err(invalid());
                    }
                    let offset = byte_index as u64 * 8 + u64::from(bits.trailing_zeros());
                    if offset >= span {
                        return Err(invalid());
                    }
                    out.push(meta.first + offset);
                    bits &= bits - 1;
                }
            }
            input = &[];
        }
    }
    if !input.is_empty() || out.len() != count {
        return Err(invalid());
    }
    Ok(())
}

fn advance(base: u64, delta: u64) -> io::Result<u64> {
    if delta == 0 || delta > MAX_RECORD - base {
        return Err(invalid());
    }
    Ok(base + delta)
}

fn append_delta(out: &mut Vec<u64>, delta: u64) -> io::Result<()> {
    out.push(advance(*out.last().ok_or_else(invalid)?, delta)?);
    Ok(())
}

fn take<const N: usize>(input: &mut &[u8]) -> io::Result<[u8; N]> {
    let (head, tail) = input.split_first_chunk().ok_or_else(invalid)?;
    *input = tail;
    Ok(*head)
}

fn read_byte(input: &mut &[u8]) -> io::Result<u8> {
    Ok(take::<1>(input)?[0])
}

fn read_u16(input: &mut &[u8]) -> io::Result<u16> {
    Ok(u16::from_le_bytes(take(input)?))
}

fn read_u48(input: &mut &[u8]) -> io::Result<u64> {
    let mut bytes = [0; 8];
    bytes[..6].copy_from_slice(&take::<6>(input)?);
    Ok(u64::from_le_bytes(bytes))
}

fn write_u48(output: &mut Vec<u8>, value: u64) {
    output.extend_from_slice(&value.to_le_bytes()[..6]);
}

fn varint_size(value: u64) -> usize {
    ((u64::BITS - value.leading_zeros()) as usize)
        .div_ceil(7)
        .max(1)
}

fn write_varint(output: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        output.push(value as u8 | 128);
        value >>= 7;
    }
    output.push(value as u8);
}

fn read_varint(input: &mut &[u8]) -> io::Result<u64> {
    let mut value = 0;
    for shift in (0..48).step_by(7) {
        let byte = read_byte(input)?;
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            if value > MAX_RECORD || (shift != 0 && byte == 0) {
                return Err(invalid());
            }
            return Ok(value);
        }
    }
    Err(invalid())
}

fn checksum(header: &[u8], payload: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(header);
    hasher.update(payload);
    hasher.finalize()
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid MFT posting block")
}

pub(super) trait PostingRead {
    fn count(&self, bucket: u8) -> u64;
    fn blocks(&self, bucket: u8) -> &[BlockMeta];
    fn decode(&self, bucket: u8, block: usize, values: &mut Vec<u64>) -> io::Result<()>;
}

/// A pattern without mandatory characters still gets all candidates from the
/// posting lists. Keep one block per bucket and emit unique ascending slots.
pub(super) fn visit_all(
    source: &(impl PostingRead + ?Sized),
    stop: &dyn Fn() -> bool,
    mut visit: impl FnMut(&[u64]) -> io::Result<bool>,
) -> io::Result<bool> {
    let mut cursors: [Cursor; BUCKETS] = std::array::from_fn(|index| Cursor::new(index as u8));
    let mut next = BinaryHeap::with_capacity(BUCKETS);
    for (bucket, cursor) in cursors.iter_mut().enumerate() {
        if stop() {
            return Ok(false);
        }
        if let Some(id) = cursor.next_value(source)? {
            next.push(Reverse((id, bucket)));
        }
    }
    let mut batch = Vec::with_capacity(MAX_BLOCK_ROWS);
    let mut previous = None;
    while let Some(Reverse((id, bucket))) = next.pop() {
        if previous != Some(id) {
            if stop() {
                return Ok(false);
            }
            previous = Some(id);
            batch.push(id);
            if batch.len() == MAX_BLOCK_ROWS {
                if !visit(&batch)? {
                    return Ok(false);
                }
                batch.clear();
            }
        }
        if let Some(following) = cursors[bucket].next_value(source)? {
            next.push(Reverse((following, bucket)));
        }
    }
    Ok(!stop() && (batch.is_empty() || visit(&batch)?))
}

/// Intersect the index with sorted direct-child record numbers. The selected
/// bucket for a child proves membership in the union when no query character
/// is mandatory. It was derived from one of that child's visible names.
pub(super) fn visit_allowed(
    source: &(impl PostingRead + ?Sized),
    hashes: Hashes,
    allowed: &[(u64, u8)],
    stop: &dyn Fn() -> bool,
    mut visit: impl FnMut(&[u64]) -> io::Result<bool>,
) -> io::Result<bool> {
    let mut required = hashes.iter().collect::<Vec<_>>();
    required.sort_unstable_by_key(|&bucket| source.count(bucket));
    if required.iter().any(|&bucket| source.count(bucket) == 0) {
        return Ok(!stop());
    }
    let mut cursors: [Cursor; BUCKETS] = std::array::from_fn(|index| Cursor::new(index as u8));
    let mut batch = Vec::with_capacity(MAX_BLOCK_ROWS);
    for &(id, natural_bucket) in allowed {
        if stop() {
            return Ok(false);
        }
        let buckets = if required.is_empty() {
            std::slice::from_ref(&natural_bucket)
        } else {
            &required
        };
        let found = buckets.iter().try_fold(true, |found, &bucket| {
            if found {
                cursors[usize::from(bucket)].matches(source, id)
            } else {
                Ok(false)
            }
        })?;
        if found {
            batch.push(id);
            if batch.len() == MAX_BLOCK_ROWS {
                if !visit(&batch)? {
                    return Ok(false);
                }
                batch.clear();
            }
        }
    }
    Ok(!stop() && (batch.is_empty() || visit(&batch)?))
}

/// The minimum-size list supplies each batch. Other lists retain at most one
/// decoded block each, even for broad or very low-selectivity queries.
pub(super) fn visit_candidates<R: PostingRead + ?Sized>(
    source: &R,
    hashes: Hashes,
    stop: impl Fn() -> bool,
    mut visit: impl FnMut(&[u64]) -> io::Result<bool>,
) -> io::Result<bool> {
    let mut buckets: Vec<_> = hashes.iter().collect();
    buckets.sort_unstable_by_key(|&bucket| (source.count(bucket), bucket));
    let Some((&first, rest)) = buckets.split_first() else {
        return Ok(false);
    };
    if stop() {
        return Ok(false);
    }
    if source.count(first) == 0 {
        return Ok(true);
    }
    let mut others: Vec<_> = rest.iter().copied().map(Cursor::new).collect();
    let mut candidates = Vec::new();
    let mut seed = Vec::new();
    let mut batch = Vec::with_capacity(MAX_BLOCK_ROWS);
    let mut delivered = false;
    let end = source.blocks(first).len();
    let mut block = 0;
    while block < end {
        if stop() {
            return Ok(false);
        }
        // Start with one block for early delivery, then keep adjacent reads
        // together so each bucket is visited once per candidate window.
        let window = if block == 0 { 1 } else { 8 };
        let through = block.saturating_add(window).min(end);
        candidates.clear();
        for number in block..through {
            source.decode(first, number, &mut seed)?;
            candidates.extend_from_slice(&seed);
        }
        block = through;
        for cursor in &mut others {
            cursor.intersect(source, &mut candidates)?;
            if candidates.is_empty() {
                break;
            }
            if stop() {
                return Ok(false);
            }
        }
        for segment in candidates.chunks(MAX_BLOCK_ROWS) {
            if !delivered {
                if !visit(segment)? {
                    return Ok(false);
                }
                delivered = true;
                continue;
            }
            if batch.len() + segment.len() > MAX_BLOCK_ROWS {
                if !visit(&batch)? {
                    return Ok(false);
                }
                batch.clear();
            }
            batch.extend_from_slice(segment);
        }
    }
    if stop() || (!batch.is_empty() && !visit(&batch)?) {
        return Ok(false);
    }
    Ok(!stop())
}

struct Cursor {
    bucket: u8,
    next_block: usize,
    values: Vec<u64>,
    value_index: usize,
}

impl Cursor {
    fn new(bucket: u8) -> Self {
        Self {
            bucket,
            next_block: 0,
            values: Vec::new(),
            value_index: 0,
        }
    }

    fn next_value(&mut self, source: &(impl PostingRead + ?Sized)) -> io::Result<Option<u64>> {
        if self.value_index == self.values.len() {
            if self.next_block == source.blocks(self.bucket).len() {
                return Ok(None);
            }
            source.decode(self.bucket, self.next_block, &mut self.values)?;
            self.next_block += 1;
            self.value_index = 0;
        }
        let value = self
            .values
            .get(self.value_index)
            .copied()
            .ok_or_else(invalid)?;
        self.value_index += 1;
        Ok(Some(value))
    }

    fn intersect(
        &mut self,
        source: &(impl PostingRead + ?Sized),
        ids: &mut Vec<u64>,
    ) -> io::Result<()> {
        let mut written = 0;
        for index in 0..ids.len() {
            if self.matches(source, ids[index])? {
                ids[written] = ids[index];
                written += 1;
            }
        }
        ids.truncate(written);
        Ok(())
    }

    fn matches(&mut self, source: &(impl PostingRead + ?Sized), id: u64) -> io::Result<bool> {
        if self.values.last().is_none_or(|&last| last < id) {
            let blocks = source.blocks(self.bucket);
            self.next_block += gallop(&blocks[self.next_block..], |block| block.last < id);
            let Some(block) = blocks.get(self.next_block) else {
                return Ok(false);
            };
            if block.first > id {
                return Ok(false);
            }
            source.decode(self.bucket, self.next_block, &mut self.values)?;
            self.value_index = 0;
            self.next_block += 1;
        }
        self.value_index += gallop(&self.values[self.value_index..], |&value| value < id);
        Ok(self.values.get(self.value_index) == Some(&id))
    }
}

fn gallop<T>(items: &[T], before: impl Fn(&T) -> bool) -> usize {
    if items.first().is_none_or(|value| !before(value)) {
        return 0;
    }
    let mut end = 1_usize;
    while items.get(end).is_some_and(&before) {
        end = end.saturating_mul(2);
    }
    let start = end / 2 + 1;
    let end = end.saturating_add(1).min(items.len());
    start + items[start..end].partition_point(before)
}

pub(super) struct PostingBuilder {
    buckets: [Vec<u64>; BUCKETS],
    allocated: usize,
    limit: usize,
}

impl PostingBuilder {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            buckets: std::array::from_fn(|_| Vec::new()),
            allocated: 0,
            limit,
        }
    }

    pub(super) fn push(&mut self, record: u64, hashes: Hashes) -> io::Result<()> {
        if record > MAX_RECORD {
            return Err(invalid());
        }
        let mut minimum = 0;
        for bucket in hashes.iter() {
            let records = &self.buckets[usize::from(bucket)];
            if records.len() == records.capacity() {
                minimum += size_of::<u64>();
            }
        }
        if minimum > self.limit.saturating_sub(self.allocated) {
            return Err(out_of_memory());
        }
        if minimum != 0 {
            for bucket in hashes.iter() {
                let records = &mut self.buckets[usize::from(bucket)];
                if records.len() == records.capacity() {
                    let spare = self.limit - self.allocated - minimum;
                    let growth = records
                        .len()
                        .clamp(32, 16 * 1024)
                        .min(spare / size_of::<u64>() + 1);
                    let old_capacity = records.capacity();
                    records
                        .try_reserve_exact(growth)
                        .map_err(|_| out_of_memory())?;
                    self.allocated += (records.capacity() - old_capacity) * size_of::<u64>();
                    minimum -= size_of::<u64>();
                }
            }
        }
        for bucket in hashes.iter() {
            self.buckets[usize::from(bucket)].push(record);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn finish(self, block_rows: usize) -> io::Result<PostingIndex> {
        let limit = self.limit;
        self.finish_with_budget(block_rows, limit)
    }

    /// The temporary input runs can have a different budget from the encoded
    /// generation. Their allocation is reclaimed as each run is encoded.
    pub(super) fn finish_with_budget(
        mut self,
        block_rows: usize,
        limit: usize,
    ) -> io::Result<PostingIndex> {
        let mut index = PostingIndex::new(block_rows)?;
        if self.allocated + index.byte_size() > limit {
            return Err(out_of_memory());
        }
        self.sort_buckets();
        for (slot, numbers) in self.buckets.iter_mut().enumerate() {
            let numbers = std::mem::take(numbers);
            let mut encoded = Bucket::default();
            for values in numbers.chunks(block_rows) {
                encoded.push(EncodedBlock::encode(values)?);
                if self.allocated + index.byte_size() + encoded.byte_size() > limit {
                    return Err(out_of_memory());
                }
            }
            self.allocated -= numbers.capacity() * size_of::<u64>();
            index.set_bucket(slot, encoded);
        }
        Ok(index)
    }

    pub(super) fn drain_sorted_buckets(
        &mut self,
        mut consume: impl FnMut(u8, &[u64]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.sort_buckets();
        for (bucket, records) in self.buckets.iter_mut().enumerate() {
            let records = std::mem::take(records);
            self.allocated -= records.capacity() * size_of::<u64>();
            if !records.is_empty() {
                consume(bucket as u8, &records)?;
            }
        }
        Ok(())
    }

    fn sort_buckets(&mut self) {
        fn sort(records: &mut Vec<u64>) {
            records.sort_unstable();
            records.dedup();
        }
        if self.allocated >= 512 * 1024 {
            self.buckets.par_iter_mut().for_each(sort);
        } else {
            self.buckets.iter_mut().for_each(sort);
        }
    }
}

#[derive(Default)]
struct Bucket {
    count: u64,
    metas: Vec<BlockMeta>,
    blocks: Vec<EncodedBlock>,
    payload: usize,
}

impl Bucket {
    fn push(&mut self, block: EncodedBlock) {
        self.count += u64::from(block.meta.count);
        self.metas.push(block.meta);
        self.payload += block.bytes.len() + 2 * size_of::<usize>();
        self.blocks.push(block);
    }

    fn pop(&mut self) -> Option<EncodedBlock> {
        let block = self.blocks.pop()?;
        self.metas.pop();
        self.count -= u64::from(block.meta.count);
        self.payload -= block.bytes.len() + 2 * size_of::<usize>();
        Some(block)
    }

    fn byte_size(&self) -> usize {
        self.payload
            + self.metas.capacity() * size_of::<BlockMeta>()
            + self.blocks.capacity() * size_of::<EncodedBlock>()
    }
}

pub(super) struct PostingIndex {
    buckets: Box<[Bucket; BUCKETS]>,
    block_rows: usize,
    bytes: usize,
}

impl PostingIndex {
    fn new(block_rows: usize) -> io::Result<Self> {
        if !(128..=MAX_BLOCK_ROWS).contains(&block_rows) {
            return Err(invalid());
        }
        Ok(Self {
            buckets: Box::new(std::array::from_fn(|_| Bucket::default())),
            block_rows,
            bytes: size_of::<[Bucket; BUCKETS]>(),
        })
    }

    fn set_bucket(&mut self, slot: usize, bucket: Bucket) {
        self.bytes -= self.buckets[slot].byte_size();
        self.bytes += bucket.byte_size();
        self.buckets[slot] = bucket;
    }

    pub(super) fn byte_size(&self) -> usize {
        self.bytes
    }

    pub(super) fn bucket(&self, bucket: u8) -> &[EncodedBlock] {
        &self.buckets[usize::from(bucket)].blocks
    }

    /// Each edit names all current hashes of one record. An empty set removes
    /// all old registrations. This also handles reuse of an NTFS record slot.
    pub(super) fn replace_records(
        &self,
        edits: &[(u64, Hashes)],
        limit: usize,
    ) -> io::Result<Self> {
        if edits.last().is_some_and(|edit| edit.0 > MAX_RECORD)
            || edits.windows(2).any(|pair| pair[0].0 >= pair[1].0)
        {
            return Err(invalid());
        }
        let mut index = Self::new(self.block_rows)?;
        if index.byte_size() > limit {
            return Err(out_of_memory());
        }
        for bucket in 0..BUCKETS {
            let updated = self.replace_bucket(bucket as u8, edits, limit - index.byte_size())?;
            index.set_bucket(bucket, updated);
        }
        Ok(index)
    }

    fn replace_bucket(
        &self,
        bucket: u8,
        mut edits: &[(u64, Hashes)],
        limit: usize,
    ) -> io::Result<Bucket> {
        let mut updated = Bucket::default();
        let mut old = Vec::new();
        let mut combined = Vec::new();
        for block in self.bucket(bucket) {
            let split = edits.partition_point(|edit| edit.0 <= block.meta.last);
            let (applicable, remaining) = edits.split_at(split);
            edits = remaining;
            if applicable
                .iter()
                .any(|&(id, hashes)| id >= block.meta.first || hashes.contains(bucket))
            {
                decode_block(&block.bytes, block.meta, &mut old)?;
                merge_edits(&old, applicable, bucket, &mut combined);
                for values in combined.chunks(self.block_rows) {
                    self.push_updated(&mut updated, EncodedBlock::encode(values)?, limit)?;
                }
            } else {
                self.push_updated(&mut updated, block.clone(), limit)?;
            }
        }
        combined.clear();
        for &(id, hashes) in edits {
            if hashes.contains(bucket) {
                combined.push(id);
                if combined.len() == self.block_rows {
                    self.push_updated(&mut updated, EncodedBlock::encode(&combined)?, limit)?;
                    combined.clear();
                }
            }
        }
        if !combined.is_empty() {
            self.push_updated(&mut updated, EncodedBlock::encode(&combined)?, limit)?;
        }
        Ok(updated)
    }

    fn push_updated(
        &self,
        bucket: &mut Bucket,
        mut block: EncodedBlock,
        limit: usize,
    ) -> io::Result<()> {
        if let Some(previous) = bucket.blocks.last()
            && usize::from(previous.meta.count) + usize::from(block.meta.count) <= self.block_rows
        {
            let previous = bucket.pop().expect("adjacent block");
            let mut joined = Vec::new();
            let mut tail = Vec::new();
            decode_block(&previous.bytes, previous.meta, &mut joined)?;
            decode_block(&block.bytes, block.meta, &mut tail)?;
            joined.extend(tail);
            block = EncodedBlock::encode(&joined)?;
        }
        bucket.push(block);
        if bucket.byte_size() > limit {
            return Err(out_of_memory());
        }
        Ok(())
    }
}

fn merge_edits(mut existing: &[u64], edits: &[(u64, Hashes)], bucket: u8, result: &mut Vec<u64>) {
    result.clear();
    for &(id, hashes) in edits {
        let before = gallop(existing, |&old| old < id);
        result.extend_from_slice(&existing[..before]);
        existing = &existing[before..];
        if existing.first() == Some(&id) {
            existing = &existing[1..];
        }
        if hashes.contains(bucket) {
            result.push(id);
        }
    }
    result.extend_from_slice(existing);
}

impl PostingRead for PostingIndex {
    fn count(&self, bucket: u8) -> u64 {
        self.buckets[usize::from(bucket)].count
    }

    fn blocks(&self, bucket: u8) -> &[BlockMeta] {
        &self.buckets[usize::from(bucket)].metas
    }

    fn decode(&self, bucket: u8, block: usize, values: &mut Vec<u64>) -> io::Result<()> {
        let block = self.bucket(bucket).get(block).ok_or_else(invalid)?;
        decode_block(&block.bytes, block.meta, values)
    }
}

fn out_of_memory() -> io::Error {
    io::Error::new(io::ErrorKind::OutOfMemory, "MFT posting budget exhausted")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_hashes(buckets: &[u8]) -> Hashes {
        let mut hashes = Hashes::default();
        for &bucket in buckets {
            hashes.extend(Hashes::single(bucket));
        }
        hashes
    }

    fn collect(source: &impl PostingRead, hashes: Hashes) -> Vec<u64> {
        let mut buffer = Vec::new();
        assert!(
            visit_candidates(
                source,
                hashes,
                || false,
                |batch| {
                    buffer.extend_from_slice(batch);
                    Ok(true)
                }
            )
            .unwrap()
        );
        buffer
    }

    #[test]
    fn unicode_scalar_map_respects_case_expansion_and_invalid_utf16() {
        let name = "İＡ漢𐐀𐐀\u{fffd}";
        let mut units: Vec<_> = name.encode_utf16().collect();
        *units.last_mut().unwrap() = 0xd800;
        let bytes: Vec<_> = units.into_iter().flat_map(u16::to_le_bytes).collect();
        assert_eq!(
            Hashes::from_utf16le(&bytes),
            Hashes::from_text("i\u{307}ａ漢𐐨\u{fffd}")
        );
        assert_eq!(Hashes::from_text(name), Hashes::from_utf16le(&bytes));
        let mut union = test_hashes(&[0, 63, 127]);
        union.extend(test_hashes(&[127, 255]));
        assert_eq!(union.iter().collect::<Vec<_>>(), [0, 63, 127, 255]);
    }

    #[test]
    fn every_codec_round_trips_and_preserves_wide_deltas() {
        let mut patched: Vec<_> = (0..200).map(|row| row * 3).collect();
        patched.extend((0..100).map(|row| u64::from(u32::MAX) + 700 + row * 3));
        let cases = [
            (Codec::Raw, vec![0, MAX_RECORD]),
            (Codec::Varint, vec![35, 163]),
            (Codec::Nibble, (0..220).map(|row| 11 + row * 15).collect()),
            (Codec::Packed, (0..220).map(|row| 11 + row * 7).collect()),
            (Codec::Patched, patched),
            (Codec::Runs, (MAX_RECORD - 1023..=MAX_RECORD).collect()),
            (
                Codec::Bitmap,
                (0..200).map(|row| 11 + row + row / 2).collect(),
            ),
        ];
        let mut decoded = Vec::new();
        for (codec, rows) in cases {
            let block = EncodedBlock::encode(&rows).unwrap();
            assert_eq!(block.bytes[14], codec as u8, "{:?}", rows.first());
            decode_block(&block.bytes, block.meta, &mut decoded).unwrap();
            assert_eq!(decoded, rows);
        }
    }

    #[test]
    fn decoder_rejects_bad_lengths_metadata_and_out_of_range_records() {
        let mut block = EncodedBlock::encode(&[77, 100, MAX_RECORD]).unwrap();
        let mut decoded = Vec::new();
        assert!(
            decode_block(
                &block.bytes[..block.bytes.len() - 1],
                block.meta,
                &mut decoded
            )
            .is_err()
        );
        assert!(
            decode_block(
                &block.bytes,
                BlockMeta {
                    count: 2,
                    ..block.meta
                },
                &mut decoded
            )
            .is_err()
        );
        Arc::make_mut(&mut block.bytes)[CRC_OFFSET] ^= 1;
        assert!(decode_block(&block.bytes, block.meta, &mut decoded).is_err());
        assert!(EncodedBlock::encode(&[]).is_err());
        assert!(EncodedBlock::encode(&[0, 0]).is_err());
        assert!(EncodedBlock::encode(&[MAX_RECORD + 1]).is_err());
        assert!(EncodedBlock::encode(&(0..1025).collect::<Vec<_>>()).is_err());
    }

    #[test]
    fn intersection_skips_gaps_in_both_lists_and_delivers_bounded_batches() {
        let mut builder = PostingBuilder::new(1024 * 1024);
        for number in (0..3200).rev() {
            if !(300..=2000).contains(&number) {
                builder.push(number, test_hashes(&[1])).unwrap();
                builder.push(number, test_hashes(&[1])).unwrap();
            }
            if number >= 200 && number % 3 == 0 {
                builder.push(number, test_hashes(&[2])).unwrap();
            }
            if number % 4 == 0 {
                builder.push(number, test_hashes(&[255])).unwrap();
            }
        }
        let index = builder.finish(128).unwrap();
        let expected = (200..3200)
            .filter(|&number| !(300..=2000).contains(&number) && number % 12 == 0)
            .collect::<Vec<_>>();
        assert_eq!(collect(&index, test_hashes(&[1, 2, 255])), expected);
        assert!(collect(&index, test_hashes(&[0, 255])).is_empty());
        let mut batch_count = 0;
        let completed = visit_candidates(
            &index,
            test_hashes(&[1]),
            || false,
            |batch| {
                assert!(batch.len() <= 128);
                batch_count += 1;
                Ok(false)
            },
        )
        .unwrap();
        assert!(!completed);
        assert_eq!(batch_count, 1);
    }

    #[test]
    fn updates_drop_old_registrations_and_rebalance_local_blocks() {
        let mut builder = PostingBuilder::new(1024 * 1024);
        for number in 0..256 {
            builder.push(number, test_hashes(&[1, 2])).unwrap();
        }
        let original = builder.finish(128).unwrap();
        let mut edits: Vec<_> = (1..256)
            .step_by(2)
            .map(|id| (id, test_hashes(&[2])))
            .collect();
        // The original slot can reappear under a new spelling after deletion.
        edits.push((MAX_RECORD, test_hashes(&[2, 17])));
        let updated = original.replace_records(&edits, 1024 * 1024).unwrap();
        assert_eq!(original.blocks(1).len(), 2);
        assert_eq!(updated.blocks(1).len(), 1);
        assert_eq!(
            collect(&updated, test_hashes(&[1, 2])),
            (0..256).step_by(2).collect::<Vec<_>>()
        );
        assert_eq!(collect(&updated, test_hashes(&[17])), [MAX_RECORD]);
        let more: Vec<_> = (256..386).map(|id| (id, test_hashes(&[1]))).collect();
        let split = updated.replace_records(&more, 1024 * 1024).unwrap();
        assert_eq!(split.blocks(1).len(), 3);
        assert_eq!(split.count(1), 258);
    }

    #[test]
    fn full_builder_rejects_rows_without_leaving_partially_registered_hashes() {
        let mut builder = PostingBuilder::new(size_of::<u64>());
        assert_eq!(
            builder.push(77, test_hashes(&[1, 2])).unwrap_err().kind(),
            io::ErrorKind::OutOfMemory
        );
        let finished = builder
            .finish_with_budget(DEFAULT_BLOCK_ROWS, 1024 * 1024)
            .unwrap();
        assert_eq!(finished.count(1), 0);
        assert_eq!(finished.count(2), 0);
    }

    #[cfg(all(windows, feature = "search-perf"))]
    #[test]
    #[ignore = "reads a bounded sample of real NTFS directory records"]
    fn compare_block_sizes_on_real_ntfs_records() {
        use std::{
            collections::VecDeque, os::windows::ffi::OsStrExt, path::PathBuf, time::Instant,
        };

        use crate::{browser::EntryKind, search::local_directory};

        const ROWS: usize = 100_000;
        const DIRECTORIES: usize = 8_000;
        let root = std::env::var_os("ALTOVE_POSTING_BENCH_ROOT")
            .map_or_else(|| PathBuf::from(r"C:\"), PathBuf::from);
        let mut directories = VecDeque::from([root]);
        let mut records = Vec::with_capacity(ROWS);
        let mut queries = ["a", "report", "f32a1d", "報告", "xyznotfound42"]
            .map(Hashes::from_text)
            .to_vec();
        let mut scanned = 0;
        while let Some(directory) = directories.pop_front() {
            if records.len() == ROWS || scanned == DIRECTORIES {
                break;
            }
            scanned += 1;
            let Ok(mut entries) = local_directory::read_identified(&directory) else {
                continue;
            };
            while let Some(entry) = entries.next_identified() {
                let Ok((entry, file_id)) = entry else {
                    continue;
                };
                if entry.kind == EntryKind::Directory
                    && !entry.metadata.is_reparse_point()
                    && directories.len() < DIRECTORIES
                {
                    directories.push_back(entry.path);
                }
                if let Some(file_id) = file_id {
                    let hashes = Hashes::from_units(entry.name.encode_wide());
                    if records.len().is_multiple_of(20_000) {
                        queries.push(hashes);
                    }
                    records.push((file_id & MAX_RECORD, hashes));
                    if records.len() == ROWS {
                        break;
                    }
                }
            }
        }
        assert!(
            records.len() >= 30_000,
            "too few readable NTFS records: {}",
            records.len()
        );
        println!(
            "sample_names={} visited_directories={scanned}",
            records.len()
        );
        let mut previous = None;
        for block_rows in [128, 256, 512, 1024] {
            let build_started = Instant::now();
            let mut builder = PostingBuilder::new(usize::MAX);
            for &(record, hashes) in &records {
                builder.push(record, hashes).unwrap();
            }
            let index = builder.finish(block_rows).unwrap();
            let build = build_started.elapsed();
            let mut codecs = [0_usize; 7];
            let mut bytes = 0;
            let mut registrations = 0_u64;
            let mut decoded = Vec::new();
            let mut profiles = std::array::from_fn(|_| CodecProfile::default());
            let decode_started = Instant::now();
            for bucket in 0..BUCKETS {
                for block in index.bucket(bucket as u8) {
                    codecs[usize::from(block.bytes[14])] += 1;
                    bytes += block.bytes.len();
                    registrations += u64::from(block.meta.count);
                    decode_block(&block.bytes, block.meta, &mut decoded).unwrap();
                    std::hint::black_box(&decoded);
                }
            }
            let decode = decode_started.elapsed();
            for bucket in 0..BUCKETS {
                for block in index.bucket(bucket as u8) {
                    decode_block(&block.bytes, block.meta, &mut decoded).unwrap();
                    measure_codecs(block.meta, &decoded, &mut profiles);
                }
            }
            let query_started = Instant::now();
            let candidates: Vec<_> = queries
                .iter()
                .map(|&query| {
                    let mut count = 0;
                    assert!(
                        visit_candidates(
                            &index,
                            query,
                            || false,
                            |batch| {
                                count += batch.len();
                                Ok(true)
                            }
                        )
                        .unwrap()
                    );
                    count
                })
                .collect();
            let query = query_started.elapsed();
            if let Some(expected) = &previous {
                assert_eq!(&candidates, expected);
            } else {
                previous = Some(candidates.clone());
            }
            println!(
                "rows={block_rows} registrations={registrations} bytes={bytes} bytes_per_registration={:.3} memory={} build_ms={:.3} decode_ms={:.3} query_ms={:.3} candidates={candidates:?} codecs={codecs:?}",
                bytes as f64 / registrations as f64,
                index.byte_size(),
                build.as_secs_f64() * 1000.0,
                decode.as_secs_f64() * 1000.0,
                query.as_secs_f64() * 1000.0,
            );
            for (codec, profile) in [
                Codec::Raw,
                Codec::Varint,
                Codec::Nibble,
                Codec::Packed,
                Codec::Patched,
                Codec::Runs,
                Codec::Bitmap,
            ]
            .into_iter()
            .zip(profiles)
            {
                println!(
                    "rows={block_rows} codec={codec:?} bytes_per_registration={:.3} encode_ms={:.3} decode_ms={:.3} raw_fallback_blocks={}",
                    profile.bytes as f64 / registrations as f64,
                    profile.encode.as_secs_f64() * 1000.0,
                    profile.decode.as_secs_f64() * 1000.0,
                    profile.raw_fallback,
                );
            }
        }
    }

    #[cfg(all(windows, feature = "search-perf"))]
    #[derive(Default)]
    struct CodecProfile {
        bytes: usize,
        encode: std::time::Duration,
        decode: std::time::Duration,
        raw_fallback: usize,
    }

    #[cfg(all(windows, feature = "search-perf"))]
    fn measure_codecs(meta: BlockMeta, values: &[u64], profiles: &mut [CodecProfile; 7]) {
        let mut gaps = [0; MAX_BLOCK_ROWS - 1];
        let gaps = &mut gaps[..values.len() - 1];
        for (gap, pair) in gaps.iter_mut().zip(values.windows(2)) {
            *gap = pair[1] - pair[0];
        }
        let mut choices = [None; 7];
        estimate_codecs(meta, gaps, |codec, size, width| {
            let current: &mut Option<(Codec, usize, u8)> = &mut choices[codec as usize];
            if current.is_none_or(|(_, previous, _)| size < previous) {
                *current = Some((codec, size, width));
            }
        });
        let mut decoded = Vec::with_capacity(values.len());
        for (choice, profile) in choices.into_iter().zip(profiles) {
            let (codec, size, width) = choice.unwrap_or((Codec::Raw, gaps.len() * 6, 0));
            profile.raw_fallback += usize::from(choice.is_none());
            let encode_started = std::time::Instant::now();
            let block = EncodedBlock::encode_with(meta, values, gaps, codec, size, width);
            profile.encode += encode_started.elapsed();
            profile.bytes += block.bytes.len();
            let decode_started = std::time::Instant::now();
            decode_block(&block.bytes, meta, &mut decoded).unwrap();
            profile.decode += decode_started.elapsed();
            assert_eq!(decoded, values);
        }
    }
}

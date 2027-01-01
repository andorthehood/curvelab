//! Read and update document-level XMP and BigTable data in classic TIFF DNGs.
//!
//! Callers must pass a private, disposable DNG copy to the writers. These
//! functions update the file in place and may leave a partial update on error.
//! The caller owns locking, verification, synchronization and atomic replacement.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};

const XMP_TAG: u16 = 700;
const BIG_TABLE_DIGESTS: u16 = 52540;
const BIG_TABLE_OFFSETS: u16 = 52541;
const BIG_TABLE_BYTE_COUNTS: u16 = 52542;
const BYTE: u16 = 1;
const UNDEFINED: u16 = 7;
const LONG: u16 = 4;
const MAX_TIFF_SIZE: u64 = u32::MAX as u64;

type Digest = [u8; 16];

#[derive(Clone, Copy)]
struct BigTableRecord {
    digest: Digest,
    offset: u32,
    size: u32,
}

fn is_big_table_tag(tag: u16) -> bool {
    matches!(
        tag,
        BIG_TABLE_DIGESTS | BIG_TABLE_OFFSETS | BIG_TABLE_BYTE_COUNTS
    )
}

fn parse_digest(reference: &str) -> Result<Digest> {
    ensure!(
        reference.len() == 32 && reference.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid BigTable digest {reference}"
    );
    let mut digest = [0; 16];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&reference[2 * index..2 * index + 2], 16)?;
    }
    Ok(digest)
}

#[derive(Clone, Copy)]
enum ByteOrder {
    Little,
    Big,
}

impl ByteOrder {
    fn u16(self, bytes: [u8; 2]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes(bytes),
            Self::Big => u16::from_be_bytes(bytes),
        }
    }

    fn u32(self, bytes: [u8; 4]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes(bytes),
            Self::Big => u32::from_be_bytes(bytes),
        }
    }

    fn encode_u16(self, value: u16) -> [u8; 2] {
        match self {
            Self::Little => value.to_le_bytes(),
            Self::Big => value.to_be_bytes(),
        }
    }

    fn encode_u32(self, value: u32) -> [u8; 4] {
        match self {
            Self::Little => value.to_le_bytes(),
            Self::Big => value.to_be_bytes(),
        }
    }
}

struct XmpSlot {
    index: usize,
    count: u32,
    offset: Option<u32>,
}

struct Directory {
    order: ByteOrder,
    offset: u64,
    entries: Vec<[u8; 12]>,
    next: [u8; 4],
    xmp: Option<XmpSlot>,
    file_size: u64,
}

fn validate_range(
    start: u64,
    size: u64,
    file_size: u64,
    directory: std::ops::Range<u64>,
) -> Result<()> {
    let end = start.checked_add(size).context("TIFF block is too large")?;
    ensure!(
        start >= 8 && end <= file_size,
        "Block extends beyond the TIFF data"
    );
    ensure!(
        end <= directory.start || start >= directory.end,
        "Block overlaps the TIFF root directory"
    );
    Ok(())
}

fn read_directory(file: &mut (impl Read + Seek)) -> Result<Directory> {
    let file_size = file.seek(SeekFrom::End(0))?;
    ensure!(
        file_size <= MAX_TIFF_SIZE,
        "DNG exceeds classic TIFF's size limit"
    );
    let mut header = [0; 8];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header)
        .context("Truncated TIFF header")?;
    let order = match &header[..4] {
        b"II*\0" => ByteOrder::Little,
        b"MM\0*" => ByteOrder::Big,
        _ => anyhow::bail!("Expected a classic TIFF DNG"),
    };
    let offset = u64::from(order.u32(header[4..8].try_into()?));
    ensure!(
        offset >= 8 && offset + 2 <= file_size,
        "Invalid TIFF root directory offset"
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut count_bytes = [0; 2];
    file.read_exact(&mut count_bytes)?;
    let count = usize::from(order.u16(count_bytes));
    let directory_end = offset + 2 + count as u64 * 12 + 4;
    ensure!(directory_end <= file_size, "Truncated TIFF root directory");
    let mut entries = Vec::with_capacity(count);
    let mut last_tag = None;
    let mut xmp = None;
    for index in 0..count {
        let mut entry = [0; 12];
        file.read_exact(&mut entry)?;
        let tag = order.u16(entry[..2].try_into()?);
        ensure!(
            last_tag.is_none_or(|last| last < tag),
            "TIFF root directory contains duplicate or unsorted tags"
        );
        last_tag = Some(tag);
        if tag == XMP_TAG {
            let kind = order.u16(entry[2..4].try_into()?);
            ensure!(
                kind == BYTE || kind == UNDEFINED,
                "TIFF XMP tag must have BYTE or UNDEFINED type"
            );
            let count = order.u32(entry[4..8].try_into()?);
            let value_offset = if count > 4 {
                let value_offset = order.u32(entry[8..12].try_into()?);
                validate_range(
                    u64::from(value_offset),
                    u64::from(count),
                    file_size,
                    offset..directory_end,
                )
                .context("Invalid TIFF XMP packet range")?;
                Some(value_offset)
            } else {
                None
            };
            xmp = Some(XmpSlot {
                index,
                count,
                offset: value_offset,
            });
        }
        entries.push(entry);
    }
    let mut next = [0; 4];
    file.read_exact(&mut next)?;
    Ok(Directory {
        order,
        offset,
        entries,
        next,
        xmp,
        file_size,
    })
}

/// Read the root XMP packet (tag 700), returning `None` if the tag is absent.
pub fn read_packet(path: &Path) -> Result<Option<Vec<u8>>> {
    read_packet_from(&mut File::open(path)?)
}

/// Read the root XMP packet from an open file, returning `None` if absent.
/// This seeks from the start of the file and changes the handle's position.
pub fn read_packet_from(file: &mut File) -> Result<Option<Vec<u8>>> {
    let directory = read_directory(file)?;
    directory
        .xmp
        .as_ref()
        .map(|slot| {
            directory
                .read_payload(file, &directory.entries[slot.index], u64::from(slot.count))
                .context("Cannot read TIFF XMP packet")
        })
        .transpose()
}

impl Directory {
    fn validate_block(&self, start: u64, size: u64) -> Result<()> {
        let directory_end = self.offset + 2 + self.entries.len() as u64 * 12 + 4;
        validate_range(start, size, self.file_size, self.offset..directory_end)
    }

    fn read_payload(&self, file: &mut File, entry: &[u8; 12], size: u64) -> Result<Vec<u8>> {
        if size <= 4 {
            Ok(entry[8..8 + size as usize].to_vec())
        } else {
            let offset = self.order.u32(entry[8..12].try_into()?);
            self.read_block(file, u64::from(offset), size)
        }
    }

    fn read_block(&self, file: &mut File, start: u64, size: u64) -> Result<Vec<u8>> {
        self.validate_block(start, size)?;
        let count = usize::try_from(size).context("TIFF block is too large to read")?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(count)
            .context("Could not allocate TIFF block")?;
        bytes.resize(count, 0);
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn read_big_table_tag(&self, file: &mut File, tag: u16, kind: u16) -> Result<Vec<u8>> {
        let entry = self
            .entries
            .iter()
            .find(|entry| self.order.u16([entry[0], entry[1]]) == tag)
            .with_context(|| format!("Missing TIFF BigTable tag {tag}"))?;
        ensure!(
            self.order.u16(entry[2..4].try_into()?) == kind,
            "Invalid TIFF BigTable tag {tag} type"
        );
        let count = u64::from(self.order.u32(entry[4..8].try_into()?));
        let size = count * if kind == LONG { 4 } else { 1 };
        ensure!(size > 0, "Empty TIFF BigTable tag {tag}");
        self.read_payload(file, entry, size)
    }

    fn read_big_table_records(&self, file: &mut File) -> Result<Option<Vec<BigTableRecord>>> {
        let tag_count = self
            .entries
            .iter()
            .filter(|entry| is_big_table_tag(self.order.u16([entry[0], entry[1]])))
            .count();
        if tag_count == 0 {
            return Ok(None);
        }
        ensure!(tag_count == 3, "Incomplete TIFF BigTable index");
        let digests = self.read_big_table_tag(file, BIG_TABLE_DIGESTS, BYTE)?;
        let offsets = self.read_big_table_tag(file, BIG_TABLE_OFFSETS, LONG)?;
        let sizes = self.read_big_table_tag(file, BIG_TABLE_BYTE_COUNTS, LONG)?;
        ensure!(
            digests.len().is_multiple_of(16)
                && offsets.len() == digests.len() / 4
                && sizes.len() == offsets.len(),
            "Mismatched TIFF BigTable digest, offset and byte-count tables"
        );
        let mut records = Vec::new();
        records
            .try_reserve_exact(digests.len() / 16)
            .context("Could not allocate TIFF BigTable index")?;
        for ((digest, offset), size) in digests
            .chunks_exact(16)
            .zip(offsets.chunks_exact(4))
            .zip(sizes.chunks_exact(4))
        {
            records.push(BigTableRecord {
                digest: digest.try_into()?,
                offset: self.order.u32(offset.try_into()?),
                size: self.order.u32(size.try_into()?),
            });
        }
        Ok(Some(records))
    }
}

/// Validate a BigTable image's isolated TIFF directory before invoking the
/// image decoder, which expects well-formed directory values.
pub fn validate_image_table_tiff(data: &[u8]) -> Result<()> {
    let directory = read_directory(&mut Cursor::new(data))?;
    ensure!(
        directory.next == [0; 4],
        "Expected one TIFF image in the BigTable block"
    );
    for entry in &directory.entries {
        let kind = directory.order.u16(entry[2..4].try_into()?);
        let unit: u64 = match kind {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => anyhow::bail!("Unsupported BigTable TIFF field type {kind}"),
        };
        let count = u64::from(directory.order.u32(entry[4..8].try_into()?));
        ensure!(count > 0, "Empty BigTable TIFF field");
        let bytes = count * unit;
        if bytes > 4 {
            let offset = directory.order.u32(entry[8..12].try_into()?);
            directory.validate_block(u64::from(offset), bytes)?;
        }
    }
    Ok(())
}

/// Keep the original file and its index open while reading referenced blocks on demand.
pub struct BigTableReader {
    file: File,
    directory: Directory,
    // Preserve duplicate-digest errors for referenced blocks only.
    records: HashMap<Digest, Option<BigTableRecord>>,
}

impl BigTableReader {
    /// Open a DNG for reading and load its BigTable index.
    pub fn open(path: &Path) -> Result<Self> {
        Self::from_file(File::open(path)?)
    }

    /// Load the index from an existing handle, such as a clone of a locked file.
    /// Reads seek within the file and may change the position of cloned handles.
    /// The caller must keep the file contents stable for the reader's lifetime.
    pub fn from_file(mut file: File) -> Result<Self> {
        let directory = read_directory(&mut file)?;
        let entries = directory
            .read_big_table_records(&mut file)?
            .context("Missing TIFF BigTable index")?;
        let mut records = HashMap::new();
        records
            .try_reserve(entries.len())
            .context("Could not allocate TIFF BigTable digest lookup")?;
        for entry in entries {
            records
                .entry(entry.digest)
                .and_modify(|record| *record = None)
                .or_insert(Some(entry));
        }
        Ok(Self {
            file,
            directory,
            records,
        })
    }

    /// Read one block by its 32-digit hexadecimal digest. Missing, duplicate,
    /// empty or out-of-range references are errors.
    pub fn read_block(&mut self, reference: &str) -> Result<Vec<u8>> {
        let digest = parse_digest(reference)?;
        let record = self
            .records
            .get(&digest)
            .with_context(|| format!("Embedded DNG BigTable digest {reference} was not found"))?
            .with_context(|| format!("Duplicate embedded DNG BigTable digest {reference}"))?;
        ensure!(
            record.size > 0,
            "Empty embedded DNG BigTable block {reference}"
        );
        self.directory.read_block(
            &mut self.file,
            u64::from(record.offset),
            u64::from(record.size),
        )
    }

    /// Read all referenced blocks into memory in the supplied order.
    pub fn read_blocks(&mut self, references: &[&str]) -> Result<Vec<Vec<u8>>> {
        references
            .iter()
            .map(|reference| self.read_block(reference))
            .collect()
    }
}

fn aligned_end(offset: u64) -> u64 {
    offset + offset % 2
}

fn write_at(file: &mut File, offset: u64, bytes: &[u8]) -> Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    Ok(())
}

/// Plan a word-aligned append without changing the file. The caller commits
/// only after every block, index array and the replacement root IFD fit.
fn plan_append(cursor: &mut u64, size: u64) -> Result<u32> {
    let offset = aligned_end(*cursor);
    let end = offset + size;
    ensure!(
        end <= MAX_TIFF_SIZE,
        "Updated BigTable exceeds classic TIFF's size limit"
    );
    *cursor = end;
    Ok(u32::try_from(offset)?)
}

fn block_matches(file: &mut File, record: BigTableRecord, bytes: &[u8]) -> Result<bool> {
    if u64::from(record.size) != bytes.len() as u64 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(u64::from(record.offset)))?;
    let mut buffer = [0; 16 * 1024];
    for chunk in bytes.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..chunk.len()])?;
        if &buffer[..chunk.len()] != chunk {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Transfer referenced BigTable payloads into a private destination DNG copy.
/// Existing blocks keep their original offsets. A replacement index and root
/// directory are appended, leaving all other document bytes in place.
/// Returns whether any new blocks were written. Discard the copy on error.
pub fn merge_bigtable_blocks(path: &Path, blocks: &[(String, Vec<u8>)]) -> Result<bool> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let directory = read_directory(&mut file)?;
    let mut records = directory
        .read_big_table_records(&mut file)?
        .unwrap_or_default();
    let mut existing = HashMap::new();
    existing
        .try_reserve(records.len())
        .context("Could not allocate TIFF BigTable digest lookup")?;
    for &record in &records {
        ensure!(record.size > 0, "Empty embedded DNG BigTable block");
        directory.validate_block(u64::from(record.offset), u64::from(record.size))?;
        ensure!(
            existing.insert(record.digest, record).is_none(),
            "Duplicate embedded DNG BigTable digest"
        );
    }

    // Validate all incoming blocks, including repeated references. Digest
    // collisions must agree byte-for-byte, independent of hex letter case.
    let mut incoming = HashMap::<Digest, &[u8]>::new();
    let mut appended = Vec::new();
    let mut cursor = directory.file_size;
    for (reference, bytes) in blocks {
        let digest = parse_digest(reference)?;
        let size = u32::try_from(bytes.len())
            .context("BigTable block exceeds classic TIFF's size limit")?;
        ensure!(size > 0, "Empty incoming BigTable block {reference}");
        if let Some(previous) = incoming.insert(digest, bytes.as_slice()) {
            ensure!(
                previous == bytes.as_slice(),
                "Conflicting incoming BigTable block for digest {reference}"
            );
            continue;
        }
        if let Some(&record) = existing.get(&digest) {
            ensure!(
                block_matches(&mut file, record, bytes)?,
                "Conflicting embedded DNG BigTable block for digest {reference}"
            );
            continue;
        }
        let offset = plan_append(&mut cursor, u64::from(size))?;
        appended.push((offset, bytes.as_slice()));
        records.push(BigTableRecord {
            digest,
            offset,
            size,
        });
    }
    if appended.is_empty() {
        return Ok(false);
    }

    let count = u32::try_from(records.len()).context("Too many BigTable blocks")?;
    let digest_count = count
        .checked_mul(16)
        .context("BigTable digest index is too large")?;
    let long_size = count
        .checked_mul(4)
        .context("BigTable offset index is too large")?;
    let mut digests = Vec::new();
    let mut offsets = Vec::new();
    let mut sizes = Vec::new();
    digests
        .try_reserve_exact(usize::try_from(digest_count)?)
        .context("Could not allocate BigTable digests")?;
    offsets
        .try_reserve_exact(usize::try_from(long_size)?)
        .context("Could not allocate BigTable offsets")?;
    sizes
        .try_reserve_exact(usize::try_from(long_size)?)
        .context("Could not allocate BigTable byte counts")?;
    let order = directory.order;
    for record in &records {
        digests.extend_from_slice(&record.digest);
        offsets.extend_from_slice(&order.encode_u32(record.offset));
        sizes.extend_from_slice(&order.encode_u32(record.size));
    }

    let mut entries: Vec<_> = directory
        .entries
        .iter()
        .copied()
        .filter(|entry| !is_big_table_tag(order.u16([entry[0], entry[1]])))
        .collect();
    let mut index_payloads = Vec::new();
    for (tag, kind, count, bytes) in [
        (BIG_TABLE_DIGESTS, BYTE, digest_count, digests),
        (BIG_TABLE_OFFSETS, LONG, count, offsets),
        (BIG_TABLE_BYTE_COUNTS, LONG, count, sizes),
    ] {
        let mut entry = [0; 12];
        entry[..2].copy_from_slice(&order.encode_u16(tag));
        entry[2..4].copy_from_slice(&order.encode_u16(kind));
        entry[4..8].copy_from_slice(&order.encode_u32(count));
        if bytes.len() <= 4 {
            entry[8..8 + bytes.len()].copy_from_slice(&bytes);
        } else {
            let offset = plan_append(&mut cursor, bytes.len() as u64)?;
            entry[8..12].copy_from_slice(&order.encode_u32(offset));
            index_payloads.push((offset, bytes));
        }
        entries.push(entry);
    }
    entries.sort_unstable_by_key(|entry| order.u16([entry[0], entry[1]]));
    let new_count =
        u16::try_from(entries.len()).context("TIFF root directory has too many tags")?;
    let root_size = 2 + u64::from(new_count) * 12 + 4;
    let new_root = plan_append(&mut cursor, root_size)?;
    let mut root = Vec::with_capacity(root_size as usize);
    root.extend_from_slice(&order.encode_u16(new_count));
    for entry in entries {
        root.extend_from_slice(&entry);
    }
    root.extend_from_slice(&directory.next);

    // All structural validation and offset arithmetic succeeded. Write to
    // the private copy and publish the new root pointer only after its data.
    for (offset, bytes) in appended {
        write_at(&mut file, u64::from(offset), bytes)?;
    }
    for (offset, bytes) in index_payloads {
        write_at(&mut file, u64::from(offset), &bytes)?;
    }
    write_at(&mut file, u64::from(new_root), &root)?;
    write_at(&mut file, 4, &order.encode_u32(new_root))?;
    file.flush()?;
    Ok(true)
}

fn write_slot(
    file: &mut File,
    directory: &Directory,
    slot: &XmpSlot,
    packet: &[u8],
    count: u32,
) -> Result<()> {
    let entry = directory.offset + 2 + slot.index as u64 * 12;
    let order = directory.order;
    if count <= 4 {
        let mut fields = [0; 8];
        fields[..4].copy_from_slice(&order.encode_u32(count));
        fields[4..4 + packet.len()].copy_from_slice(packet);
        write_at(file, entry + 4, &fields)?;
    } else if let Some(offset) = slot.offset.filter(|_| count <= slot.count) {
        write_at(file, u64::from(offset), packet)?;
        if count != slot.count {
            write_at(file, entry + 4, &order.encode_u32(count))?;
        }
    } else {
        let offset = aligned_end(directory.file_size);
        ensure!(
            offset + u64::from(count) <= MAX_TIFF_SIZE,
            "Updated XMP exceeds classic TIFF's size limit"
        );
        write_at(file, offset, packet)?;
        let mut fields = [0; 8];
        fields[..4].copy_from_slice(&order.encode_u32(count));
        fields[4..].copy_from_slice(&order.encode_u32(u32::try_from(offset)?));
        write_at(file, entry + 4, &fields)?;
    }
    Ok(())
}

fn append_directory(
    file: &mut File,
    directory: &Directory,
    packet: &[u8],
    count: u32,
) -> Result<()> {
    let order = directory.order;
    let new_count = u16::try_from(directory.entries.len() + 1)
        .context("TIFF root directory has too many tags")?;
    let packet_offset = aligned_end(directory.file_size);
    let new_offset = if count > 4 {
        aligned_end(packet_offset + u64::from(count))
    } else {
        packet_offset
    };
    let directory_end = new_offset + 2 + u64::from(new_count) * 12 + 4;
    ensure!(
        directory_end <= MAX_TIFF_SIZE,
        "Updated XMP exceeds classic TIFF's size limit"
    );

    let mut xmp = [0; 12];
    xmp[..2].copy_from_slice(&order.encode_u16(XMP_TAG));
    xmp[2..4].copy_from_slice(&order.encode_u16(BYTE));
    xmp[4..8].copy_from_slice(&order.encode_u32(count));
    if count > 4 {
        xmp[8..].copy_from_slice(&order.encode_u32(u32::try_from(packet_offset)?));
        write_at(file, packet_offset, packet)?;
    } else {
        xmp[8..8 + packet.len()].copy_from_slice(packet);
    }
    let mut entries = directory.entries.clone();
    let index = entries.partition_point(|entry| order.u16([entry[0], entry[1]]) < XMP_TAG);
    entries.insert(index, xmp);
    file.seek(SeekFrom::Start(new_offset))?;
    file.write_all(&order.encode_u16(new_count))?;
    for entry in entries {
        file.write_all(&entry)?;
    }
    file.write_all(&directory.next)?;
    write_at(file, 4, &order.encode_u32(u32::try_from(new_offset)?))?;
    Ok(())
}

/// Replace or add the root XMP packet on a private DNG copy.
/// The update is in place and non-atomic. Discard the copy on error.
pub fn write_packet(path: &Path, packet: &[u8]) -> Result<()> {
    let count =
        u32::try_from(packet.len()).context("XMP packet exceeds classic TIFF's size limit")?;
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let directory = read_directory(&mut file)?;
    match &directory.xmp {
        Some(slot) => write_slot(&mut file, &directory, slot, packet, count)?,
        None => append_directory(&mut file, &directory, packet, count)?,
    }
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW: &[u8] = b"unchanged DNG sample bytes and preview data";
    const ROOT: u64 = 128;
    const NEXT: u32 = 96;
    const DIGEST_A: &str = "0123456789abcdef0123456789abcdef";
    const DIGEST_B: &str = "fedcba9876543210fedcba9876543210";
    const DIGEST_C: &str = "122334455667788990aabbccddeeff00";

    fn fixture(path: &Path, order: ByteOrder, packet: Option<&[u8]>) -> Vec<u8> {
        let mut bytes = vec![0; ROOT as usize];
        bytes[..4].copy_from_slice(match order {
            ByteOrder::Little => b"II*\0",
            ByteOrder::Big => b"MM\0*",
        });
        bytes[4..8].copy_from_slice(&order.encode_u32(ROOT as u32));
        bytes[8..8 + RAW.len()].copy_from_slice(RAW);
        if let Some(packet) = packet.filter(|p| p.len() > 4) {
            bytes[64..64 + packet.len()].copy_from_slice(packet);
        }
        bytes[96..98].copy_from_slice(&order.encode_u16(0));
        let entries = if packet.is_some() { 3 } else { 2 };
        bytes.extend_from_slice(&order.encode_u16(entries));
        let entry = |tag: u16, kind: u16, count: u32, value: u32| {
            let mut entry = [0; 12];
            entry[..2].copy_from_slice(&order.encode_u16(tag));
            entry[2..4].copy_from_slice(&order.encode_u16(kind));
            entry[4..8].copy_from_slice(&order.encode_u32(count));
            entry[8..].copy_from_slice(&order.encode_u32(value));
            entry
        };
        bytes.extend_from_slice(&entry(273, 4, 1, 8)); // StripOffsets
        if let Some(packet) = packet {
            let mut xmp = entry(XMP_TAG, UNDEFINED, packet.len() as u32, 64);
            if packet.len() <= 4 {
                xmp[8..].fill(0);
                xmp[8..8 + packet.len()].copy_from_slice(packet);
            }
            bytes.extend_from_slice(&xmp);
        }
        bytes.extend_from_slice(&entry(50706, 1, 4, 0x01040000)); // DNGVersion (arbitrary bytes)
        bytes.extend_from_slice(&order.encode_u32(NEXT));
        std::fs::write(path, &bytes).unwrap();
        bytes
    }

    fn bigtable_records(path: &Path) -> Vec<BigTableRecord> {
        let mut file = File::open(path).unwrap();
        let directory = read_directory(&mut file).unwrap();
        directory
            .read_big_table_records(&mut file)
            .unwrap()
            .unwrap()
    }

    fn other_entries(directory: &Directory) -> Vec<[u8; 12]> {
        directory
            .entries
            .iter()
            .copied()
            .filter(|entry| !is_big_table_tag(directory.order.u16([entry[0], entry[1]])))
            .collect()
    }

    fn block(reference: &str, data: &[u8]) -> (String, Vec<u8>) {
        (reference.to_owned(), data.to_vec())
    }

    #[test]
    fn cached_index_reads_multiple_blocks_from_the_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.dng");
        fixture(&path, ByteOrder::Big, None);
        merge_bigtable_blocks(&path, &[block(DIGEST_A, b"one"), block(DIGEST_B, b"two")]).unwrap();
        let mut reader = BigTableReader::open(&path).unwrap();
        assert_eq!(reader.read_block(DIGEST_A).unwrap(), b"one");
        std::fs::rename(&path, dir.path().join("original.dng")).unwrap();
        fixture(&path, ByteOrder::Big, None);
        assert_eq!(reader.read_block(DIGEST_B).unwrap(), b"two");
        assert!(reader.read_block(DIGEST_C).is_err());
    }

    #[test]
    fn creates_and_merges_bigtable_preserving_original_document() {
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scan.dng");
            let original = fixture(&path, order, Some(b"existing XMP data"));
            let before = read_directory(&mut File::open(&path).unwrap()).unwrap();
            assert!(!merge_bigtable_blocks(&path, &[]).unwrap());
            assert_eq!(std::fs::read(&path).unwrap(), original);

            let a = block(DIGEST_A, b"first patch payload");
            assert!(merge_bigtable_blocks(&path, std::slice::from_ref(&a)).unwrap());
            assert_eq!(
                BigTableReader::open(&path)
                    .unwrap()
                    .read_blocks(&[DIGEST_A])
                    .unwrap(),
                vec![a.1.clone()]
            );
            let single = std::fs::read(&path).unwrap();
            assert_eq!(&single[..4], &original[..4]);
            assert_eq!(&single[8..original.len()], &original[8..]);
            let after_single = read_directory(&mut File::open(&path).unwrap()).unwrap();
            assert_eq!(other_entries(&after_single), before.entries);
            assert_eq!(after_single.next, before.next);
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"existing XMP data");
            let first_record = bigtable_records(&path)[0];
            assert_eq!(first_record.offset % 2, 0);
            // One LONG offset and byte count fit directly in the TIFF entry.
            for (tag, value) in [
                (BIG_TABLE_OFFSETS, first_record.offset),
                (BIG_TABLE_BYTE_COUNTS, first_record.size),
            ] {
                let entry = after_single
                    .entries
                    .iter()
                    .find(|entry| order.u16([entry[0], entry[1]]) == tag)
                    .unwrap();
                assert_eq!(&entry[4..8], &order.encode_u32(1));
                assert_eq!(&entry[8..12], &order.encode_u32(value));
            }
            let a_upper = block(&DIGEST_A.to_ascii_uppercase(), &a.1);
            assert!(!merge_bigtable_blocks(&path, &[a.clone(), a_upper.clone()]).unwrap());
            assert_eq!(std::fs::read(&path).unwrap(), single);

            let b = block(DIGEST_B, b"second payload");
            let c = block(DIGEST_C, b"third");
            assert!(
                merge_bigtable_blocks(&path, &[a_upper, b.clone(), c.clone(), b.clone()]).unwrap()
            );
            let merged = std::fs::read(&path).unwrap();
            assert_eq!(&merged[8..single.len()], &single[8..]);
            let after_merge = read_directory(&mut File::open(&path).unwrap()).unwrap();
            assert_eq!(other_entries(&after_merge), before.entries);
            assert_eq!(after_merge.next, order.encode_u32(NEXT));
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"existing XMP data");
            let records = bigtable_records(&path);
            assert_eq!(records.len(), 3);
            assert_eq!(records[0].digest, first_record.digest);
            assert_eq!(records[0].offset, first_record.offset);
            assert_eq!(records[0].size, first_record.size);
            assert_eq!(
                BigTableReader::open(&path)
                    .unwrap()
                    .read_blocks(&[DIGEST_C, DIGEST_A, DIGEST_B])
                    .unwrap(),
                vec![c.1.clone(), a.1.clone(), b.1.clone()]
            );
            assert!(!merge_bigtable_blocks(&path, &[a, b, c]).unwrap());
            assert_eq!(std::fs::read(&path).unwrap(), merged);
        }
    }

    #[test]
    fn rejects_bigtable_conflicts_and_invalid_incoming_blocks_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.dng");
        fixture(&path, ByteOrder::Little, None);
        let a = block(DIGEST_A, b"existing payload");
        assert!(merge_bigtable_blocks(&path, &[a]).unwrap());
        let original = std::fs::read(&path).unwrap();
        for invalid in [
            vec![
                block(DIGEST_B, b"a missing block"),
                block(DIGEST_A, b"different bytes!!"),
            ],
            vec![
                block(DIGEST_B, b"one"),
                block(&DIGEST_B.to_ascii_uppercase(), b"two"),
            ],
            vec![block(DIGEST_B, b"valid"), block("invalid digest", b"bad")],
            vec![block(DIGEST_B, b"valid"), block(DIGEST_C, b"")],
        ] {
            assert!(merge_bigtable_blocks(&path, &invalid).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn rejects_malformed_existing_bigtable_index_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.dng");
        let order = ByteOrder::Little;
        fixture(&path, order, None);
        assert!(merge_bigtable_blocks(&path, &[block(DIGEST_A, b"first")]).unwrap());
        let original = std::fs::read(&path).unwrap();
        let directory = read_directory(&mut File::open(&path).unwrap()).unwrap();
        let entry_offset = |directory: &Directory, tag| {
            directory.offset as usize
                + 2
                + 12 * directory
                    .entries
                    .iter()
                    .position(|entry| order.u16([entry[0], entry[1]]) == tag)
                    .unwrap()
        };
        let digests = entry_offset(&directory, BIG_TABLE_DIGESTS);
        let offsets = entry_offset(&directory, BIG_TABLE_OFFSETS);
        let sizes = entry_offset(&directory, BIG_TABLE_BYTE_COUNTS);
        let changes = [
            (sizes, order.encode_u16(BIG_TABLE_BYTE_COUNTS + 1).to_vec()), // partial index
            (digests + 4, order.encode_u32(15).to_vec()), // mismatched digest length
            (offsets + 2, order.encode_u16(BYTE).to_vec()), // invalid type
            (offsets + 8, order.encode_u32(1).to_vec()),  // invalid block offset
            (sizes + 8, order.encode_u32(0).to_vec()),    // empty block
        ];
        for (start, bytes) in changes {
            let mut invalid = original.clone();
            invalid[start..start + bytes.len()].copy_from_slice(&bytes);
            std::fs::write(&path, &invalid).unwrap();
            assert!(merge_bigtable_blocks(&path, &[block(DIGEST_B, b"new")]).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), invalid);
        }

        std::fs::write(&path, &original).unwrap();
        assert!(merge_bigtable_blocks(&path, &[block(DIGEST_B, b"second")]).unwrap());
        let mut duplicate = std::fs::read(&path).unwrap();
        let directory = read_directory(&mut File::open(&path).unwrap()).unwrap();
        let digests = entry_offset(&directory, BIG_TABLE_DIGESTS);
        let start = order.u32(duplicate[digests + 8..digests + 12].try_into().unwrap()) as usize;
        duplicate[start + 16..start + 32].copy_from_slice(&parse_digest(DIGEST_A).unwrap());
        std::fs::write(&path, &duplicate).unwrap();
        assert!(merge_bigtable_blocks(&path, &[block(DIGEST_C, b"third")]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), duplicate);
    }

    #[test]
    fn creates_new_xmp_without_changing_original_payload_or_other_entries() {
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scan.dng");
            let original = fixture(&path, order, None);
            assert_eq!(read_packet(&path).unwrap(), None);
            let packet = b"<xmp>new data</xmp>";
            write_packet(&path, packet).unwrap();
            assert_eq!(read_packet(&path).unwrap(), Some(packet.to_vec()));
            let modified = std::fs::read(&path).unwrap();
            assert_eq!(&modified[..4], &original[..4]);
            assert_eq!(&modified[8..original.len()], &original[8..]);
            let directory = read_directory(&mut File::open(&path).unwrap()).unwrap();
            assert_eq!(directory.next, order.encode_u32(NEXT));
            assert_eq!(directory.entries.len(), 3);
            assert_eq!(
                directory.entries[0],
                original[ROOT as usize + 2..ROOT as usize + 14]
            );
            assert_eq!(
                directory.entries[2],
                original[ROOT as usize + 14..ROOT as usize + 26]
            );
        }
    }

    #[test]
    fn replaces_packet_in_place_and_appends_only_when_it_grows() {
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scan.dng");
            let original = fixture(&path, order, Some(b"old XMP data"));
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"old XMP data");
            write_packet(&path, b"new XMP data").unwrap();
            let updated = std::fs::read(&path).unwrap();
            assert_eq!(updated.len(), original.len());
            assert_eq!(&updated[..64], &original[..64]);
            assert_eq!(&updated[76..], &original[76..]);
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"new XMP data");
            let long = b"a larger replacement XMP data packet";
            write_packet(&path, long).unwrap();
            assert_eq!(read_packet(&path).unwrap().unwrap(), long);
            let expanded = std::fs::read(&path).unwrap();
            let count_offset = ROOT as usize + 2 + 12 + 4;
            assert_eq!(&expanded[..count_offset], &updated[..count_offset]);
            assert_eq!(
                &expanded[count_offset + 8..updated.len()],
                &updated[count_offset + 8..]
            );
            assert_eq!(&expanded[8..8 + RAW.len()], RAW);
            write_packet(&path, b"small").unwrap();
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"small");
            assert_eq!(
                std::fs::metadata(&path).unwrap().len(),
                expanded.len() as u64
            );
        }
    }

    #[test]
    fn supports_inline_tiff_values_in_both_byte_orders() {
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("scan.dng");
            fixture(&path, order, Some(b"old"));
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"old");
            write_packet(&path, b"new!").unwrap();
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"new!");
            write_packet(&path, b"expanded packet").unwrap();
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"expanded packet");
            write_packet(&path, b"x").unwrap();
            assert_eq!(read_packet(&path).unwrap().unwrap(), b"x");
        }
    }

    #[test]
    fn rejects_invalid_xmp_offsets_and_unsorted_or_duplicate_tags_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.dng");
        let original = fixture(&path, ByteOrder::Little, Some(b"old XMP data"));
        let xmp_entry = ROOT as usize + 2 + 12;
        for value in [ROOT as u32, u32::MAX, 1] {
            let mut malformed = original.clone();
            malformed[xmp_entry + 8..xmp_entry + 12].copy_from_slice(&value.to_le_bytes());
            std::fs::write(&path, &malformed).unwrap();
            assert!(read_packet(&path).is_err());
            assert!(write_packet(&path, b"replacement").is_err());
            assert_eq!(std::fs::read(&path).unwrap(), malformed);
        }
        for tag in [273u16, 1] {
            let mut malformed = original.clone();
            malformed[xmp_entry..xmp_entry + 2].copy_from_slice(&tag.to_le_bytes());
            std::fs::write(&path, &malformed).unwrap();
            assert!(read_packet(&path).is_err());
            assert!(write_packet(&path, b"replacement").is_err());
            assert_eq!(std::fs::read(&path).unwrap(), malformed);
        }
    }
}

//! Read and update the classic TIFF document-level XMP tag (700).
//!
//! The writer operates only on a private DNG copy. Existing TIFF data and
//! offsets are preserved; an expanded XMP packet or directory is appended
//! rather than rebuilding the image container.

use std::{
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
                let start = u64::from(value_offset);
                let end = start + u64::from(count);
                ensure!(
                    start >= 8 && end <= file_size,
                    "TIFF XMP packet extends beyond the file"
                );
                ensure!(
                    end <= offset || start >= directory_end,
                    "TIFF XMP packet overlaps the root directory"
                );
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

pub(crate) fn read_packet(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let directory = read_directory(&mut file)?;
    let Some(slot) = directory.xmp else {
        return Ok(None);
    };
    let count = usize::try_from(slot.count).context("XMP packet is too large to read")?;
    if let Some(offset) = slot.offset {
        let mut packet = Vec::new();
        packet
            .try_reserve_exact(count)
            .context("Could not allocate XMP packet")?;
        packet.resize(count, 0);
        file.seek(SeekFrom::Start(u64::from(offset)))?;
        file.read_exact(&mut packet)?;
        Ok(Some(packet))
    } else {
        Ok(Some(directory.entries[slot.index][8..8 + count].to_vec()))
    }
}

impl Directory {
    fn validate_block(&self, start: u64, size: u64) -> Result<()> {
        let directory_end = self.offset + 2 + self.entries.len() as u64 * 12 + 4;
        let end = start + size;
        ensure!(
            start >= 8 && end <= self.file_size,
            "Block extends beyond the TIFF data"
        );
        ensure!(
            end <= self.offset || start >= directory_end,
            "Block overlaps the TIFF root directory"
        );
        Ok(())
    }

    fn read_block(&self, file: &mut File, start: u64, size: u64) -> Result<Vec<u8>> {
        self.validate_block(start, size)?;
        let count = usize::try_from(size).context("BigTable block is too large to read")?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(count)
            .context("Could not allocate BigTable block")?;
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
        if size <= 4 {
            Ok(entry[8..8 + size as usize].to_vec())
        } else {
            let offset = self.order.u32(entry[8..12].try_into()?);
            self.read_block(file, u64::from(offset), size)
        }
    }
}

/// Validate a BigTable image's isolated TIFF directory before invoking the
/// image decoder, which expects well-formed directory values.
pub(crate) fn validate_image_table_tiff(data: &[u8]) -> Result<()> {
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

/// Read the original DNG BigTable image data by digest. No Adobe XMP is
/// interpreted here, and the original binary data is never rewritten.
pub(crate) fn read_bigtable_blocks(path: &Path, references: &[&str]) -> Result<Vec<Vec<u8>>> {
    let mut file = File::open(path)?;
    let directory = read_directory(&mut file)?;
    let digests = directory.read_big_table_tag(&mut file, BIG_TABLE_DIGESTS, BYTE)?;
    let offsets = directory.read_big_table_tag(&mut file, BIG_TABLE_OFFSETS, LONG)?;
    let sizes = directory.read_big_table_tag(&mut file, BIG_TABLE_BYTE_COUNTS, LONG)?;
    ensure!(
        digests.len().is_multiple_of(16)
            && offsets.len() == digests.len() / 4
            && sizes.len() == offsets.len(),
        "Mismatched TIFF BigTable digest, offset and byte-count tables"
    );

    references
        .iter()
        .map(|reference| {
            ensure!(
                reference.len() == 32 && reference.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "Invalid BigTable digest {reference}"
            );
            let mut digest = [0; 16];
            for (index, byte) in digest.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&reference[2 * index..2 * index + 2], 16)?;
            }
            let mut matches = digests
                .chunks_exact(16)
                .enumerate()
                .filter(|(_, entry)| *entry == digest);
            let (index, _) = matches.next().with_context(|| {
                format!("Embedded DNG BigTable digest {reference} was not found")
            })?;
            ensure!(
                matches.next().is_none(),
                "Duplicate embedded DNG BigTable digest {reference}"
            );
            let offset = directory
                .order
                .u32(offsets[4 * index..4 * index + 4].try_into()?);
            let size = directory
                .order
                .u32(sizes[4 * index..4 * index + 4].try_into()?);
            ensure!(size > 0, "Empty embedded DNG BigTable block {reference}");
            directory.read_block(&mut file, u64::from(offset), u64::from(size))
        })
        .collect()
}

fn aligned_end(offset: u64) -> u64 {
    offset + offset % 2
}

fn write_at(file: &mut File, offset: u64, bytes: &[u8]) -> Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    Ok(())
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

pub(crate) fn write_packet(path: &Path, packet: &[u8]) -> Result<()> {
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

    const RAW: &[u8] = b"unchanged scanner sample bytes and preview data";
    const ROOT: u64 = 128;
    const NEXT: u32 = 96;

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

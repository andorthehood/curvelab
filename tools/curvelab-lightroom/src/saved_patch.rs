//! Validate saved Lightroom patches against DNG BigTable image data.

use std::io::Cursor;

use anyhow::{Context, Result, bail, ensure};
use rawler::{
    formats::tiff::{IFD, Value},
    rawsource::RawSource,
};

use crate::tiff_image::{
    BITS, COMPRESSION, HEIGHT, LINEARIZATION, PHOTOMETRIC, PLANAR, ROWS_PER_STRIP, SAMPLE_FORMAT,
    SAMPLES, STRIP_BYTE_COUNTS, STRIP_OFFSETS, TILE_BYTE_COUNTS, TILE_HEIGHT, TILE_OFFSETS,
    TILE_WIDTH, WIDTH, decode_unsigned, normalize_storage, storage_values,
};
use dng_tiff::{BigTableReader, validate_image_table_tiff};
#[cfg(test)]
use model::settings::PatchTransferFunction;
use model::settings::{PatchMask, SavedPatch};

const JPEG_XL: u32 = 52546;

fn validate_tag_type(ifd: &IFD, tag: u16) -> Result<()> {
    if let Some(entry) = ifd.get_entry(tag) {
        ensure!(
            matches!(entry.value, Value::Short(_) | Value::Long(_)),
            "Invalid saved patch image TIFF tag {tag}"
        );
    }
    Ok(())
}

fn integers(ifd: &IFD, tag: u16) -> Result<Option<Vec<u32>>> {
    validate_tag_type(ifd, tag)?;
    crate::tiff_image::integers(ifd, tag)
}

fn integer(ifd: &IFD, tag: u16, default: Option<u32>) -> Result<u32> {
    match integers(ifd, tag)? {
        Some(values) if values.len() == 1 => Ok(values[0]),
        None => default.with_context(|| format!("Missing saved patch image TIFF tag {tag}")),
        _ => bail!("Invalid saved patch image TIFF tag {tag}"),
    }
}

fn validate_layout(
    ifd: &mut IFD,
    file_size: usize,
    width: u32,
    height: u32,
    channels: u32,
) -> Result<()> {
    let (offset_tag, size_tag, count, decoded_pixels) = if ifd.has_entry(TILE_OFFSETS) {
        ensure!(
            !ifd.has_entry(STRIP_OFFSETS),
            "Saved patch image cannot contain both tile and strip data"
        );
        let tile_width = integer(ifd, TILE_WIDTH, None)?;
        let tile_height = integer(ifd, TILE_HEIGHT, None)?;
        ensure!(
            tile_width > 0 && tile_height > 0,
            "Invalid saved patch image tile dimensions"
        );
        let columns = u64::from(width.div_ceil(tile_width));
        let rows = u64::from(height.div_ceil(tile_height));
        let count = columns * rows;
        let padded_width = columns * u64::from(tile_width);
        let padded_height = rows * u64::from(tile_height);
        let padded_pixels = padded_width
            .checked_mul(padded_height)
            .context("Saved patch image tile dimensions are too large")?;
        (TILE_OFFSETS, TILE_BYTE_COUNTS, count, padded_pixels)
    } else {
        let rows = integer(ifd, ROWS_PER_STRIP, Some(height))?;
        ensure!(rows > 0, "Invalid saved patch image strip dimensions");
        (
            STRIP_OFFSETS,
            STRIP_BYTE_COUNTS,
            u64::from(height.div_ceil(rows)),
            u64::from(width) * u64::from(height),
        )
    };
    // Bound the allocation that the TIFF decoder can make, including edge
    // tile padding. A corrupt tile must not turn a small patch into an
    // enormous image allocation.
    let pixel_count = u64::from(width) * u64::from(height);
    ensure!(
        decoded_pixels <= pixel_count.max(1024 * 1024).saturating_mul(4)
            && decoded_pixels
                .checked_mul(u64::from(channels) * 2)
                .is_some_and(|bytes| bytes <= isize::MAX as u64),
        "Saved patch image tile dimensions are too large"
    );
    for tag in [offset_tag, size_tag] {
        validate_tag_type(ifd, tag)?;
        normalize_storage(ifd, tag)?;
    }
    let offsets =
        storage_values(ifd, offset_tag).context("Missing saved patch image data offsets")?;
    let sizes =
        storage_values(ifd, size_tag).context("Missing saved patch image data byte counts")?;
    ensure!(
        offsets.len() as u64 == count && sizes.len() == offsets.len(),
        "Mismatched saved patch image strip or tile count"
    );
    ensure!(
        offsets.iter().zip(sizes).all(|(&offset, &size)| {
            offset >= 8 && size > 0 && u64::from(offset) + u64::from(size) <= file_size as u64
        }),
        "Saved patch image strip or tile data is outside its TIFF block"
    );

    Ok(())
}

fn decode_image(
    bytes: &[u8],
    [width, height]: [u32; 2],
    channels: u32,
    bits: u32,
) -> Result<Vec<u16>> {
    // The DNG SDK's version-one ImageTable starts with four little-endian
    // words: type (2), version (1), and the signed top/left image origin.
    // Lightroom stores these patch images at a zero local origin, followed
    // by a complete TIFF whose data offsets are relative to its own header.
    let tiff = bytes
        .strip_prefix(&[2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
        .context("Unsupported saved patch image table type, version or origin")?;
    validate_image_table_tiff(tiff).context("Invalid saved patch image TIFF")?;
    let mut ifd = IFD::new_root_with_correction(&mut Cursor::new(tiff), 0, 0, 0, 1, &[])
        .context("Cannot read saved patch image TIFF directory")?;

    ensure!(
        integer(&ifd, WIDTH, None)? == width && integer(&ifd, HEIGHT, None)? == height,
        "Embedded saved patch image dimensions differ from its saved target"
    );
    ensure!(
        integer(&ifd, SAMPLES, None)? == channels
            && integer(&ifd, PHOTOMETRIC, None)? == if channels == 3 { 2 } else { 1 }
            && integer(&ifd, PLANAR, Some(1))? == 1,
        "Expected an interleaved saved patch RGB image or grayscale alpha mask"
    );
    let sample_bits = integers(&ifd, BITS)?.context("Missing saved patch image bit depth")?;
    ensure!(
        sample_bits.len() == channels as usize && sample_bits.iter().all(|&b| b == bits),
        "Unexpected saved patch image bit depth"
    );
    let sample_format = integers(&ifd, SAMPLE_FORMAT)?.unwrap_or_else(|| vec![1]);
    ensure!(
        (sample_format.len() == 1 || sample_format.len() == channels as usize)
            && sample_format.iter().all(|&kind| kind == 1),
        "Expected unsigned integer saved patch image samples"
    );
    let compression = integer(&ifd, COMPRESSION, Some(1))?;
    ensure!(
        compression == 1 || compression == JPEG_XL,
        "Unsupported saved patch image TIFF compression {compression}"
    );
    ensure!(
        !ifd.has_entry(LINEARIZATION)
            && integer(&ifd, 50975, Some(1))? == 1
            && integer(&ifd, 52547, Some(1))? == 1,
        "Unsupported saved patch image linearization or sample interleaving"
    );
    validate_layout(&mut ifd, tiff.len(), width, height, channels)?;
    let expected_samples = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(channels as usize))
        .context("Saved patch image dimensions are too large")?;

    let source = RawSource::new_from_slice(tiff);
    // Rawler's JPEG XL reader asserts bit depths and decoded line lengths.
    // Treat malformed codec data as a decoding error instead of crashing.
    let samples = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decode_unsigned(&ifd, &source)
    }))
    .map_err(|_| anyhow::anyhow!("Invalid saved patch image codec data"))?
    .context("Cannot decode saved patch image samples")?;
    ensure!(
        samples.len() == expected_samples,
        "Unexpected decoded saved patch image sample count"
    );
    Ok(samples)
}

/// Check the referenced images before committing imported settings.
pub(crate) fn validate_saved_patch(reader: &mut BigTableReader, patch: &SavedPatch) -> Result<()> {
    patch.validate()?;
    let [left, top, right, bottom] = patch.target;
    let dimensions = [right - left, bottom - top];
    decode_image(&reader.read_block(&patch.patch_digest)?, dimensions, 3, 16)
        .context("Invalid saved RGB patch")?;
    if let PatchMask::Embedded { digest } = &patch.mask {
        let bytes = reader.read_block(digest)?;
        let alpha =
            decode_image(&bytes, dimensions, 1, 8).context("Invalid saved patch alpha mask")?;
        ensure!(
            alpha.iter().all(|&value| value <= 255),
            "Invalid saved patch alpha mask samples"
        );
    }
    Ok(())
}

#[cfg(test)]
fn fixture_with_samples(rgb: [u16; 3], alpha: Option<u8>) -> (tempfile::NamedTempFile, SavedPatch) {
    let rgb = rgb
        .into_iter()
        .flat_map(u16::to_ne_bytes)
        .collect::<Vec<_>>();
    fixture_with_image_data(&rgb, alpha.as_ref().map(std::slice::from_ref), 1)
}

#[cfg(test)]
fn fixture_with_image_data(
    rgb: &[u8],
    alpha: Option<&[u8]>,
    compression: u16,
) -> (tempfile::NamedTempFile, SavedPatch) {
    use rawler::formats::tiff::writer::TiffWriter;

    fn image_block(data: &[u8], channels: u16, bits: u16, compression: u16) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        let mut writer = TiffWriter::new(&mut bytes).unwrap();
        let offset = writer.write_data(data).unwrap();
        let mut ifd = writer.new_directory();
        ifd.add_value(WIDTH, Value::Long(vec![1]));
        ifd.add_value(HEIGHT, Value::Long(vec![1]));
        ifd.add_value(BITS, Value::Short(vec![bits; channels as usize]));
        ifd.add_value(COMPRESSION, Value::Short(vec![compression]));
        let photometric = if channels == 3 { 2 } else { 1 };
        ifd.add_value(PHOTOMETRIC, Value::Short(vec![photometric]));
        ifd.add_value(TILE_WIDTH, Value::Long(vec![1]));
        ifd.add_value(TILE_HEIGHT, Value::Long(vec![1]));
        ifd.add_value(TILE_OFFSETS, Value::Long(vec![offset]));
        ifd.add_value(TILE_BYTE_COUNTS, Value::Long(vec![data.len() as u32]));
        ifd.add_value(SAMPLES, Value::Short(vec![channels]));
        ifd.add_value(PLANAR, Value::Short(vec![1]));
        writer.build(ifd).unwrap();
        let mut block = vec![2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        block.extend(bytes.into_inner());
        block
    }

    let patch = image_block(rgb, 3, 16, compression);
    let mut file = tempfile::NamedTempFile::new().unwrap();
    let mut writer = TiffWriter::new(file.as_file_mut()).unwrap();
    let patch_offset = writer.write_data(&patch).unwrap();
    let mut digests = vec![0x12u8; 16];
    let mut offsets = vec![patch_offset];
    let mut sizes = vec![patch.len() as u32];
    let mask = match alpha {
        Some(alpha) => {
            let mask = image_block(alpha, 1, 8, compression);
            digests.extend([0x34u8; 16]);
            offsets.push(writer.write_data(&mask).unwrap());
            sizes.push(mask.len() as u32);
            PatchMask::Embedded {
                digest: "34".repeat(16),
            }
        }
        None => PatchMask::Geometry {
            geometry: model::settings::RetouchMask::Ellipse {
                destination: [0.625, 0.5],
                radius: [0.1; 2],
            },
        },
    };
    let image_data = [0u8; 4 * 3 * 2];
    let image_offset = writer.write_data(&image_data).unwrap();
    let mut ifd = writer.new_directory();
    ifd.add_value(WIDTH, Value::Long(vec![4]));
    ifd.add_value(HEIGHT, Value::Long(vec![1]));
    ifd.add_value(BITS, Value::Short(vec![16; 3]));
    ifd.add_value(COMPRESSION, Value::Short(vec![1]));
    ifd.add_value(PHOTOMETRIC, Value::Short(vec![2]));
    ifd.add_value(STRIP_OFFSETS, Value::Long(vec![image_offset]));
    ifd.add_value(SAMPLES, Value::Short(vec![3]));
    ifd.add_value(ROWS_PER_STRIP, Value::Long(vec![1]));
    ifd.add_value(
        STRIP_BYTE_COUNTS,
        Value::Long(vec![image_data.len() as u32]),
    );
    ifd.add_value(PLANAR, Value::Short(vec![1]));
    ifd.add_value(52540u16, Value::Byte(digests));
    ifd.add_value(52541u16, Value::Long(offsets));
    ifd.add_value(52542u16, Value::Long(sizes));
    writer.build(ifd).unwrap();
    (
        file,
        SavedPatch {
            patch_digest: "12".repeat(16),
            mask,
            target: [2, 0, 3, 1],
            linear_rgb_ranges: [[0.0, 1.0]; 3],
            transfer_function: PatchTransferFunction::Srgb,
            opacity: 1.0,
        },
    )
}

#[cfg(test)]
pub(crate) fn fixture() -> (tempfile::NamedTempFile, SavedPatch) {
    fixture_with_samples([65535; 3], Some(255))
}

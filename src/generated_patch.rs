//! Decode generated retouch images from DNG BigTable data and composite
//! them in the original scanner's linear RGB space.

use std::{io::Cursor, path::Path};

use anyhow::{Context, Result, bail, ensure};
use image::Rgb32FImage;
use rawler::{
    RawImageData,
    decoders::plain_image_from_ifd,
    formats::tiff::{IFD, Value},
    rawsource::RawSource,
};

use crate::{
    color::srgb_decode,
    settings::{GeneratedPatch, PatchGamma},
    tiff_xmp::{read_bigtable_blocks, validate_image_table_tiff},
};

const WIDTH: u16 = 256;
const HEIGHT: u16 = 257;
const BITS: u16 = 258;
const COMPRESSION: u16 = 259;
const PHOTOMETRIC: u16 = 262;
const STRIP_OFFSETS: u16 = 273;
const SAMPLES: u16 = 277;
const ROWS_PER_STRIP: u16 = 278;
const STRIP_BYTE_COUNTS: u16 = 279;
const PLANAR: u16 = 284;
const TILE_WIDTH: u16 = 322;
const TILE_HEIGHT: u16 = 323;
const TILE_OFFSETS: u16 = 324;
const TILE_BYTE_COUNTS: u16 = 325;
const SAMPLE_FORMAT: u16 = 339;
const JPEG_XL: u32 = 52546;

fn integers(ifd: &IFD, tag: u16) -> Result<Option<Vec<u32>>> {
    let Some(entry) = ifd.get_entry(tag) else {
        return Ok(None);
    };
    match &entry.value {
        Value::Short(values) => Ok(Some(values.iter().copied().map(u32::from).collect())),
        Value::Long(values) => Ok(Some(values.clone())),
        _ => bail!("Invalid generated image TIFF tag {tag}"),
    }
}

fn integer(ifd: &IFD, tag: u16, default: Option<u32>) -> Result<u32> {
    match integers(ifd, tag)? {
        Some(values) if values.len() == 1 => Ok(values[0]),
        None => default.with_context(|| format!("Missing generated image TIFF tag {tag}")),
        _ => bail!("Invalid generated image TIFF tag {tag}"),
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
            "Generated image cannot contain both tile and strip data"
        );
        let tile_width = integer(ifd, TILE_WIDTH, None)?;
        let tile_height = integer(ifd, TILE_HEIGHT, None)?;
        ensure!(
            tile_width > 0 && tile_height > 0,
            "Invalid generated image tile dimensions"
        );
        let columns = u64::from(width.div_ceil(tile_width));
        let rows = u64::from(height.div_ceil(tile_height));
        let count = columns * rows;
        let padded_width = columns * u64::from(tile_width);
        let padded_height = rows * u64::from(tile_height);
        let padded_pixels = padded_width
            .checked_mul(padded_height)
            .context("Generated image tile dimensions are too large")?;
        (TILE_OFFSETS, TILE_BYTE_COUNTS, count, padded_pixels)
    } else {
        let rows = integer(ifd, ROWS_PER_STRIP, Some(height))?;
        ensure!(rows > 0, "Invalid generated image strip dimensions");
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
        "Generated image tile dimensions are too large"
    );
    let offsets = integers(ifd, offset_tag)?.context("Missing generated image data offsets")?;
    let sizes = integers(ifd, size_tag)?.context("Missing generated image data byte counts")?;
    ensure!(
        offsets.len() as u64 == count && sizes.len() == offsets.len(),
        "Mismatched generated image strip or tile count"
    );
    ensure!(
        offsets.iter().zip(&sizes).all(|(&offset, &size)| {
            offset >= 8 && size > 0 && u64::from(offset) + u64::from(size) <= file_size as u64
        }),
        "Generated image strip or tile data is outside its TIFF block"
    );

    // TIFF permits both SHORT and LONG. Rawler's storage reader expects LONG.
    ifd.entries.get_mut(&offset_tag).unwrap().value = Value::Long(offsets);
    ifd.entries.get_mut(&size_tag).unwrap().value = Value::Long(sizes);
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
        .context("Unsupported generated image table type, version or origin")?;
    validate_image_table_tiff(tiff).context("Invalid generated image TIFF")?;
    let mut ifd = IFD::new_root_with_correction(&mut Cursor::new(tiff), 0, 0, 0, 1, &[])
        .context("Cannot read generated image TIFF directory")?;

    ensure!(
        integer(&ifd, WIDTH, None)? == width && integer(&ifd, HEIGHT, None)? == height,
        "Embedded generated image dimensions differ from its saved target"
    );
    ensure!(
        integer(&ifd, SAMPLES, None)? == channels
            && integer(&ifd, PHOTOMETRIC, None)? == if channels == 3 { 2 } else { 1 }
            && integer(&ifd, PLANAR, Some(1))? == 1,
        "Expected an interleaved generated RGB image or grayscale alpha mask"
    );
    let sample_bits = integers(&ifd, BITS)?.context("Missing generated image bit depth")?;
    ensure!(
        sample_bits.len() == channels as usize && sample_bits.iter().all(|&b| b == bits),
        "Unexpected generated image bit depth"
    );
    let sample_format = integers(&ifd, SAMPLE_FORMAT)?.unwrap_or_else(|| vec![1]);
    ensure!(
        (sample_format.len() == 1 || sample_format.len() == channels as usize)
            && sample_format.iter().all(|&kind| kind == 1),
        "Expected unsigned integer generated image samples"
    );
    let compression = integer(&ifd, COMPRESSION, Some(1))?;
    ensure!(
        compression == 1 || compression == JPEG_XL,
        "Unsupported generated image TIFF compression {compression}"
    );
    ensure!(
        !ifd.has_entry(50712u16)
            && integer(&ifd, 50975, Some(1))? == 1
            && integer(&ifd, 52547, Some(1))? == 1,
        "Unsupported generated image linearization or sample interleaving"
    );
    validate_layout(&mut ifd, tiff.len(), width, height, channels)?;
    let expected_samples = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(channels as usize))
        .context("Generated image dimensions are too large")?;

    let source = RawSource::new_from_slice(tiff);
    // Rawler's JPEG XL reader asserts bit depths and decoded line lengths.
    // Treat malformed codec data as a decoding error instead of crashing.
    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        plain_image_from_ifd(&ifd, &source)
    }))
    .map_err(|_| anyhow::anyhow!("Invalid generated image codec data"))?
    .context("Cannot decode generated image samples")?;
    let RawImageData::Integer(samples) = decoded else {
        bail!("Expected integer generated image samples");
    };
    ensure!(
        samples.len() == expected_samples,
        "Unexpected decoded generated image sample count"
    );
    Ok(samples)
}

fn load_patch(path: &Path, patch: &GeneratedPatch) -> Result<(Vec<u16>, Vec<u16>)> {
    patch.validate()?;
    let [left, top, right, bottom] = patch.target;
    let dimensions = [right - left, bottom - top];
    let data = read_bigtable_blocks(path, &[&patch.patch_digest, &patch.mask_digest])?;
    let rgb = decode_image(&data[0], dimensions, 3, 16).context("Invalid generated RGB patch")?;
    let mask = decode_image(&data[1], dimensions, 1, 8).context("Invalid generated alpha mask")?;
    ensure!(
        mask.iter().all(|&value| value <= 255),
        "Invalid generated alpha mask samples"
    );
    Ok((rgb, mask))
}

/// Check the referenced images before committing imported settings.
pub(crate) fn validate_generated_patch(path: &Path, patch: &GeneratedPatch) -> Result<()> {
    load_patch(path, patch)?;
    Ok(())
}

/// Blend saved replacement pixels into the current uncropped scanner
/// image. Later retouch operations can sample the completed result.
pub(crate) fn apply_generated_patch(
    scan: &mut Rgb32FImage,
    path: &Path,
    patch: &GeneratedPatch,
) -> Result<()> {
    patch.validate()?;
    let [left, top, right, bottom] = patch.target;
    ensure!(
        right <= scan.width() && bottom <= scan.height(),
        "Generated patch target extends beyond the scanner image"
    );
    let (rgb, mask) = load_patch(path, patch)?;
    let width = (right - left) as usize;
    for (index, (encoded, alpha)) in rgb.chunks_exact(3).zip(mask).enumerate() {
        let weight = f64::from(alpha) / 255.0 * patch.opacity;
        if weight == 0.0 {
            continue;
        }
        let x = left + (index % width) as u32;
        let y = top + (index / width) as u32;
        let pixel = scan.get_pixel_mut(x, y);
        for channel in 0..3 {
            let value = f64::from(encoded[channel]) / 65535.0;
            let linear = match patch.gamma {
                PatchGamma::Linear => value,
                PatchGamma::Srgb => srgb_decode(value),
            };
            let [low, high] = patch.remap[channel];
            let replacement = (low * (1.0 - linear) + high * linear).clamp(0.0, 1.0);
            pixel[channel] =
                (f64::from(pixel[channel]) * (1.0 - weight) + replacement * weight) as f32;
        }
    }
    Ok(())
}

#[cfg(test)]
fn fixture_with_samples(rgb: [u16; 3], alpha: u8) -> (tempfile::NamedTempFile, GeneratedPatch) {
    let rgb = rgb
        .into_iter()
        .flat_map(u16::to_ne_bytes)
        .collect::<Vec<_>>();
    fixture_with_image_data(&rgb, &[alpha], 1)
}

#[cfg(test)]
fn fixture_with_image_data(
    rgb: &[u8],
    alpha: &[u8],
    compression: u16,
) -> (tempfile::NamedTempFile, GeneratedPatch) {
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
    let mask = image_block(alpha, 1, 8, compression);
    let mut file = tempfile::NamedTempFile::new().unwrap();
    let mut writer = TiffWriter::new(file.as_file_mut()).unwrap();
    let patch_offset = writer.write_data(&patch).unwrap();
    let mask_offset = writer.write_data(&mask).unwrap();
    let scan_data = [0u8; 4 * 3 * 2];
    let scan_offset = writer.write_data(&scan_data).unwrap();
    let mut ifd = writer.new_directory();
    ifd.add_value(WIDTH, Value::Long(vec![4]));
    ifd.add_value(HEIGHT, Value::Long(vec![1]));
    ifd.add_value(BITS, Value::Short(vec![16; 3]));
    ifd.add_value(COMPRESSION, Value::Short(vec![1]));
    ifd.add_value(PHOTOMETRIC, Value::Short(vec![2]));
    ifd.add_value(STRIP_OFFSETS, Value::Long(vec![scan_offset]));
    ifd.add_value(SAMPLES, Value::Short(vec![3]));
    ifd.add_value(ROWS_PER_STRIP, Value::Long(vec![1]));
    ifd.add_value(STRIP_BYTE_COUNTS, Value::Long(vec![scan_data.len() as u32]));
    ifd.add_value(PLANAR, Value::Short(vec![1]));
    ifd.add_value(52540u16, Value::Byte([[0x12u8; 16], [0x34u8; 16]].concat()));
    ifd.add_value(52541u16, Value::Long(vec![patch_offset, mask_offset]));
    ifd.add_value(
        52542u16,
        Value::Long(vec![patch.len() as u32, mask.len() as u32]),
    );
    writer.build(ifd).unwrap();
    (
        file,
        GeneratedPatch {
            patch_digest: "12".repeat(16),
            mask_digest: "34".repeat(16),
            target: [2, 0, 3, 1],
            remap: [[0.0, 1.0]; 3],
            gamma: PatchGamma::Srgb,
            opacity: 1.0,
        },
    )
}

#[cfg(test)]
pub(crate) fn fixture() -> (tempfile::NamedTempFile, GeneratedPatch) {
    fixture_with_samples([65535; 3], 255)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn original_bigtable_images_are_used_to_blend_only_the_patch_target() {
        let (file, patch) = fixture();
        let mut scan = Rgb32FImage::from_pixel(4, 1, Rgb([0.25; 3]));
        validate_generated_patch(file.path(), &patch).unwrap();
        apply_generated_patch(&mut scan, file.path(), &patch).unwrap();
        assert_eq!(*scan.get_pixel(2, 0), Rgb([1.0; 3]));
        for x in [0, 1, 3] {
            assert_eq!(*scan.get_pixel(x, 0), Rgb([0.25; 3]));
        }
    }

    #[test]
    fn linearizes_patch_rgb_before_remapping_and_alpha_blending() {
        let (file, mut patch) = fixture_with_samples([32768, 16384, 65535], 128);
        patch.opacity = 0.5;
        patch.remap = [[0.2, 0.7], [0.1, 0.5], [0.0, 0.8]];
        let mut scan = Rgb32FImage::from_pixel(4, 1, Rgb([0.25; 3]));
        apply_generated_patch(&mut scan, file.path(), &patch).unwrap();
        let alpha = 128.0 / 255.0 * 0.5;
        let expected = [
            0.2 + 0.5 * srgb_decode(32768.0 / 65535.0),
            0.1 + 0.4 * srgb_decode(16384.0 / 65535.0),
            0.8,
        ];
        for (actual, expected) in scan.get_pixel(2, 0).0.into_iter().zip(expected) {
            assert!((f64::from(actual) - (0.25 * (1.0 - alpha) + expected * alpha)).abs() < 1e-6);
        }
    }

    #[test]
    fn decodes_tiled_jpeg_xl_patch_and_alpha_data() {
        // Lossless one-pixel JPEG XL codestreams synthesized by imagecodecs
        // from an RGB16 pixel [32768, 16384, 65535] and a Gray8 pixel [128].
        let rgb = [
            255, 10, 0, 16, 252, 0, 20, 45, 2, 8, 0, 1, 0, 60, 0, 75, 24, 139, 21, 146, 88, 63,
            254, 3, 224, 255, 251, 127, 255, 7,
        ];
        let mask = [
            255, 10, 0, 16, 16, 20, 55, 2, 8, 0, 1, 0, 36, 0, 75, 24, 139, 21, 194, 73, 228, 0, 0,
        ];
        let (file, patch) = fixture_with_image_data(&rgb, &mask, JPEG_XL as u16);
        let (decoded_rgb, decoded_mask) = load_patch(file.path(), &patch).unwrap();
        assert_eq!(decoded_rgb, [32768, 16384, 65535]);
        assert_eq!(decoded_mask, [128]);
    }

    #[test]
    fn rejects_missing_or_incompatible_patch_images_before_modifying_pixels() {
        let (file, patch) = fixture();
        let original = Rgb32FImage::from_pixel(4, 1, Rgb([0.25; 3]));
        for invalid in [
            GeneratedPatch {
                patch_digest: "00".repeat(16),
                ..patch.clone()
            },
            GeneratedPatch {
                mask_digest: patch.patch_digest.clone(),
                ..patch.clone()
            },
            GeneratedPatch {
                target: [2, 0, 4, 1],
                ..patch.clone()
            },
            GeneratedPatch {
                target: [4, 0, 5, 1],
                ..patch.clone()
            },
        ] {
            let mut scan = original.clone();
            assert!(apply_generated_patch(&mut scan, file.path(), &invalid).is_err());
            assert_eq!(scan, original);
        }
    }
}

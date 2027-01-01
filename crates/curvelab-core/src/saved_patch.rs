//! Decode saved retouch images from DNG BigTable data and composite
//! them in the original image’s linear RGB space.

use std::io::Cursor;

use anyhow::{Context, Result, bail, ensure};
use image::Rgb32FImage;
use rawler::{
    formats::tiff::{IFD, Value},
    rawsource::RawSource,
};

use crate::{
    retouch::RasterMask,
    tiff_image::{
        BITS, COMPRESSION, HEIGHT, LINEARIZATION, PHOTOMETRIC, PLANAR, ROWS_PER_STRIP,
        SAMPLE_FORMAT, SAMPLES, STRIP_BYTE_COUNTS, STRIP_OFFSETS, TILE_BYTE_COUNTS, TILE_HEIGHT,
        TILE_OFFSETS, TILE_WIDTH, WIDTH, decode_unsigned, normalize_storage, storage_values,
    },
};
use dng_tiff::{BigTableReader, validate_image_table_tiff};
use model::{
    color::srgb_decode,
    settings::{PatchMask, PatchTransferFunction, SavedPatch},
};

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

fn load_patch(
    reader: &mut BigTableReader,
    patch: &SavedPatch,
) -> Result<(Vec<u16>, Option<Vec<u16>>)> {
    let [left, top, right, bottom] = patch.target;
    let dimensions = [right - left, bottom - top];
    let rgb = decode_image(&reader.read_block(&patch.patch_digest)?, dimensions, 3, 16)
        .context("Invalid saved RGB patch")?;
    let mask = match &patch.mask {
        PatchMask::Geometry { .. } => None,
        PatchMask::Embedded { digest } => {
            let bytes = reader.read_block(digest)?;
            let alpha =
                decode_image(&bytes, dimensions, 1, 8).context("Invalid saved patch alpha mask")?;
            ensure!(
                alpha.iter().all(|&value| value <= 255),
                "Invalid saved patch alpha mask samples"
            );
            Some(alpha)
        }
    };
    Ok((rgb, mask))
}

/// Check the referenced images before committing imported settings.
pub(crate) fn validate_saved_patch(reader: &mut BigTableReader, patch: &SavedPatch) -> Result<()> {
    patch.validate()?;
    load_patch(reader, patch)?;
    Ok(())
}

/// Blend saved replacement pixels into the current uncropped image.
/// Later retouch operations can sample the completed result.
pub(crate) fn apply_saved_patch(
    image: &mut Rgb32FImage,
    reader: &mut BigTableReader,
    patch: &SavedPatch,
) -> Result<()> {
    let [_, _, right, bottom] = patch.target;
    ensure!(
        right <= image.width() && bottom <= image.height(),
        "Saved patch target extends beyond the input image"
    );
    let (rgb, mask) = load_patch(reader, patch)?;
    match &patch.mask {
        PatchMask::Embedded { .. } => blend_patch(
            image,
            patch,
            &rgb,
            mask.context("Missing saved patch alpha mask")?
                .into_iter()
                .map(|alpha| f64::from(alpha) / 255.0),
        ),
        PatchMask::Geometry { geometry } => {
            // A non-generative Remove patch already includes its feathered
            // transition. The hard mask limits replacement to the brush or
            // ellipse support without applying the feather a second time.
            let mask = RasterMask::new(geometry, image.width(), image.height());
            blend_patch(image, patch, &rgb, mask.weights(patch.target, 0.0, 1.0));
        }
    }
    Ok(())
}

fn blend_patch(
    image: &mut Rgb32FImage,
    patch: &SavedPatch,
    rgb: &[u16],
    mask: impl IntoIterator<Item = f64>,
) {
    let [left, top, right, _] = patch.target;
    let width = (right - left) as usize;
    for (index, (encoded, alpha)) in rgb.chunks_exact(3).zip(mask).enumerate() {
        let weight = alpha * patch.opacity;
        if weight == 0.0 {
            continue;
        }
        let x = left + (index % width) as u32;
        let y = top + (index / width) as u32;
        let pixel = image.get_pixel_mut(x, y);
        for channel in 0..3 {
            let value = f64::from(encoded[channel]) / 65535.0;
            let linear = match patch.transfer_function {
                PatchTransferFunction::Linear => value,
                PatchTransferFunction::Srgb => srgb_decode(value),
            };
            let [low, high] = patch.linear_rgb_ranges[channel];
            let replacement = (low * (1.0 - linear) + high * linear).clamp(0.0, 1.0);
            pixel[channel] =
                (f64::from(pixel[channel]) * (1.0 - weight) + replacement * weight) as f32;
        }
    }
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

#[cfg(test)]
pub(crate) fn geometry_fixture() -> (tempfile::NamedTempFile, SavedPatch) {
    fixture_with_samples([65535; 3], None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn multiple_saved_patches_share_the_index_and_apply_in_order() {
        use crate::retouch::apply_retouches;
        use dng_tiff::merge_bigtable_blocks;
        use model::settings::RetouchOperation;

        let (file, first) = fixture();
        let (other, mut second) = fixture_with_samples([0; 3], None);
        let payload = BigTableReader::open(other.path())
            .unwrap()
            .read_block(&second.patch_digest)
            .unwrap();
        second.patch_digest = "56".repeat(16);
        merge_bigtable_blocks(file.path(), &[(second.patch_digest.clone(), payload)]).unwrap();
        let mut image = Rgb32FImage::from_pixel(4, 1, Rgb([0.25; 3]));
        let operations = [
            RetouchOperation::Patch(first),
            RetouchOperation::Patch(second),
        ];
        apply_retouches(&mut image, &operations, Some(file.path())).unwrap();
        assert_eq!(*image.get_pixel(2, 0), Rgb([0.0; 3]));
    }

    #[test]
    fn original_bigtable_images_are_used_to_blend_only_the_patch_target() {
        let (file, patch) = fixture();
        let mut image = Rgb32FImage::from_pixel(4, 1, Rgb([0.25; 3]));
        validate_saved_patch(&mut BigTableReader::open(file.path()).unwrap(), &patch).unwrap();
        apply_saved_patch(
            &mut image,
            &mut BigTableReader::open(file.path()).unwrap(),
            &patch,
        )
        .unwrap();
        assert_eq!(*image.get_pixel(2, 0), Rgb([1.0; 3]));
        for x in [0, 1, 3] {
            assert_eq!(*image.get_pixel(x, 0), Rgb([0.25; 3]));
        }
    }

    #[test]
    fn linearizes_patch_rgb_before_remapping_and_alpha_blending() {
        let (file, mut patch) = fixture_with_samples([32768, 16384, 65535], Some(128));
        patch.opacity = 0.5;
        patch.linear_rgb_ranges = [[0.2, 0.7], [0.1, 0.5], [0.0, 0.8]];
        let mut image = Rgb32FImage::from_pixel(4, 1, Rgb([0.25; 3]));
        apply_saved_patch(
            &mut image,
            &mut BigTableReader::open(file.path()).unwrap(),
            &patch,
        )
        .unwrap();
        let alpha = 128.0 / 255.0 * 0.5;
        let expected = [
            0.2 + 0.5 * srgb_decode(32768.0 / 65535.0),
            0.1 + 0.4 * srgb_decode(16384.0 / 65535.0),
            0.8,
        ];
        for (actual, expected) in image.get_pixel(2, 0).0.into_iter().zip(expected) {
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
        let (file, patch) = fixture_with_image_data(&rgb, Some(&mask), JPEG_XL as u16);
        let (decoded_rgb, decoded_mask) =
            load_patch(&mut BigTableReader::open(file.path()).unwrap(), &patch).unwrap();
        assert_eq!(decoded_rgb, [32768, 16384, 65535]);
        assert_eq!(decoded_mask.unwrap(), [128]);
    }

    #[test]
    fn geometry_masks_apply_a_saved_patch_without_an_alpha_image() {
        use model::settings::RetouchMask;

        let (file, mut patch) = geometry_fixture();
        let original = Rgb32FImage::from_pixel(4, 1, Rgb([0.25; 3]));
        patch.opacity = 0.5;
        for geometry in [
            RetouchMask::Ellipse {
                destination: [0.625, 0.5],
                radius: [0.1; 2],
            },
            RetouchMask::Brush {
                dabs: vec![[0.6, 0.5], [0.65, 0.5]],
                radius: 0.1,
            },
        ] {
            patch.mask = PatchMask::Geometry { geometry };
            assert!(
                load_patch(&mut BigTableReader::open(file.path()).unwrap(), &patch)
                    .unwrap()
                    .1
                    .is_none()
            );
            let mut image = original.clone();
            apply_saved_patch(
                &mut image,
                &mut BigTableReader::open(file.path()).unwrap(),
                &patch,
            )
            .unwrap();
            assert_eq!(*image.get_pixel(2, 0), Rgb([0.625; 3]));
            for x in [0, 1, 3] {
                assert_eq!(image.get_pixel(x, 0), original.get_pixel(x, 0));
            }
        }

        patch.mask = PatchMask::Geometry {
            geometry: RetouchMask::Ellipse {
                destination: [0.375, 0.5],
                radius: [0.1; 2],
            },
        };
        let mut image = original.clone();
        apply_saved_patch(
            &mut image,
            &mut BigTableReader::open(file.path()).unwrap(),
            &patch,
        )
        .unwrap();
        assert_eq!(image, original);
    }

    #[test]
    fn rejects_missing_or_incompatible_patch_images_before_modifying_pixels() {
        let (file, patch) = fixture();
        let original = Rgb32FImage::from_pixel(4, 1, Rgb([0.25; 3]));
        for invalid in [
            SavedPatch {
                patch_digest: "00".repeat(16),
                ..patch.clone()
            },
            SavedPatch {
                mask: PatchMask::Embedded {
                    digest: patch.patch_digest.clone(),
                },
                ..patch.clone()
            },
            SavedPatch {
                target: [2, 0, 4, 1],
                ..patch.clone()
            },
            SavedPatch {
                target: [4, 0, 5, 1],
                ..patch.clone()
            },
        ] {
            let mut image = original.clone();
            assert!(
                apply_saved_patch(
                    &mut image,
                    &mut BigTableReader::open(file.path()).unwrap(),
                    &invalid
                )
                .is_err()
            );
            assert_eq!(image, original);
        }
    }
}

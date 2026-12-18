//! Decode stored scanner samples without camera color profiles or development edits.
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use image::Rgb32FImage;
use rawler::{
    RawImageData,
    decoders::plain_image_from_ifd,
    formats::tiff::{Entry, IFD, Value},
    rawsource::RawSource,
};
use rayon::prelude::*;

const BLACK_IS_ZERO: u32 = 1;
const RGB: u32 = 2;
const CFA: u32 = 32803;
const LINEAR_RAW: u32 = 34892;
const SUBFILE_TYPE: u16 = 254;
const WIDTH: u16 = 256;
const HEIGHT: u16 = 257;
const BITS: u16 = 258;
const PHOTOMETRIC: u16 = 262;
const SAMPLES: u16 = 277;
const PLANAR: u16 = 284;
const SAMPLE_FORMAT: u16 = 339;
const SUB_IFDS: u16 = 330;
const EXTRA_SAMPLES: u16 = 338;
const PLANE_COLOR: u16 = 50710;
const LINEARIZATION: u16 = 50712;
const BLACK_LEVEL: u16 = 50714;
const BLACK_DELTA_H: u16 = 50715;
const BLACK_DELTA_V: u16 = 50716;
const WHITE_LEVEL: u16 = 50717;
const ACTIVE_AREA: u16 = 50829;

fn integer(ifd: &IFD, tag: u16) -> Option<u32> {
    ifd.get_entry(tag)?.get_u32(0).ok().flatten()
}

fn numbers(ifd: &IFD, tag: u16) -> Result<Option<Vec<f32>>> {
    ifd.get_entry(tag)
        .map(|entry| {
            (0..entry.count() as usize)
                .map(|index| {
                    entry
                        .get_f32(index)
                        .ok()
                        .flatten()
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| anyhow!("Invalid DNG encoding tag {tag}"))
                })
                .collect()
        })
        .transpose()
}

fn integers(ifd: &IFD, tag: u16) -> Result<Option<Vec<u32>>> {
    ifd.get_entry(tag)
        .map(|entry| {
            (0..entry.count() as usize)
                .map(|index| {
                    entry
                        .get_u32(index)
                        .ok()
                        .flatten()
                        .ok_or_else(|| anyhow!("Invalid DNG encoding tag {tag}"))
                })
                .collect()
        })
        .transpose()
}

fn image_ifds<'a>(ifd: &'a IFD, result: &mut Vec<&'a IFD>) {
    // Traverse image directories only. EXIF, XMP, and camera information do not
    // participate in choosing the stored raw image.
    result.push(ifd);
    if let Some(subs) = ifd.sub.get(&SUB_IFDS) {
        for sub in subs {
            image_ifds(sub, result);
        }
    }
    for next in &ifd.chain {
        image_ifds(next, result);
    }
}

fn largest_raw(root: &IFD) -> Result<IFD> {
    let mut pages = Vec::new();
    image_ifds(root, &mut pages);
    pages
        .into_iter()
        .filter_map(|ifd| {
            if integer(ifd, SUBFILE_TYPE).unwrap_or(0) != 0 {
                return None;
            }
            let photometric = integer(ifd, PHOTOMETRIC)?;
            let priority = match photometric {
                LINEAR_RAW | CFA => 2,
                RGB if integer(ifd, BITS)? > 8 => 1,
                BLACK_IS_ZERO if integer(ifd, BITS)? > 8 && integer(ifd, SAMPLES)? == 1 => 1,
                _ => return None,
            };
            let pixels = u64::from(integer(ifd, WIDTH).unwrap_or(0))
                * u64::from(integer(ifd, HEIGHT).unwrap_or(0));
            (pixels > 0).then_some((ifd, (priority, pixels)))
        })
        .max_by_key(|(_, rank)| *rank)
        .map(|(ifd, _)| {
            let mut raw = ifd.clone();
            raw.chain.clear();
            raw.sub.clear();
            raw
        })
        .context("No full-resolution RGB, monochrome or LinearRaw image found in the DNG")
}

fn channels(ifd: &IFD, count: usize) -> Result<[usize; 3]> {
    let photometric = integer(ifd, PHOTOMETRIC);
    // One scanner sample is an intensity. The RGB image representation
    // carries that same value in each channel without a color transform.
    if count == 1 && matches!(photometric, Some(LINEAR_RAW | BLACK_IS_ZERO)) {
        return Ok([0, 0, 0]);
    }
    ensure!(count >= 3, "Expected monochrome or RGB scanner samples");
    if photometric == Some(RGB) {
        return Ok([0, 1, 2]);
    }
    let extra = ifd
        .get_entry(EXTRA_SAMPLES)
        .map_or(0, |entry| entry.count() as usize);
    if let Some(colors) = integers(ifd, PLANE_COLOR)? {
        ensure!(
            colors.len() == count || colors.len() + extra == count,
            "Cannot identify RGB channels in the LinearRaw image"
        );
        let mut indices = [0; 3];
        for (color, index) in indices.iter_mut().enumerate() {
            let matches: Vec<_> = colors
                .iter()
                .enumerate()
                .filter(|(_, c)| **c == color as u32)
                .collect();
            ensure!(
                matches.len() == 1,
                "Cannot identify RGB channels in the LinearRaw image"
            );
            *index = matches[0].0;
        }
        Ok(indices)
    } else {
        ensure!(
            count == 3 || extra == count - 3,
            "Cannot identify RGB channels in the LinearRaw image"
        );
        Ok([0, 1, 2])
    }
}

fn sample_levels(ifd: &IFD, count: usize, bits: u32) -> Result<(Vec<f32>, Vec<f32>)> {
    let mut black = numbers(ifd, BLACK_LEVEL)?.unwrap_or_else(|| vec![0.0]);
    let mut white = numbers(ifd, WHITE_LEVEL)?.unwrap_or_else(|| vec![((1u32 << bits) - 1) as f32]);
    for tag in [BLACK_DELTA_H, BLACK_DELTA_V] {
        if let Some(delta) = numbers(ifd, tag)? {
            ensure!(
                delta.iter().all(|value| *value == 0.0),
                "Spatially varying DNG black levels are unsupported"
            );
        }
    }
    if black.len() > count && black.len().is_multiple_of(count) {
        ensure!(
            black
                .chunks_exact(count)
                .all(|pattern| pattern == &black[..count]),
            "Spatially varying DNG black levels are unsupported"
        );
        black.truncate(count);
    }
    if black.len() == 1 {
        black.resize(count, black[0]);
    }
    if white.len() == 1 {
        white.resize(count, white[0]);
    }
    ensure!(
        black.len() == count && white.len() == count,
        "DNG sample levels do not match its channels"
    );
    ensure!(
        black.iter().zip(&white).all(|(b, w)| w > b),
        "Invalid DNG black or white levels"
    );
    Ok((black, white))
}

fn replace_tag(ifd: &mut IFD, tag: u16, value: Value) {
    ifd.entries.insert(
        tag,
        Entry {
            tag,
            value,
            embedded: None,
        },
    );
}

fn decode_samples(
    raw: &mut IFD,
    source: &RawSource,
    count: usize,
    pixels: usize,
) -> Result<Vec<u16>> {
    // Apply linearization ourselves so every sample gets its exact table value.
    raw.entries.remove(&LINEARIZATION);
    // TIFF permits SHORT and LONG strip/tile offsets and byte counts.
    for tag in [273, 279, 324, 325] {
        if let Some(values) = integers(raw, tag)? {
            ensure!(!values.is_empty(), "Empty DNG strip or tile table");
            replace_tag(raw, tag, Value::Long(values));
        }
    }
    let decode = |ifd: &IFD| -> Result<Vec<u16>> {
        match plain_image_from_ifd(ifd, source).context("Cannot decode scanner samples")? {
            RawImageData::Integer(data) => Ok(data),
            _ => bail!("Expected unsigned integer scanner samples"),
        }
    };
    match integer(raw, PLANAR).unwrap_or(1) {
        1 => {
            let data = decode(raw)?;
            ensure!(
                data.len() == pixels * count,
                "Unexpected scanner sample count"
            );
            Ok(data)
        }
        2 => {
            // Decode each separate plane through the same strip/tile decoder.
            let tags = if raw.has_entry(324u16) {
                [324, 325]
            } else {
                [273, 279]
            };
            let mut plane = raw.clone();
            replace_tag(&mut plane, SAMPLES, Value::Short(vec![1]));
            replace_tag(&mut plane, PLANAR, Value::Short(vec![1]));
            let mut interleaved = vec![0; pixels * count];
            for channel in 0..count {
                for tag in tags {
                    let values = integers(raw, tag)?.context("Missing planar sample offsets")?;
                    ensure!(
                        values.len().is_multiple_of(count),
                        "Invalid planar sample offsets"
                    );
                    let length = values.len() / count;
                    replace_tag(
                        &mut plane,
                        tag,
                        Value::Long(values[channel * length..(channel + 1) * length].to_vec()),
                    );
                }
                let data = decode(&plane)?;
                ensure!(data.len() == pixels, "Unexpected scanner plane size");
                interleaved
                    .par_chunks_exact_mut(count)
                    .zip(data)
                    .for_each(|(pixel, sample)| pixel[channel] = sample);
            }
            Ok(interleaved)
        }
        _ => bail!("Invalid DNG planar configuration"),
    }
}

pub fn load_dng(path: &Path) -> Result<Rgb32FImage> {
    let source = RawSource::new(path)?;
    decode_source(&source)
}

fn raw_directory(source: &RawSource) -> Result<IFD> {
    let root = IFD::new_root_with_correction(&mut source.reader(), 0, 0, 0, 0, &[SUB_IFDS])
        .context("Cannot read scanner TIFF directories")?;
    largest_raw(&root)
}

fn active_area(raw: &IFD, width: u32, height: u32) -> Result<[u32; 4]> {
    let area = integers(raw, ACTIVE_AREA)?.unwrap_or_else(|| vec![0, 0, height, width]);
    ensure!(
        area.len() == 4
            && area[0] < area[2]
            && area[2] <= height
            && area[1] < area[3]
            && area[3] <= width,
        "Invalid DNG active area"
    );
    Ok(area.try_into().unwrap())
}

/// Dimensions of the uncropped decoded scanner canvas, without decoding samples.
pub(crate) fn scanner_dimensions(path: &Path) -> Result<[u32; 2]> {
    let source = RawSource::new(path)?;
    let raw = raw_directory(&source)?;
    let width = integer(&raw, WIDTH).context("Missing scanner width")?;
    let height = integer(&raw, HEIGHT).context("Missing scanner height")?;
    let [top, left, bottom, right] = active_area(&raw, width, height)?;
    Ok([right - left, bottom - top])
}

fn decode_source(source: &RawSource) -> Result<Rgb32FImage> {
    let mut raw = raw_directory(source)?;
    ensure!(
        integer(&raw, PHOTOMETRIC) != Some(CFA),
        "Camera mosaic DNGs require demosaicing; expected monochrome or RGB scanner data"
    );
    let width = integer(&raw, WIDTH).context("Missing scanner width")?;
    let height = integer(&raw, HEIGHT).context("Missing scanner height")?;
    let count = integer(&raw, SAMPLES).context("Missing scanner sample count")? as usize;
    let bits = integer(&raw, BITS).context("Missing scanner bit depth")?;
    ensure!(
        (9..=16).contains(&bits),
        "Expected high-bit-depth (9–16-bit) unsigned integer scanner samples"
    );
    ensure!(
        integers(&raw, BITS)?
            .unwrap_or_default()
            .iter()
            .all(|value| *value == bits),
        "Mixed sample bit depths are unsupported"
    );
    ensure!(
        integers(&raw, SAMPLE_FORMAT)?
            .unwrap_or_else(|| vec![1])
            .iter()
            .all(|value| *value == 1),
        "Expected unsigned integer scanner samples"
    );
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .context("Scanner dimensions are too large")?;
    pixels
        .checked_mul(count)
        .context("Scanner dimensions are too large")?;
    let channels = channels(&raw, count)?;
    let (black, white) = sample_levels(&raw, count, bits)?;
    let table = numbers(&raw, LINEARIZATION)?.filter(|values| !values.is_empty());
    let [top, left, bottom, right] = active_area(&raw, width, height)?;
    let data = decode_samples(&mut raw, source, count, pixels)?;
    let out_width = right - left;
    let out_height = bottom - top;
    let output_samples = (out_width as usize)
        .checked_mul(out_height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .context("Scanner dimensions are too large")?;
    let mut output = vec![0.0f32; output_samples];
    output
        .par_chunks_exact_mut(out_width as usize * 3)
        .enumerate()
        .for_each(|(y, row)| {
            let start = ((y + top as usize) * width as usize + left as usize) * count;
            for (target, pixel) in row
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(data[start..].chunks_exact(count))
            {
                for (output, channel) in target.iter_mut().zip(channels) {
                    let sample = pixel[channel] as usize;
                    let value = table
                        .as_ref()
                        .map_or(sample as f32, |values| values[sample.min(values.len() - 1)]);
                    *output = ((value - black[channel]) / (white[channel] - black[channel]))
                        .clamp(0.0, 1.0);
                }
            }
        });
    Rgb32FImage::from_raw(out_width, out_height, output).context("Invalid decoded image dimensions")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawler::formats::tiff::writer::TiffWriter;
    use std::io::Cursor;

    fn decode_fixture(samples: &[u16], count: u16, photometric: u32) -> Rgb32FImage {
        let mut bytes = Cursor::new(Vec::new());
        let mut writer = TiffWriter::new(&mut bytes).unwrap();
        let data = samples
            .iter()
            .flat_map(|sample| sample.to_ne_bytes())
            .collect::<Vec<_>>();
        let offset = writer.write_data(&data).unwrap();
        let mut ifd = writer.new_directory();
        ifd.add_value(
            WIDTH,
            Value::Long(vec![(samples.len() / usize::from(count)) as u32]),
        );
        ifd.add_value(HEIGHT, Value::Long(vec![1]));
        ifd.add_value(BITS, Value::Short(vec![16; usize::from(count)]));
        ifd.add_value(259u16, Value::Short(vec![1]));
        ifd.add_value(PHOTOMETRIC, Value::Short(vec![photometric as u16]));
        ifd.add_value(273u16, Value::Long(vec![offset]));
        ifd.add_value(274u16, Value::Short(vec![6])); // Ignore stored orientation.
        ifd.add_value(SAMPLES, Value::Short(vec![count]));
        ifd.add_value(278u16, Value::Long(vec![1]));
        ifd.add_value(279u16, Value::Long(vec![data.len() as u32]));
        ifd.add_value(PLANAR, Value::Short(vec![1]));
        writer.build(ifd).unwrap();

        let source = RawSource::new_from_slice(bytes.get_ref());
        decode_source(&source).unwrap()
    }

    #[test]
    fn decodes_scanner_pixels_without_development_metadata() {
        let samples = [0u16, 3000, 65535, 32768, 42000, 100];
        let image = decode_fixture(&samples, 3, LINEAR_RAW);
        assert_eq!(image.dimensions(), (2, 1));
        assert_eq!(
            image.as_raw(),
            &samples.map(|sample| sample as f32 / 65535.0)
        );
    }

    #[test]
    fn decodes_monochrome_scans_without_development_metadata() {
        let samples = [0u16, 12345, 65535];
        for photometric in [LINEAR_RAW, BLACK_IS_ZERO] {
            let image = decode_fixture(&samples, 1, photometric);
            assert_eq!(image.dimensions(), (3, 1));
            let expected: Vec<_> = samples
                .iter()
                .flat_map(|sample| [f32::from(*sample) / 65535.0; 3])
                .collect();
            assert_eq!(image.as_raw(), &expected);
        }
    }
}

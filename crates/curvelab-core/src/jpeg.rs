//! Read reference colors as sRGB and write full-resolution sRGB JPEGs.
use std::{
    fs::File,
    io::{BufReader, BufWriter, Write},
    path::Path,
};

use anyhow::{Context, Result};
use image::{DynamicImage, ImageDecoder, RgbImage, codecs::jpeg::JpegDecoder};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use lcms2::{ColorSpaceSignature, Intent, PixelFormat, Profile, Transform};

pub fn load_reference(path: &Path) -> Result<RgbImage> {
    let mut decoder = JpegDecoder::new(BufReader::new(File::open(path)?))?;
    let profile = decoder.icc_profile()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let Some(icc) = profile else {
        return Ok(image.into_rgb8());
    };
    let source = Profile::new_icc(&icc).context("Invalid reference ICC profile")?;
    let srgb = Profile::new_srgb();
    if source.color_space() == ColorSpaceSignature::GrayData {
        let grayscale = image.into_luma8();
        let mut rgb = RgbImage::new(grayscale.width(), grayscale.height());
        let transform: Transform<u8, u8> = Transform::new(
            &source,
            PixelFormat::GRAY_8,
            &srgb,
            PixelFormat::RGB_8,
            Intent::Perceptual,
        )
        .context("Cannot convert the reference ICC profile to sRGB")?;
        transform.transform_pixels(grayscale.as_raw(), rgb.as_mut());
        Ok(rgb)
    } else {
        let mut rgb = image.into_rgb8();
        let transform: Transform<u8, u8> = Transform::new(
            &source,
            PixelFormat::RGB_8,
            &srgb,
            PixelFormat::RGB_8,
            Intent::Perceptual,
        )
        .context("Cannot convert the reference ICC profile to sRGB")?;
        transform.transform_in_place(rgb.as_mut());
        Ok(rgb)
    }
}

pub fn save_jpeg(path: &Path, image: &RgbImage, quality: u8) -> Result<()> {
    write_jpeg(image, quality, || File::create(path))
}

pub(crate) fn write_jpeg(
    image: &RgbImage,
    quality: u8,
    open: impl FnOnce() -> std::io::Result<File>,
) -> Result<()> {
    anyhow::ensure!(
        (1..=100).contains(&quality),
        "JPEG quality must be between 1 and 100"
    );
    let width = u16::try_from(image.width()).context("Image is too wide for JPEG")?;
    let height = u16::try_from(image.height()).context("Image is too tall for JPEG")?;
    let profile = Profile::new_srgb().icc()?;
    let mut writer = BufWriter::new(open()?);
    let mut encoder = Encoder::new(&mut writer, quality);
    encoder.set_sampling_factor(SamplingFactor::F_1_1);
    encoder.add_icc_profile(&profile)?;
    encoder.encode(image.as_raw(), width, height, ColorType::Rgb)?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_jpeg_parameters_preserve_existing_output() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("output.jpg");
        let original = b"existing output";
        std::fs::write(&path, original).unwrap();
        let too_large = u32::from(u16::MAX) + 1;
        for (width, height, quality) in [
            (1, 1, 0),
            (1, 1, 101),
            (too_large, 1, 95),
            (1, too_large, 95),
        ] {
            let image = RgbImage::new(width, height);
            assert!(save_jpeg(&path, &image, quality).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }
}

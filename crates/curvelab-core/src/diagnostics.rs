//! Optional measurements and bounded previews, independent of the embedded settings.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufWriter, Write},
    path::Path,
    time::Instant,
};

use anyhow::Result;
use image::{Rgb, Rgb32FImage, RgbImage};
use serde::Serialize;
use serde_json::Value;

use crate::{
    geometry::{resize_reference, resize_source},
    jpeg::write_jpeg,
};
use model::{
    color::{ColorTransform, srgb_encode},
    settings::{GeometrySettings, Settings},
};

#[derive(Default, Serialize)]
pub struct Diagnostics {
    pub input_dimensions: [u32; 2],
    output_dimensions: [u32; 2],
    geometry: Option<GeometrySettings>,
    transform: Option<ColorTransform>,
    retouches: usize,
    gradients: usize,
    endpoints: Endpoints,
    timings_ms: BTreeMap<&'static str, f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) alignment: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fitting: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) matrix: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip)]
    pub(crate) previews: BTreeMap<&'static str, RgbImage>,
}

#[derive(Default, Serialize)]
struct Endpoints {
    zero: [usize; 3],
    full: [usize; 3],
}

fn bounded_dimensions((width, height): (u32, u32)) -> (u32, u32) {
    let scale = (800.0 / f64::from(width.max(height))).min(1.0);
    let scaled = |size| (f64::from(size) * scale).round_ties_even().max(1.0) as u32;
    (scaled(width), scaled(height))
}

impl Diagnostics {
    pub fn timing(&mut self, stage: &'static str, start: Instant) {
        self.timings_ms
            .insert(stage, start.elapsed().as_secs_f64() * 1000.0);
    }

    pub(crate) fn aligned_source(
        &mut self,
        source: &Rgb32FImage,
        dimensions: (u32, u32),
    ) -> Result<()> {
        self.linear_preview("aligned-source.jpg", source, dimensions)
    }

    pub(crate) fn linear_preview(
        &mut self,
        name: &'static str,
        source: &Rgb32FImage,
        dimensions: (u32, u32),
    ) -> Result<()> {
        let (width, height) = bounded_dimensions(dimensions);
        let reduced = resize_source(source, width, height)?;
        let display = RgbImage::from_fn(width, height, |x, y| {
            Rgb(reduced
                .get_pixel(x, y)
                .0
                .map(|value| (srgb_encode(f64::from(value)) * 255.0).round_ties_even() as u8))
        });
        self.previews.insert(name, display);
        Ok(())
    }

    pub fn finish(&mut self, settings: &Settings, image: &RgbImage) -> Result<()> {
        self.output_dimensions = [image.width(), image.height()];
        self.geometry = Some(settings.geometry.clone());
        self.transform = Some(settings.color.transform.clone());
        self.retouches = settings.retouches.len();
        self.gradients = settings.gradients.len();
        for pixel in image.pixels() {
            for (channel, &value) in pixel.0.iter().enumerate() {
                self.endpoints.zero[channel] += usize::from(value == 0);
                self.endpoints.full[channel] += usize::from(value == 255);
            }
        }
        // The fit uses a width-limited grid. Also limit the height of saved
        // previews for portrait images, keeping all comparison files aligned.
        let grid = self
            .previews
            .get("reference.jpg")
            .map_or(image.dimensions(), RgbImage::dimensions);
        let (width, height) = bounded_dimensions(grid);
        let final_preview = if grid != image.dimensions() && grid != (width, height) {
            let comparison = resize_reference(image, grid.0, grid.1)?;
            resize_reference(&comparison, width, height)?
        } else {
            resize_reference(image, width, height)?
        };
        for name in ["reference.jpg", "curve-only.jpg", "matrix-candidate.jpg"] {
            if let Some(preview) = self.previews.get_mut(name)
                && preview.dimensions() != (width, height)
            {
                *preview = resize_reference(preview, width, height)?;
            }
        }
        if let Some(reference) = self.previews.get("reference.jpg") {
            let difference = RgbImage::from_fn(width, height, |x, y| {
                let actual = final_preview.get_pixel(x, y);
                let target = reference.get_pixel(x, y);
                Rgb(std::array::from_fn(|i| {
                    actual[i].abs_diff(target[i]).saturating_mul(4)
                }))
            });
            self.previews.insert("difference.png", difference);
        }
        self.previews.insert("final.jpg", final_preview);
        Ok(())
    }

    pub fn save(&self, directory: &Path) -> Result<()> {
        for (name, image) in &self.previews {
            let path = directory.join(name);
            if *name == "difference.png" {
                let mut writer = BufWriter::new(File::create_new(path)?);
                image.write_to(&mut writer, image::ImageFormat::Png)?;
                writer.flush()?;
            } else {
                write_jpeg(image, 95, || File::create_new(path))?;
            }
        }
        self.write_report(directory)
    }

    pub fn failure(&mut self, directory: &Path, error: &anyhow::Error) -> Result<()> {
        self.error = Some(format!("{error:#}"));
        self.write_report(directory)
    }

    fn write_report(&self, directory: &Path) -> Result<()> {
        let mut file = BufWriter::new(File::create_new(directory.join("report.json"))?);
        serde_json::to_writer_pretty(&mut file, self)?;
        writeln!(file)?;
        file.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::settings::CurveSet;

    #[test]
    fn portrait_previews_share_a_bounded_grid_and_preserve_zero_difference() {
        let image = RgbImage::from_fn(900, 1800, |x, y| Rgb([x as u8, y as u8, 64]));
        let reference = resize_reference(&image, 800, 1600).unwrap();
        let mut report = Diagnostics::default();
        for name in ["reference.jpg", "curve-only.jpg", "matrix-candidate.jpg"] {
            report.previews.insert(name, reference.clone());
        }
        let settings = Settings::new(
            0.0,
            [0.0, 0.0, 1.0, 1.0],
            ColorTransform::prophoto(),
            CurveSet::monochrome(vec![[0.0, 0.0], [1.0, 1.0]]),
        );
        report.finish(&settings, &image).unwrap();
        for preview in report.previews.values() {
            assert_eq!(preview.dimensions(), (400, 800));
        }
        assert!(
            report.previews["difference.png"]
                .as_raw()
                .iter()
                .all(|&value| value == 0)
        );
    }
}

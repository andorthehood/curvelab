//! Render native-resolution scan pixels with their saved geometry and curves.

use anyhow::{Context, Result};
use image::{Rgb32FImage, RgbImage};
use rayon::prelude::*;

use crate::{
    bezier::PreparedBezier,
    geometry::apply_geometry,
    settings::{CurveInterpolation, DisplayColorSpace, Settings},
};

/// Apply the color transform and Bézier curves to an already cropped scan.
pub fn render_curves(scan: &Rgb32FImage, settings: &Settings) -> Result<RgbImage> {
    settings.validate_format()?;
    let transform = settings.color_transform.prepare()?;
    let curves = match settings.curve_interpolation {
        CurveInterpolation::PchipBezier => [
            PreparedBezier::new(&settings.red)?,
            PreparedBezier::new(&settings.green)?,
            PreparedBezier::new(&settings.blue)?,
        ],
    };
    let mut output = vec![0u8; scan.as_raw().len()];
    scan.as_raw()
        .par_chunks_exact(3)
        .zip(output.par_chunks_exact_mut(3))
        .for_each(|(source, pixel)| {
            let mut working = transform.to_working_rgb([
                f64::from(source[0]),
                f64::from(source[1]),
                f64::from(source[2]),
            ]);
            for (channel, curve) in working.iter_mut().zip(&curves) {
                *channel = curve.evaluate(*channel);
            }
            let display = match settings.display_color_space {
                DisplayColorSpace::Srgb => transform.from_working_rgb(working),
            };
            for (channel, value) in pixel.iter_mut().zip(display) {
                *channel = (value * 255.0).round_ties_even() as u8;
            }
        });
    RgbImage::from_raw(scan.width(), scan.height(), output)
        .context("Invalid rendered image dimensions")
}

/// Apply saved rotation and crop, then render the three color curves.
pub fn render(scan: &Rgb32FImage, settings: &Settings) -> Result<RgbImage> {
    let cropped = apply_geometry(scan, settings.rotation, settings.crop)?;
    render_curves(&cropped, settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorTransform;
    use image::Rgb;

    #[test]
    fn identity_curve_preserves_linear_source_colors_after_geometry() {
        let pixels = (0..72)
            .map(|i| (f64::from(i) / 71.0 * 0.94 + 0.01) as f32)
            .collect();
        let scan = Rgb32FImage::from_raw(6, 4, pixels).unwrap();
        let points = vec![[0.0, 0.0], [1.0, 1.0]];
        let settings = Settings::new(
            90.0,
            [0.25, 0.0, 0.75, 1.0],
            ColorTransform::prophoto(),
            [points.clone(), points.clone(), points],
        );
        let rendered = render(&scan, &settings).unwrap();
        assert_eq!(rendered.dimensions(), (2, 6));
        for (x, y, actual) in rendered.enumerate_pixels() {
            let source = scan.get_pixel(5 - y, x + 1);
            let expected = Rgb(source.0.map(|component| {
                let linear = f64::from(component);
                let encoded = if linear <= 0.0031308 {
                    12.92 * linear
                } else {
                    1.055 * linear.powf(1.0 / 2.4) - 0.055
                };
                (encoded * 255.0).round_ties_even() as u8
            }));
            assert_eq!(*actual, expected);
        }
    }
}

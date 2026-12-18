//! Render native-resolution scan pixels with their saved geometry and curves.

use anyhow::{Context, Result, ensure};
use image::{Rgb32FImage, RgbImage};
use rayon::prelude::*;

use crate::{
    bezier::PreparedBezier,
    color::is_monochrome,
    geometry::apply_geometry,
    settings::{CurveInterpolation, CurveSet, DisplayColorSpace, Settings},
};

/// Apply the color transform and Bézier curves to an already cropped scan.
pub fn render_curves(scan: &Rgb32FImage, settings: &Settings) -> Result<RgbImage> {
    settings.validate_format()?;
    let transform = settings.color_transform.prepare()?;
    let mut output = vec![0u8; scan.as_raw().len()];
    match (settings.curve_interpolation, &settings.curves) {
        (CurveInterpolation::PchipBezier, CurveSet::Rgb { red, green, blue }) => {
            let curves = [
                PreparedBezier::new(red)?,
                PreparedBezier::new(green)?,
                PreparedBezier::new(blue)?,
            ];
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
        }
        (CurveInterpolation::PchipBezier, CurveSet::Monochrome { gray }) => {
            ensure!(
                is_monochrome(scan.as_raw()),
                "Monochrome curves require a neutral scanner image"
            );
            settings.color_transform.validate_neutral_axis()?;
            let curve = PreparedBezier::new(gray)?;
            scan.as_raw()
                .par_chunks_exact(3)
                .zip(output.par_chunks_exact_mut(3))
                .for_each(|(source, pixel)| {
                    let working = transform.to_working_gray(f64::from(source[0]));
                    let mapped = curve.evaluate(working);
                    let display = match settings.display_color_space {
                        DisplayColorSpace::Srgb => transform.from_working_gray(mapped),
                    };
                    pixel.fill((display * 255.0).round_ties_even() as u8);
                });
        }
    }
    RgbImage::from_raw(scan.width(), scan.height(), output)
        .context("Invalid rendered image dimensions")
}

/// Apply saved rotation and crop, then render the saved color or monochrome curves.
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
            CurveSet::Rgb {
                red: points.clone(),
                green: points.clone(),
                blue: points,
            },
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

    #[test]
    fn monochrome_curve_produces_neutral_pixels_and_rejects_color_data() {
        let scan = Rgb32FImage::from_fn(256, 1, |x, _| Rgb([x as f32 / 255.0; 3]));
        let settings = Settings::new(
            0.0,
            [0.0, 0.0, 1.0, 1.0],
            ColorTransform::prophoto(),
            CurveSet::Monochrome {
                gray: vec![[0.0, 1.0], [1.0, 0.0]],
            },
        );
        let output = render(&scan, &settings).unwrap();
        assert!(is_monochrome(output.as_raw()));
        assert_eq!(output.get_pixel(0, 0).0, [255; 3]);
        assert_eq!(output.get_pixel(255, 0).0, [0; 3]);
        let color = Rgb32FImage::from_pixel(1, 1, Rgb([0.1, 0.2, 0.3]));
        assert!(render(&color, &settings).is_err());
    }
}

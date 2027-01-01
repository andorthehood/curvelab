//! Render native-resolution DNG pixels with retouch operations, gradients, geometry and curves.

use std::{path::Path, time::Instant};

use anyhow::{Context, Result, ensure};
use image::{Rgb32FImage, RgbImage};
use rayon::prelude::*;

use crate::{
    diagnostics::Diagnostics, geometry::apply_geometry, gradients::apply_gradients,
    retouch::apply_retouches,
};
use model::{
    bezier::PreparedBezier,
    color::PreparedRgb,
    settings::{CurveInterpolation, CurveSet, DisplayColorSpace, Settings},
};

pub(crate) fn is_monochrome<T: PartialEq + Sync>(samples: &[T]) -> bool {
    samples
        .par_chunks_exact(3)
        .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2])
}

/// Apply the color transform and Bézier curves to an already cropped image.
pub fn render_curves(
    image: &Rgb32FImage,
    settings: &Settings,
    report: Option<&mut Diagnostics>,
) -> Result<RgbImage> {
    let start = Instant::now();
    settings.validate_format()?;
    let color = &settings.color;
    let transform = color.transform.prepare()?;
    let mut output = vec![0u8; image.as_raw().len()];
    match &color.curves {
        CurveSet::Rgb {
            interpolation: CurveInterpolation::PchipBezier,
            red,
            green,
            blue,
        } => {
            let curves = PreparedRgb::new(transform, [red, green, blue])?;
            image
                .as_raw()
                .par_chunks_exact(3)
                .zip(output.par_chunks_exact_mut(3))
                .for_each(|(source, pixel)| {
                    let source = [source[0], source[1], source[2]].map(f64::from);
                    match color.display_color_space {
                        DisplayColorSpace::Srgb => pixel.copy_from_slice(&curves.srgb8(source)),
                    }
                });
        }
        CurveSet::Monochrome {
            interpolation: CurveInterpolation::PchipBezier,
            gray,
        } => {
            ensure!(
                is_monochrome(image.as_raw()),
                "Monochrome curves require a neutral input image"
            );
            let curve = PreparedBezier::new(gray)?;
            image
                .as_raw()
                .par_chunks_exact(3)
                .zip(output.par_chunks_exact_mut(3))
                .for_each(|(source, pixel)| {
                    let working = transform.to_working_gray(f64::from(source[0]));
                    let mapped = curve.evaluate(working);
                    let display = match color.display_color_space {
                        DisplayColorSpace::Srgb => transform.from_working_gray(mapped),
                    };
                    pixel.fill((display * 255.0).round_ties_even() as u8);
                });
        }
    }
    let rendered = RgbImage::from_raw(image.width(), image.height(), output)
        .context("Invalid rendered image dimensions")?;
    if let Some(report) = report {
        report.timing("curves_and_color_conversion", start);
        report.finish(settings, &rendered)?;
    }
    Ok(rendered)
}

/// Apply retouches, then exposure gradients and geometry, returning linear RGB.
/// An image with saved patch operations requires its source DNG to read the embedded patches.
pub fn prepare_image(
    mut image: Rgb32FImage,
    settings: &Settings,
    source_dng: Option<&Path>,
    mut report: Option<&mut Diagnostics>,
) -> Result<Rgb32FImage> {
    if let Some(report) = report.as_deref_mut() {
        report.linear_preview("decoded.jpg", &image, image.dimensions())?;
    }
    let start = Instant::now();
    if !settings.retouches.is_empty() {
        apply_retouches(&mut image, &settings.retouches, source_dng)?;
    }
    if let Some(report) = report.as_deref_mut() {
        report.timing("retouching", start);
        if !settings.retouches.is_empty() {
            report.linear_preview("retouched.jpg", &image, image.dimensions())?;
        }
    }
    let start = Instant::now();
    apply_gradients(&mut image, &settings.gradients)?;
    if let Some(report) = report.as_deref_mut() {
        report.timing("gradients", start);
        if !settings.gradients.is_empty() {
            report.linear_preview("gradients.jpg", &image, image.dimensions())?;
        }
    }
    let start = Instant::now();
    let cropped = apply_geometry(image, settings.geometry.rotation, settings.geometry.crop)?;
    if let Some(report) = report {
        report.timing("geometry", start);
        report.linear_preview("geometry.jpg", &cropped, cropped.dimensions())?;
    }
    Ok(cropped)
}

/// Apply image edits and geometry before rendering the color or monochrome curves.
pub fn render(
    image: Rgb32FImage,
    settings: &Settings,
    source_dng: Option<&Path>,
    mut report: Option<&mut Diagnostics>,
) -> Result<RgbImage> {
    let cropped = prepare_image(image, settings, source_dng, report.as_deref_mut())?;
    render_curves(&cropped, settings, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use model::color::ColorTransform;
    use model::settings::{Gradient, GradientMask, RetouchMask, RetouchOperation, RetouchSpot};

    #[test]
    fn identity_curve_preserves_linear_source_colors_after_geometry() {
        let pixels = (0..72)
            .map(|i| (f64::from(i) / 71.0 * 0.94 + 0.01) as f32)
            .collect();
        let image = Rgb32FImage::from_raw(6, 4, pixels).unwrap();
        let points = vec![[0.0, 0.0], [1.0, 1.0]];
        let settings = Settings::new(
            90.0,
            [0.25, 0.0, 0.75, 1.0],
            ColorTransform::prophoto(),
            CurveSet::rgb(points.clone(), points.clone(), points),
        );
        let rendered = render(image.clone(), &settings, None, None).unwrap();
        assert_eq!(rendered.dimensions(), (2, 6));
        for (x, y, actual) in rendered.enumerate_pixels() {
            let source = image.get_pixel(5 - y, x + 1);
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
        let image = Rgb32FImage::from_fn(256, 1, |x, _| Rgb([x as f32 / 255.0; 3]));
        let settings = Settings::new(
            0.0,
            [0.0, 0.0, 1.0, 1.0],
            ColorTransform::prophoto(),
            CurveSet::monochrome(vec![[0.0, 1.0], [1.0, 0.0]]),
        );
        let output = render(image, &settings, None, None).unwrap();
        assert!(is_monochrome(output.as_raw()));
        assert_eq!(output.get_pixel(0, 0).0, [255; 3]);
        assert_eq!(output.get_pixel(255, 0).0, [0; 3]);
        let color = Rgb32FImage::from_pixel(1, 1, Rgb([0.1, 0.2, 0.3]));
        assert!(render(color, &settings, None, None).is_err());
    }

    #[test]
    fn full_frame_render_and_refit_reuse_the_edited_input_allocation() {
        let mut settings = Settings::new(
            0.0,
            [0.0, 0.0, 1.0, 1.0],
            ColorTransform::prophoto(),
            CurveSet::monochrome(vec![[0.0, 0.0], [1.0, 1.0]]),
        );
        settings
            .retouches
            .push(RetouchOperation::Clone(RetouchSpot {
                source: [0.125, 0.5],
                mask: RetouchMask::Ellipse {
                    destination: [0.875, 0.5],
                    radius: [0.1; 2],
                },
                feather: 0.0,
                opacity: 1.0,
            }));
        settings.gradients.push(Gradient {
            mask: GradientMask::Linear {
                zero: [0.125, 0.5],
                full: [0.875, 0.5],
            },
            exposure_stops: 1.0,
        });
        let image = Rgb32FImage::from_fn(4, 1, |x, _| Rgb([0.125 * (x + 1) as f32; 3]));
        let expected = render(image.clone(), &settings, None, None).unwrap();
        let pixels = image.as_raw().as_ptr();
        let prepared = prepare_image(image, &settings, None, None).unwrap();
        assert_eq!(pixels, prepared.as_raw().as_ptr());
        assert_eq!(prepared.get_pixel(3, 0).0, [0.25; 3]);
        assert_eq!(render_curves(&prepared, &settings, None).unwrap(), expected);
    }

    #[test]
    fn clones_use_uncropped_canvas_before_rotation_and_keep_monochrome_neutral() {
        let image = Rgb32FImage::from_fn(6, 4, |x, _| Rgb([x as f32 / 8.0; 3]));
        let mut settings = Settings::new(
            90.0,
            [0.0, 0.0, 1.0, 1.0],
            ColorTransform::prophoto(),
            CurveSet::monochrome(vec![[0.0, 0.0], [1.0, 1.0]]),
        );
        let full = render(image.clone(), &settings, None, None).unwrap();
        settings.geometry.crop = [0.0, 0.0, 1.0, 0.5];
        let before = render(image.clone(), &settings, None, None).unwrap();
        settings
            .retouches
            .push(RetouchOperation::Clone(RetouchSpot {
                source: [1.5 / 6.0, 1.5 / 4.0],
                mask: RetouchMask::Ellipse {
                    destination: [4.5 / 6.0, 1.5 / 4.0],
                    radius: [0.4 / 6.0; 2],
                },
                feather: 0.0,
                opacity: 1.0,
            }));
        let after = render(image, &settings, None, None).unwrap();
        // Rotation maps the raw donor (1, 1) to (1, 4), outside the crop.
        // Destination (4, 1) maps to (1, 1), inside it.
        assert_eq!(after.get_pixel(1, 1), full.get_pixel(1, 4));
        assert_ne!(after.get_pixel(1, 1), before.get_pixel(1, 1));
        assert_eq!(after.get_pixel(2, 1), before.get_pixel(2, 1));
        assert!(is_monochrome(after.as_raw()));
    }

    #[test]
    fn gradients_use_uncropped_canvas_after_retouches_before_curves() {
        let image = Rgb32FImage::from_pixel(6, 4, Rgb([0.25; 3]));
        let mut settings = Settings::new(
            90.0,
            [0.0, 0.0, 1.0, 0.5],
            ColorTransform::prophoto(),
            CurveSet::monochrome(vec![[0.0, 1.0], [1.0, 0.0]]),
        );
        settings
            .retouches
            .push(RetouchOperation::Clone(RetouchSpot {
                source: [1.5 / 6.0, 1.5 / 4.0],
                mask: RetouchMask::Ellipse {
                    destination: [4.5 / 6.0, 1.5 / 4.0],
                    radius: [0.4 / 6.0; 2],
                },
                feather: 0.0,
                opacity: 1.0,
            }));
        settings.gradients.push(Gradient {
            mask: GradientMask::Linear {
                zero: [3.5 / 6.0, 0.0],
                full: [1.5 / 6.0, 0.0],
            },
            exposure_stops: 1.0,
        });
        // The donor is at full gradient strength but lies outside the crop.
        // Its clone is applied before the gradient, in the zero-weight region.
        let adjusted = prepare_image(image.clone(), &settings, None, None).unwrap();
        assert_eq!(adjusted.dimensions(), (4, 3));
        assert_eq!(*adjusted.get_pixel(1, 1), Rgb([0.25; 3]));

        // The same image region becomes darker after a positive raw exposure
        // adjustment because the curves are descending (a negative image).
        settings.gradients[0].mask = GradientMask::Linear {
            zero: [2.5 / 6.0, 0.0],
            full: [4.5 / 6.0, 0.0],
        };
        let with_gradient = render(image.clone(), &settings, None, None).unwrap();
        settings.gradients.clear();
        let without_gradient = render(image, &settings, None, None).unwrap();
        assert!(with_gradient.get_pixel(1, 1)[0] < without_gradient.get_pixel(1, 1)[0]);
        assert!(is_monochrome(with_gradient.as_raw()));
    }

    #[test]
    fn healing_uses_earlier_clone_before_the_crop() {
        let image = Rgb32FImage::from_fn(16, 8, |x, y| {
            let value = if x == 1 && y == 3 {
                0.4
            } else if x < 8 {
                0.2
            } else {
                0.6
            };
            Rgb([value; 3])
        });
        let mut settings = Settings::new(
            0.0,
            [0.5, 0.0, 1.0, 1.0],
            ColorTransform::prophoto(),
            CurveSet::monochrome(vec![[0.0, 0.0], [1.0, 1.0]]),
        );
        let before = render(image.clone(), &settings, None, None).unwrap();
        settings.retouches.push(RetouchOperation::Heal(RetouchSpot {
            source: [4.5 / 16.0, 3.5 / 8.0],
            mask: RetouchMask::Ellipse {
                destination: [12.5 / 16.0, 3.5 / 8.0],
                radius: [1.5 / 16.0; 2],
            },
            feather: 0.0,
            opacity: 1.0,
        }));
        let heal_without_clone = render(image.clone(), &settings, None, None).unwrap();
        assert_eq!(heal_without_clone, before);
        settings.retouches.insert(
            0,
            RetouchOperation::Clone(RetouchSpot {
                source: [1.5 / 16.0, 3.5 / 8.0],
                mask: RetouchMask::Ellipse {
                    destination: [4.5 / 16.0, 3.5 / 8.0],
                    radius: [0.4 / 16.0; 2],
                },
                feather: 0.0,
                opacity: 1.0,
            }),
        );
        let after = render(image, &settings, None, None).unwrap();
        // Both donors and the clone destination are outside the final crop;
        // the healed destination carries texture from the earlier clone.
        assert!(after.get_pixel(4, 3)[0] > before.get_pixel(4, 3)[0]);
        assert_eq!(after.get_pixel(6, 3), before.get_pixel(6, 3));
        assert!(is_monochrome(after.as_raw()));
    }

    #[test]
    fn saved_patches_apply_between_clones_before_crop() {
        let image = Rgb32FImage::from_fn(4, 1, |x, _| Rgb([x as f32 / 4.0; 3]));
        let mut settings = Settings::new(
            0.0,
            [0.0, 0.0, 0.5, 1.0],
            ColorTransform::prophoto(),
            CurveSet::monochrome(vec![[0.0, 0.0], [1.0, 1.0]]),
        );
        let before = render(image.clone(), &settings, None, None).unwrap();
        let clone = |source_x: f64, destination_x: f64| {
            RetouchOperation::Clone(RetouchSpot {
                source: [(source_x + 0.5) / 4.0, 0.5],
                mask: RetouchMask::Ellipse {
                    destination: [(destination_x + 0.5) / 4.0, 0.5],
                    radius: [0.4 / 4.0; 2],
                },
                feather: 0.0,
                opacity: 1.0,
            })
        };
        for (source_dng, patch) in [
            crate::saved_patch::fixture(),
            crate::saved_patch::geometry_fixture(),
        ] {
            settings.retouches = vec![
                clone(0.0, 2.0),
                RetouchOperation::Patch(patch),
                clone(2.0, 1.0),
            ];
            // The patch overwrites the first clone and is the donor of the
            // second. Its own destination lies outside the final crop.
            let error = render(image.clone(), &settings, None, None).unwrap_err();
            assert!(error.to_string().contains("source DNG"));
            let after = render(image.clone(), &settings, Some(source_dng.path()), None).unwrap();
            assert_eq!(after.get_pixel(1, 0).0, [255; 3]);
            assert_eq!(after.get_pixel(0, 0), before.get_pixel(0, 0));

            settings.retouches.swap(0, 1);
            let reordered =
                render(image.clone(), &settings, Some(source_dng.path()), None).unwrap();
            assert_eq!(reordered.get_pixel(1, 0).0, [0; 3]);
        }
    }
}

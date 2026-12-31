//! Exposure gradients in the original image’s pixel space.

use anyhow::{Context, Result, ensure};
use image::Rgb32FImage;
use rayon::prelude::*;

use crate::settings::{Gradient, GradientMask};

// Coordinates use a common physical scale (the longer image dimension),
// preserving distances and angles on non-square images.
enum Mask {
    Linear {
        origin: [f64; 2],
        direction: [f64; 2],
        length: f64,
    },
    Radial {
        center: [f64; 2],
        radii: [f64; 2],
        cosine: f64,
        sine: f64,
        feather: f64,
        inside: bool,
    },
}

struct PreparedGradient {
    mask: Mask,
    exposure_stops: f64,
}

impl PreparedGradient {
    fn new(gradient: &Gradient, scale: [f64; 2]) -> Result<Self> {
        gradient.validate()?;
        let mask = match gradient.mask {
            GradientMask::Linear { zero, full } => {
                let origin = [zero[0] * scale[0], zero[1] * scale[1]];
                let dx = (full[0] - zero[0]) * scale[0];
                let dy = (full[1] - zero[1]) * scale[1];
                let length = dx.hypot(dy);
                ensure!(
                    length.is_finite() && length > 0.0,
                    "Linear gradient endpoints must remain distinct in image coordinates"
                );
                Mask::Linear {
                    origin,
                    direction: [dx / length, dy / length],
                    length,
                }
            }
            GradientMask::Radial {
                bounds: [left, top, right, bottom],
                rotation,
                feather,
                inside,
            } => {
                let center = [
                    (left * 0.5 + right * 0.5) * scale[0],
                    (top * 0.5 + bottom * 0.5) * scale[1],
                ];
                let radii = [
                    (right - left) * 0.5 * scale[0],
                    (bottom - top) * 0.5 * scale[1],
                ];
                ensure!(
                    radii
                        .iter()
                        .all(|radius| radius.is_finite() && *radius > 0.0),
                    "Invalid radial gradient dimensions in image coordinates"
                );
                let (sine, cosine) = rotation.rem_euclid(360.0).to_radians().sin_cos();
                Mask::Radial {
                    center,
                    radii,
                    cosine,
                    sine,
                    feather,
                    inside,
                }
            }
        };
        Ok(Self {
            mask,
            exposure_stops: gradient.exposure_stops,
        })
    }

    fn weight(&self, x: f64, y: f64) -> f64 {
        match self.mask {
            Mask::Linear {
                origin,
                direction,
                length,
            } => {
                let projection = (x - origin[0]) * direction[0] + (y - origin[1]) * direction[1];
                // Comparing the migrated gradients with the reference JPEGs
                // favored a smoothstep ramp for linear masks and a linear
                // ramp over the inward radial feather.
                let t = (projection / length).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            }
            Mask::Radial {
                center,
                radii,
                cosine,
                sine,
                feather,
                inside,
            } => {
                let dx = x - center[0];
                let dy = y - center[1];
                // Undo ellipse rotation in the image’s y-down pixel space.
                let rx = (dx * cosine + dy * sine) / radii[0];
                let ry = (-dx * sine + dy * cosine) / radii[1];
                let radius = rx.hypot(ry);
                let weight = if feather == 0.0 {
                    if radius <= 1.0 { 1.0 } else { 0.0 }
                } else {
                    // The feather occupies the outer fraction of the ellipse,
                    // linearly approaching zero at its boundary.
                    ((1.0 - radius) / feather).clamp(0.0, 1.0)
                };
                if inside { weight } else { 1.0 - weight }
            }
        }
    }
}

/// Apply spatial exposure adjustments before geometry and tone mapping.
/// Exposure stops add where gradients overlap, so the input remains linear
/// and each channel receives the same multiplier.
pub(crate) fn apply_gradients(image: &mut Rgb32FImage, gradients: &[Gradient]) -> Result<()> {
    if gradients.is_empty() {
        return Ok(());
    }
    let (width, height) = image.dimensions();
    ensure!(
        width > 0 && height > 0,
        "Invalid image dimensions for gradients"
    );
    let longest = f64::from(width.max(height));
    let scale = [f64::from(width) / longest, f64::from(height) / longest];
    let prepared = gradients
        .iter()
        .enumerate()
        .map(|(index, gradient)| {
            PreparedGradient::new(gradient, scale)
                .with_context(|| format!("Invalid gradient {}", index + 1))
        })
        .collect::<Result<Vec<_>>>()?;

    image
        .as_mut()
        .par_chunks_exact_mut(3)
        .enumerate()
        .for_each(|(index, pixel)| {
            let x = ((index % width as usize) as f64 + 0.5) / longest;
            let y = ((index / width as usize) as f64 + 0.5) / longest;
            let stops: f64 = prepared
                .iter()
                .map(|gradient| gradient.exposure_stops * gradient.weight(x, y))
                .sum();
            // Valid DNG samples are in [0, 1]. Bound the exponent to
            // prevent overflow if several very large positive edits overlap.
            let multiplier = stops.min(1023.0).exp2();
            for channel in pixel {
                *channel = (f64::from(*channel) * multiplier).clamp(0.0, 1.0) as f32;
            }
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn prepare(mask: GradientMask, scale: [f64; 2]) -> PreparedGradient {
        PreparedGradient::new(
            &Gradient {
                mask,
                exposure_stops: 1.0,
            },
            scale,
        )
        .unwrap()
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "Expected {expected}, got {actual}"
        );
    }

    #[test]
    fn linear_masks_project_in_physical_image_space() {
        let gradient = prepare(
            GradientMask::Linear {
                zero: [0.0, 0.0],
                full: [1.0, 1.0],
            },
            [1.0, 0.5],
        );
        assert_close(gradient.weight(0.0, 0.0), 0.0);
        assert_close(gradient.weight(0.5, 0.0), 0.352);
        assert_close(gradient.weight(0.0, 0.5), 0.104);
        assert_close(gradient.weight(0.5, 0.25), 0.5);
        assert_close(gradient.weight(1.0, 0.5), 1.0);
    }

    #[test]
    fn linear_masks_accept_off_canvas_endpoints_and_swapped_direction() {
        let gradient = prepare(
            GradientMask::Linear {
                zero: [0.75, 0.25],
                full: [-0.25, 0.25],
            },
            [1.0, 0.5],
        );
        assert_close(gradient.weight(0.0, 0.45), 0.84375);
        assert_close(gradient.weight(0.5, 0.0), 0.15625);
        assert_close(gradient.weight(1.0, 0.25), 0.0);
        assert_close(gradient.weight(-0.5, 0.25), 1.0);
    }

    #[test]
    fn radial_masks_feather_and_invert_on_rectangular_images() {
        for inside in [true, false] {
            let gradient = prepare(
                GradientMask::Radial {
                    bounds: [0.25, 0.3, 0.75, 0.7],
                    rotation: 0.0,
                    feather: 0.5,
                    inside,
                },
                [1.0, 0.5],
            );
            let expected = if inside { 1.0 } else { 0.0 };
            assert_close(gradient.weight(0.5, 0.25), expected);
            assert_close(gradient.weight(0.625, 0.25), expected);
            assert_close(gradient.weight(0.65, 0.25), if inside { 0.8 } else { 0.2 });
            assert_close(gradient.weight(0.6875, 0.25), 0.5);
            assert_close(gradient.weight(0.5, 0.325), 0.5);
            assert_close(gradient.weight(0.75, 0.25), 1.0 - expected);
            assert_close(gradient.weight(0.5, 0.45), 1.0 - expected);
        }
    }

    #[test]
    fn radial_rotation_uses_physical_pixel_distances() {
        let gradient = prepare(
            GradientMask::Radial {
                bounds: [0.25, 0.3, 0.75, 0.7],
                rotation: 90.0,
                feather: 0.0,
                inside: true,
            },
            [1.0, 0.5],
        );
        assert_eq!(gradient.weight(0.5, 0.45), 1.0);
        assert_eq!(gradient.weight(0.65, 0.25), 0.0);
    }

    #[test]
    fn overlapping_exposure_stops_are_combined_at_pixel_centers() {
        let mut image = Rgb32FImage::from_pixel(3, 1, Rgb([0.0, 0.25, 0.75]));
        let mask = GradientMask::Linear {
            zero: [1.0 / 6.0, 0.0],
            full: [5.0 / 6.0, 0.0],
        };
        let gradient = Gradient {
            mask,
            exposure_stops: 1.0,
        };
        apply_gradients(&mut image, &[gradient.clone(), gradient]).unwrap();
        assert_eq!(*image.get_pixel(0, 0), Rgb([0.0, 0.25, 0.75]));
        assert_eq!(*image.get_pixel(1, 0), Rgb([0.0, 0.5, 1.0]));
        assert_eq!(*image.get_pixel(2, 0), Rgb([0.0, 1.0, 1.0]));
    }
}

//! Apply retouch operations in the original, uncropped linear image.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use image::{Rgb, Rgb32FImage, imageops};

use crate::{
    heal::heal_patch,
    saved_patch::apply_saved_patch,
    settings::{RetouchMask, RetouchMode, RetouchOperation, RetouchSpot},
    tiff_xmp::BigTableReader,
};

/// Sample within the image edges, interpolating between pixel centers.
/// A donor outside the image leaves the corresponding destination untouched.
fn sample(image: &Rgb32FImage, x: f64, y: f64) -> Option<[f64; 3]> {
    let (width, height) = image.dimensions();
    if x < 0.0 || x >= f64::from(width) || y < 0.0 || y >= f64::from(height) {
        return None;
    }

    let x = (x - 0.5).clamp(0.0, f64::from(width - 1));
    let y = (y - 0.5).clamp(0.0, f64::from(height - 1));
    let (x0, y0) = (x.floor() as u32, y.floor() as u32);
    let (x1, y1) = ((x0 + 1).min(width - 1), (y0 + 1).min(height - 1));
    let (tx, ty) = (x.fract(), y.fract());
    let top_left = image.get_pixel(x0, y0);
    let top_right = image.get_pixel(x1, y0);
    let bottom_left = image.get_pixel(x0, y1);
    let bottom_right = image.get_pixel(x1, y1);

    Some(std::array::from_fn(|channel| {
        let top = f64::from(top_left[channel]) * (1.0 - tx) + f64::from(top_right[channel]) * tx;
        let bottom =
            f64::from(bottom_left[channel]) * (1.0 - tx) + f64::from(bottom_right[channel]) * tx;
        top * (1.0 - ty) + bottom * ty
    }))
}

fn mask_weight(distance: f64, feather: f64) -> f64 {
    if distance > 1.0 {
        return 0.0;
    }
    if feather == 0.0 || distance <= 1.0 - feather {
        return 1.0;
    }

    // Feather the outer fraction of the ellipse with a smooth transition.
    let t = (1.0 - distance) / feather;
    t * t * (3.0 - 2.0 * t)
}

/// Clip ellipse bounds to the image canvas, including pixel centers at the rim.
fn bounds(center: [f64; 2], radii: [f64; 2], width: u32, height: u32) -> [u32; 4] {
    let [cx, cy] = center;
    let [rx, ry] = radii;
    let (w, h) = (f64::from(width), f64::from(height));
    [
        (cx - rx).floor().clamp(0.0, w) as u32,
        (cy - ry).floor().clamp(0.0, h) as u32,
        (cx + rx).ceil().clamp(0.0, w) as u32,
        (cy + ry).ceil().clamp(0.0, h) as u32,
    ]
}

/// A normalized retouch mask expressed in image pixel coordinates.
pub(crate) struct RasterMask {
    centers: Vec<[f64; 2]>,
    radii: [f64; 2],
}

impl RasterMask {
    pub(crate) fn new(mask: &RetouchMask, width: u32, height: u32) -> Self {
        let (w, h) = (f64::from(width), f64::from(height));
        let long_edge = w.max(h);
        let to_pixels = |point: [f64; 2]| [point[0] * w, point[1] * h];
        let (centers, radii) = match mask {
            RetouchMask::Ellipse {
                destination,
                radius,
            } => (vec![to_pixels(*destination)], radius.map(|r| r * long_edge)),
            RetouchMask::Brush { dabs, radius } => (
                dabs.iter().copied().map(to_pixels).collect(),
                [radius * long_edge; 2],
            ),
        };
        Self { centers, radii }
    }

    /// Rasterize into a target rectangle (exclusive right and bottom bounds).
    /// Overlapping dabs union their masks; opacity is applied once.
    pub(crate) fn weights(&self, target: [u32; 4], feather: f64, opacity: f64) -> Vec<f64> {
        let [left, top, right, bottom] = target;
        let patch_width = right - left;
        let patch_height = bottom - top;
        let mut alpha = vec![0.0f64; patch_width as usize * patch_height as usize];
        let [rx, ry] = self.radii;

        // Fill each dab's clipped rectangle instead of traversing the whole
        // target for each dab.
        for &[cx, cy] in &self.centers {
            let [l, t, r, b] = bounds([cx, cy], self.radii, right, bottom);
            for y in t.max(top)..b {
                for x in l.max(left)..r {
                    let px = f64::from(x) + 0.5;
                    let py = f64::from(y) + 0.5;
                    let distance = ((px - cx) / rx).hypot((py - cy) / ry);
                    let weight = opacity * mask_weight(distance, feather);
                    let i = (y - top) as usize * patch_width as usize + (x - left) as usize;
                    alpha[i] = alpha[i].max(weight);
                }
            }
        }
        alpha
    }
}

fn apply_spot(image: &mut Rgb32FImage, operation: &RetouchSpot, mode: RetouchMode) -> Result<()> {
    if operation.opacity == 0.0 {
        return Ok(());
    }
    let (width, height) = image.dimensions();
    let mask = RasterMask::new(&operation.mask, width, height);
    // A brush's first dab corresponds to its donor anchor; every dab in the
    // stroke uses the same translation.
    let [cx, cy] = mask.centers[0];
    let [source_x, source_y] = [
        operation.source[0] * f64::from(width),
        operation.source[1] * f64::from(height),
    ];
    let (dx, dy) = (source_x - cx, source_y - cy);

    let mut left = width;
    let mut top = height;
    let mut right = 0;
    let mut bottom = 0;
    for &center in &mask.centers {
        let [l, t, r, b] = bounds(center, mask.radii, width, height);
        left = left.min(l);
        top = top.min(t);
        right = right.max(r);
        bottom = bottom.max(b);
    }
    // Healing also needs the untouched boundary and the translated donor
    // along that boundary. Include a one-pixel exterior ring where possible.
    if matches!(mode, RetouchMode::Heal) {
        left = left.saturating_sub(1);
        top = top.saturating_sub(1);
        right = right.saturating_add(1).min(width);
        bottom = bottom.saturating_add(1).min(height);
    }
    let patch_width = right - left;
    let patch_height = bottom - top;
    let index = |x: u32, y: u32| y as usize * patch_width as usize + x as usize;
    let mut alpha = mask.weights(
        [left, top, right, bottom],
        operation.feather,
        operation.opacity,
    );

    // Stage just this destination patch so donor samples are unaffected by
    // overlapping writes in the same operation. The next operation sees
    // the completed patch.
    let patch = match mode {
        RetouchMode::Clone => Rgb32FImage::from_fn(patch_width, patch_height, |x, y| {
            let original = *image.get_pixel(x + left, y + top);
            let weight = alpha[index(x, y)];
            if weight == 0.0 {
                return original;
            }
            let px = f64::from(x + left) + 0.5;
            let py = f64::from(y + top) + 0.5;
            let Some(donor) = sample(image, px + dx, py + dy) else {
                return original;
            };
            Rgb(std::array::from_fn(|channel| {
                (f64::from(original[channel]) * (1.0 - weight) + donor[channel] * weight) as f32
            }))
        }),
        RetouchMode::Heal => {
            let original =
                imageops::crop_imm(image, left, top, patch_width, patch_height).to_image();
            let mut donors = Vec::with_capacity(alpha.len());
            for y in 0..patch_height {
                for x in 0..patch_width {
                    let px = f64::from(x + left) + 0.5;
                    let py = f64::from(y + top) + 0.5;
                    let donor = sample(image, px + dx, py + dy);
                    if donor.is_none() {
                        alpha[index(x, y)] = 0.0;
                    }
                    donors.push(donor);
                }
            }
            heal_patch(&original, &donors, &alpha)?
        }
    };
    imageops::replace(image, &patch, i64::from(left), i64::from(top));
    Ok(())
}

/// Apply retouch operations in list order to the original image canvas.
pub(crate) fn apply_retouches(
    image: &mut Rgb32FImage,
    operations: &[RetouchOperation],
    source_dng: Option<&Path>,
) -> Result<()> {
    for (index, operation) in operations.iter().enumerate() {
        operation
            .validate()
            .with_context(|| format!("Invalid retouch operation {}", index + 1))?;
        ensure!(
            !matches!(operation, RetouchOperation::Patch(_)) || source_dng.is_some(),
            "Saved patch retouch operation {} requires the source DNG",
            index + 1
        );
    }
    ensure!(
        image.width() > 0 && image.height() > 0,
        "Invalid input image dimensions"
    );
    let mut reader = None;
    for (index, operation) in operations.iter().enumerate() {
        match operation {
            RetouchOperation::Clone(spot) => apply_spot(image, spot, RetouchMode::Clone),
            RetouchOperation::Heal(spot) => apply_spot(image, spot, RetouchMode::Heal),
            RetouchOperation::Patch(patch) => {
                let reader = match &mut reader {
                    Some(reader) => reader,
                    None => {
                        let path =
                            source_dng.context("Saved patch retouch requires the source DNG")?;
                        reader.insert(BigTableReader::open(path).with_context(|| {
                            format!("Failed to apply retouch operation {}", index + 1)
                        })?)
                    }
                };
                apply_saved_patch(image, reader, patch)
            }
        }
        .with_context(|| format!("Failed to apply retouch operation {}", index + 1))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(width: u32, height: u32) -> Rgb32FImage {
        Rgb32FImage::from_fn(width, height, |x, _| Rgb([x as f32 / width as f32; 3]))
    }

    fn center(x: f64, y: f64, width: u32, height: u32) -> [f64; 2] {
        [(x + 0.5) / f64::from(width), (y + 0.5) / f64::from(height)]
    }

    fn spot(
        image: &Rgb32FImage,
        source: [f64; 2],
        destination: [f64; 2],
        radius: f64,
    ) -> RetouchSpot {
        let (w, h) = image.dimensions();
        RetouchSpot {
            source: center(source[0], source[1], w, h),
            mask: RetouchMask::Ellipse {
                destination: center(destination[0], destination[1], w, h),
                radius: [radius / f64::from(w.max(h)); 2],
            },
            feather: 0.0,
            opacity: 1.0,
        }
    }

    #[test]
    fn circle_radius_uses_long_edge_on_wide_images() {
        let mut image = gradient(12, 8);
        let original = image.clone();
        let clone = spot(&image, [2.0, 3.0], [8.0, 3.0], 2.4);
        apply_retouches(&mut image, &[RetouchOperation::Clone(clone)], None).unwrap();
        assert_eq!(image.get_pixel(8, 3), original.get_pixel(2, 3));
        assert_eq!(image.get_pixel(8, 5), original.get_pixel(2, 5));
        assert_eq!(image.get_pixel(8, 6), original.get_pixel(8, 6));
    }

    #[test]
    fn fractional_donor_is_interpolated_before_opacity_blending() {
        let mut image = gradient(10, 4);
        let mut clone = spot(&image, [1.5, 2.0], [6.0, 2.0], 2.0);
        clone.opacity = 0.5;
        apply_retouches(&mut image, &[RetouchOperation::Clone(clone)], None).unwrap();
        assert!((image.get_pixel(6, 2)[0] - 0.375).abs() < 1e-6);
    }

    #[test]
    fn feather_softens_only_the_outer_fraction_of_the_spot() {
        let mut image = gradient(16, 8);
        let original = image.clone();
        let mut clone = spot(&image, [4.0, 4.0], [10.0, 4.0], 4.0);
        clone.feather = 0.5;
        clone.opacity = 0.5;
        apply_retouches(&mut image, &[RetouchOperation::Clone(clone)], None).unwrap();
        let center_expected = (10.0 * 0.5 + 4.0 * 0.5) / 16.0;
        let rim_expected = (13.0 * 0.75 + 7.0 * 0.25) / 16.0;
        assert!((image.get_pixel(10, 4)[0] - center_expected).abs() < 1e-6);
        assert!((image.get_pixel(13, 4)[0] - rim_expected).abs() < 1e-6);
        assert_eq!(image.get_pixel(14, 4), original.get_pixel(14, 4));
    }

    #[test]
    fn overlapping_spot_uses_snapshot_then_later_spots_see_updates() {
        let mut image = gradient(8, 1);
        let first = spot(&image, [2.0, 0.0], [3.0, 0.0], 2.0);
        let second = spot(&image, [3.0, 0.0], [6.0, 0.0], 0.4);
        apply_retouches(
            &mut image,
            &[
                RetouchOperation::Clone(first),
                RetouchOperation::Clone(second),
            ],
            None,
        )
        .unwrap();
        let expected = [0, 0, 1, 2, 3, 4, 2, 7];
        for (x, expected) in expected.into_iter().enumerate() {
            assert_eq!(image.get_pixel(x as u32, 0)[0], expected as f32 / 8.0);
        }
    }

    #[test]
    fn clips_destination_and_skips_donors_outside_image() {
        let mut image = gradient(8, 4);
        let original = image.clone();
        let clone = spot(&image, [7.0, 0.0], [0.0, 0.0], 2.0);
        apply_retouches(&mut image, &[RetouchOperation::Clone(clone)], None).unwrap();
        assert_eq!(image.get_pixel(0, 0), original.get_pixel(7, 0));
        assert_eq!(image.get_pixel(1, 0), original.get_pixel(1, 0));
        assert_eq!(image.get_pixel(0, 1), original.get_pixel(7, 1));
    }

    #[test]
    fn invalid_spot_does_not_apply_earlier_operations() {
        let mut image = gradient(8, 4);
        let original = image.clone();
        let valid = spot(&image, [2.0, 2.0], [5.0, 2.0], 1.0);
        let mut invalid = valid.clone();
        let RetouchMask::Ellipse { radius, .. } = &mut invalid.mask else {
            unreachable!()
        };
        radius[0] = 0.0;
        assert!(
            apply_retouches(
                &mut image,
                &[
                    RetouchOperation::Clone(valid),
                    RetouchOperation::Clone(invalid)
                ],
                None,
            )
            .is_err()
        );
        assert_eq!(image, original);
    }

    #[test]
    fn brush_uses_first_dab_as_anchor_and_unions_overlapping_dabs_once() {
        let mut image = gradient(12, 4);
        let original = image.clone();
        let stroke = RetouchSpot {
            source: center(1.0, 1.0, 12, 4),
            mask: RetouchMask::Brush {
                dabs: vec![center(5.0, 1.0, 12, 4), center(7.0, 1.0, 12, 4)],
                radius: 1.5 / 12.0,
            },
            feather: 0.0,
            opacity: 0.5,
        };
        apply_retouches(&mut image, &[RetouchOperation::Clone(stroke)], None).unwrap();
        // Both dabs cover (6, 1), but it should be blended only once.
        assert!((image.get_pixel(6, 1)[0] - 4.0 / 12.0).abs() < 1e-6);
        assert!((image.get_pixel(7, 1)[0] - 5.0 / 12.0).abs() < 1e-6);
        assert_eq!(image.get_pixel(9, 1), original.get_pixel(9, 1));

        let later = spot(&image, [6.0, 1.0], [10.0, 1.0], 0.4);
        apply_retouches(&mut image, &[RetouchOperation::Clone(later)], None).unwrap();
        assert_eq!(image.get_pixel(10, 1), image.get_pixel(6, 1));
    }

    #[test]
    fn hard_brush_mask_is_clipped_to_the_saved_patch_rectangle() {
        let mask = RasterMask::new(
            &RetouchMask::Brush {
                dabs: vec![center(1.0, 1.0, 8, 4), center(3.0, 1.0, 8, 4)],
                radius: 1.2 / 8.0,
            },
            8,
            4,
        );
        // The first dab's center lies outside the rectangle. Both dabs
        // contribute where they intersect it, and shared pixels stay opaque.
        assert_eq!(
            mask.weights([2, 0, 6, 3], 0.0, 1.0),
            [0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
        );
    }

    #[test]
    fn intersecting_heals_observe_intervening_clone_in_list_order() {
        let original = Rgb32FImage::from_fn(24, 8, |x, y| {
            let value = if x == 2 && y == 3 {
                0.4
            } else if x < 5 {
                0.2
            } else if x < 12 {
                0.4
            } else {
                0.5
            };
            Rgb([value; 3])
        });
        let first_heal = RetouchOperation::Heal(spot(&original, [2.0, 3.0], [8.0, 3.0], 1.5));
        let clone = RetouchOperation::Clone(spot(&original, [8.0, 3.0], [16.0, 3.0], 0.4));
        let second_heal = RetouchOperation::Heal(spot(&original, [16.0, 3.0], [8.0, 3.0], 1.5));

        let mut ordered = original.clone();
        apply_retouches(
            &mut ordered,
            &[first_heal.clone(), clone.clone(), second_heal.clone()],
            None,
        )
        .unwrap();
        let mut batched = original;
        apply_retouches(&mut batched, &[clone, first_heal, second_heal], None).unwrap();
        // Both heals target the same region. The clone transfers texture
        // from the first heal's result to the second heal's donor.
        assert!((ordered.get_pixel(8, 3)[0] - 0.5).abs() < 1e-5);
        assert!((batched.get_pixel(8, 3)[0] - 0.3).abs() < 1e-5);
    }
}

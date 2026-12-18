//! Clone scanner pixels in the original, uncropped linear image.

use anyhow::{Context, Result, ensure};
use image::{Rgb, Rgb32FImage, imageops};

use crate::settings::CloneSpot;

/// Sample within the image edges, interpolating between pixel centers.
/// A donor outside the image leaves the corresponding destination untouched.
fn sample(scan: &Rgb32FImage, x: f64, y: f64) -> Option<[f64; 3]> {
    let (width, height) = scan.dimensions();
    if x < 0.0 || x >= f64::from(width) || y < 0.0 || y >= f64::from(height) {
        return None;
    }

    let x = (x - 0.5).clamp(0.0, f64::from(width - 1));
    let y = (y - 0.5).clamp(0.0, f64::from(height - 1));
    let (x0, y0) = (x.floor() as u32, y.floor() as u32);
    let (x1, y1) = ((x0 + 1).min(width - 1), (y0 + 1).min(height - 1));
    let (tx, ty) = (x.fract(), y.fract());
    let top_left = scan.get_pixel(x0, y0);
    let top_right = scan.get_pixel(x1, y0);
    let bottom_left = scan.get_pixel(x0, y1);
    let bottom_right = scan.get_pixel(x1, y1);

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

fn apply_spot(scan: &mut Rgb32FImage, spot: &CloneSpot) {
    let (width, height) = scan.dimensions();
    let (w, h) = (f64::from(width), f64::from(height));
    let long_edge = w.max(h);
    let cx = spot.destination[0] * w;
    let cy = spot.destination[1] * h;
    let rx = spot.radius[0] * long_edge;
    let ry = spot.radius[1] * long_edge;
    let dx = spot.source[0] * w - cx;
    let dy = spot.source[1] * h - cy;
    let left = (cx - rx).floor().clamp(0.0, w) as u32;
    let top = (cy - ry).floor().clamp(0.0, h) as u32;
    let right = (cx + rx).ceil().clamp(0.0, w) as u32;
    let bottom = (cy + ry).ceil().clamp(0.0, h) as u32;

    // Stage just this destination patch so source samples are unaffected by
    // writes to overlapping pixels in the same operation. Later spots see
    // the completed patch.
    let patch = Rgb32FImage::from_fn(right - left, bottom - top, |x, y| {
        let x = x + left;
        let y = y + top;
        let original = *scan.get_pixel(x, y);
        let px = f64::from(x) + 0.5;
        let py = f64::from(y) + 0.5;
        let distance = ((px - cx) / rx).hypot((py - cy) / ry);
        let alpha = spot.opacity * mask_weight(distance, spot.feather);
        if alpha == 0.0 {
            return original;
        }
        let Some(donor) = sample(scan, px + dx, py + dy) else {
            return original;
        };
        Rgb(std::array::from_fn(|channel| {
            (f64::from(original[channel]) * (1.0 - alpha) + donor[channel] * alpha) as f32
        }))
    });
    imageops::replace(scan, &patch, i64::from(left), i64::from(top));
}

/// Apply ordered clone spots to the original scanner canvas.
pub(crate) fn apply_clones(scan: &mut Rgb32FImage, spots: &[CloneSpot]) -> Result<()> {
    for (index, spot) in spots.iter().enumerate() {
        spot.validate()
            .with_context(|| format!("Invalid clone spot {}", index + 1))?;
    }
    ensure!(
        scan.width() > 0 && scan.height() > 0,
        "Invalid scanner image dimensions"
    );
    for spot in spots {
        apply_spot(scan, spot);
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

    fn spot(scan: &Rgb32FImage, source: [f64; 2], destination: [f64; 2], radius: f64) -> CloneSpot {
        let (w, h) = scan.dimensions();
        CloneSpot {
            source: center(source[0], source[1], w, h),
            destination: center(destination[0], destination[1], w, h),
            radius: [radius / f64::from(w.max(h)); 2],
            feather: 0.0,
            opacity: 1.0,
        }
    }

    #[test]
    fn circle_radius_uses_long_edge_on_wide_scans() {
        let mut scan = gradient(12, 8);
        let original = scan.clone();
        let clone = spot(&scan, [2.0, 3.0], [8.0, 3.0], 2.4);
        apply_clones(&mut scan, &[clone]).unwrap();
        assert_eq!(scan.get_pixel(8, 3), original.get_pixel(2, 3));
        assert_eq!(scan.get_pixel(8, 5), original.get_pixel(2, 5));
        assert_eq!(scan.get_pixel(8, 6), original.get_pixel(8, 6));
    }

    #[test]
    fn fractional_donor_is_interpolated_before_opacity_blending() {
        let mut scan = gradient(10, 4);
        let mut clone = spot(&scan, [1.5, 2.0], [6.0, 2.0], 2.0);
        clone.opacity = 0.5;
        apply_clones(&mut scan, &[clone]).unwrap();
        assert!((scan.get_pixel(6, 2)[0] - 0.375).abs() < 1e-6);
    }

    #[test]
    fn feather_softens_only_the_outer_fraction_of_the_spot() {
        let mut scan = gradient(16, 8);
        let original = scan.clone();
        let mut clone = spot(&scan, [4.0, 4.0], [10.0, 4.0], 4.0);
        clone.feather = 0.5;
        clone.opacity = 0.5;
        apply_clones(&mut scan, &[clone]).unwrap();
        let center_expected = (10.0 * 0.5 + 4.0 * 0.5) / 16.0;
        let rim_expected = (13.0 * 0.75 + 7.0 * 0.25) / 16.0;
        assert!((scan.get_pixel(10, 4)[0] - center_expected).abs() < 1e-6);
        assert!((scan.get_pixel(13, 4)[0] - rim_expected).abs() < 1e-6);
        assert_eq!(scan.get_pixel(14, 4), original.get_pixel(14, 4));
    }

    #[test]
    fn overlapping_spot_uses_snapshot_then_later_spots_see_updates() {
        let mut scan = gradient(8, 1);
        let first = spot(&scan, [2.0, 0.0], [3.0, 0.0], 2.0);
        let second = spot(&scan, [3.0, 0.0], [6.0, 0.0], 0.4);
        apply_clones(&mut scan, &[first, second]).unwrap();
        let expected = [0, 0, 1, 2, 3, 4, 2, 7];
        for (x, expected) in expected.into_iter().enumerate() {
            assert_eq!(scan.get_pixel(x as u32, 0)[0], expected as f32 / 8.0);
        }
    }

    #[test]
    fn clips_destination_and_skips_donors_outside_image() {
        let mut scan = gradient(8, 4);
        let original = scan.clone();
        let clone = spot(&scan, [7.0, 0.0], [0.0, 0.0], 2.0);
        apply_clones(&mut scan, &[clone]).unwrap();
        assert_eq!(scan.get_pixel(0, 0), original.get_pixel(7, 0));
        assert_eq!(scan.get_pixel(1, 0), original.get_pixel(1, 0));
        assert_eq!(scan.get_pixel(0, 1), original.get_pixel(7, 1));
    }

    #[test]
    fn invalid_spot_does_not_apply_earlier_operations() {
        let mut scan = gradient(8, 4);
        let original = scan.clone();
        let valid = spot(&scan, [2.0, 2.0], [5.0, 2.0], 1.0);
        let mut invalid = valid.clone();
        invalid.radius[0] = 0.0;
        assert!(apply_clones(&mut scan, &[valid, invalid]).is_err());
        assert_eq!(scan, original);
    }
}

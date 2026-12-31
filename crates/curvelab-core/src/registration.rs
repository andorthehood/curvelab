//! Estimate an image’s crop and rotation from matching image features.

use std::collections::HashMap;

use anyhow::{Result, ensure};
use image::{Rgb32FImage, RgbImage};
use opencv::{
    calib3d,
    core::{self, DMatch, KeyPoint, Mat, Point2d, Size, Vector},
    features2d, imgproc,
    prelude::*,
};

use crate::{
    diagnostics::Diagnostics,
    geometry::{resize_reference, resize_source, rotation_canvas},
};

const MAX_THUMBNAIL_EDGE: u32 = 1600;
const MIN_INLIERS: usize = 12;

#[derive(Clone, Copy)]
struct Correspondence {
    source: [f64; 2],
    target: [f64; 2],
}

struct Similarity {
    rotation: f64,
    scale: f64,
    offset: [f64; 2],
    inliers: usize,
    residual: f64,
    full_frame_rotation: Option<f64>,
}

fn thumbnail_dimensions(width: u32, height: u32) -> Result<(u32, u32, [f64; 2])> {
    ensure!(width > 0 && height > 0, "Invalid image dimensions");
    let scale = (f64::from(MAX_THUMBNAIL_EDGE) / f64::from(width.max(height))).min(1.0);
    let small_width = (f64::from(width) * scale).round_ties_even().max(1.0) as u32;
    let small_height = (f64::from(height) * scale).round_ties_even().max(1.0) as u32;
    Ok((
        small_width,
        small_height,
        [
            f64::from(small_width) / f64::from(width),
            f64::from(small_height) / f64::from(height),
        ],
    ))
}

fn quantile(sorted: &[f32], probability: f64) -> f64 {
    let index = probability * (sorted.len() - 1) as f64;
    let first = index.floor() as usize;
    let fraction = index - first as f64;
    let left = f64::from(sorted[first]);
    let right = f64::from(sorted[(first + 1).min(sorted.len() - 1)]);
    if fraction < 0.5 {
        left + (right - left) * fraction
    } else {
        right - (right - left) * (1.0 - fraction)
    }
}

fn negative_thumbnail(source: &Rgb32FImage) -> Result<(RgbImage, [f64; 2])> {
    let (width, height, scale) = thumbnail_dimensions(source.width(), source.height())?;
    let thumbnail = resize_source(source, width, height)?;
    let mut low = [0.0; 3];
    let mut ranges = [0.0; 3];
    let mut values = Vec::with_capacity(width as usize * height as usize);
    for channel in 0..3 {
        values.clear();
        values.extend(thumbnail.pixels().map(|pixel| pixel[channel]));
        values.sort_unstable_by(f32::total_cmp);
        low[channel] = quantile(&values, 0.02);
        let high = quantile(&values, 0.98);
        ranges[channel] = if high > low[channel] {
            high - low[channel]
        } else {
            1.0
        };
    }

    // Stretch each occupied input range separately and invert it to expose
    // scene structure for the negative-polarity feature detection pass.
    let image = RgbImage::from_fn(width, height, |x, y| {
        let pixel = thumbnail.get_pixel(x, y);
        image::Rgb(std::array::from_fn(|channel| {
            let normalized =
                ((f64::from(pixel[channel]) - low[channel]) / ranges[channel]).clamp(0.0, 1.0);
            ((1.0 - normalized) * 255.0).round_ties_even() as u8
        }))
    });
    Ok((image, scale))
}

fn feature_image(thumbnail: &RgbImage) -> Result<Mat> {
    let scalar_input = Mat::from_slice(thumbnail.as_raw())?;
    let input = scalar_input.reshape(3, thumbnail.height().try_into()?)?;
    let mut gray = Mat::default();
    imgproc::cvt_color_def(&input, &mut gray, imgproc::COLOR_RGB2GRAY)?;
    let mut clahe = imgproc::create_clahe(2.0, Size::new(8, 8))?;
    let mut enhanced = Mat::default();
    clahe.apply(&gray, &mut enhanced)?;
    Ok(enhanced)
}

struct Features {
    keys: Vector<KeyPoint>,
    descriptors: Mat,
    scale: [f64; 2],
}

fn detect_features(
    detector: &mut core::Ptr<features2d::SIFT>,
    thumbnail: &RgbImage,
    scale: [f64; 2],
) -> Result<Features> {
    let mut keys = Vector::new();
    let mut descriptors = Mat::default();
    detector.detect_and_compute_def(
        &feature_image(thumbnail)?,
        &core::no_array(),
        &mut keys,
        &mut descriptors,
    )?;
    ensure!(
        !descriptors.empty(),
        "Could not register images: insufficient image features"
    );
    Ok(Features {
        keys,
        descriptors,
        scale,
    })
}

fn matched_points(source: &Features, target: &Features) -> Result<Vec<Correspondence>> {
    let matcher = features2d::BFMatcher::create(core::NORM_L2, false)?;
    let mut neighbors = Vector::<Vector<DMatch>>::new();
    matcher.knn_train_match_def(&source.descriptors, &target.descriptors, &mut neighbors, 2)?;

    // Lowe's ratio excludes ambiguous features. Keep the best source per
    // reference feature and preserve the original order of matches.
    let mut best = Vec::<DMatch>::new();
    let mut positions = HashMap::<i32, usize>::new();
    for pair in neighbors {
        if pair.len() != 2 {
            continue;
        }
        let first = pair.get(0)?;
        let second = pair.get(1)?;
        if f64::from(first.distance) >= 0.75 * f64::from(second.distance) {
            continue;
        }
        if let Some(&index) = positions.get(&first.train_idx) {
            if first.distance < best[index].distance {
                best[index] = first;
            }
        } else {
            positions.insert(first.train_idx, best.len());
            best.push(first);
        }
    }
    ensure!(
        best.len() >= MIN_INLIERS,
        "Could not register images: too few distinctive matches"
    );

    // SIFT coordinates refer to pixel centers. Convert to full-resolution
    // continuous edge coordinates to match the renderer's geometry.
    let mut correspondences = Vec::with_capacity(best.len());
    for matched in best {
        let source_point = source.keys.get(matched.query_idx.try_into()?)?.pt();
        let target_point = target.keys.get(matched.train_idx.try_into()?)?.pt();
        correspondences.push(Correspondence {
            source: [
                (f64::from(source_point.x) + 0.5) / source.scale[0],
                (f64::from(source_point.y) + 0.5) / source.scale[1],
            ],
            target: [
                (f64::from(target_point.x) + 0.5) / target.scale[0],
                (f64::from(target_point.y) + 0.5) / target.scale[1],
            ],
        });
    }
    Ok(correspondences)
}

fn transform(linear: [[f64; 2]; 2], point: [f64; 2]) -> [f64; 2] {
    linear.map(|row| row[0] * point[0] + row[1] * point[1])
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    }
}

/// Prefer an exact, uncropped quadrant when the matched points support it.
fn full_frame_rotation(
    inliers: &[Correspondence],
    source_size: [u32; 2],
    reference_size: [f64; 2],
    reference_scale: f64,
    rotation: f64,
    residual: f64,
) -> Result<Option<f64>> {
    let quadrant = (rotation / 90.0).round_ties_even() * 90.0;
    let (matrix, canvas_size) = rotation_canvas(source_size[0], source_size[1], quadrant)?;
    let scale =
        std::array::from_fn::<_, 2, _>(|axis| reference_size[axis] / f64::from(canvas_size[axis]));
    // Both dimensions must agree with a common resize, allowing integer
    // rounding of the reference width or height.
    let width_error = (scale[1] * f64::from(canvas_size[0]) - reference_size[0]).abs();
    let height_error = (scale[0] * f64::from(canvas_size[1]) - reference_size[1]).abs();
    if width_error.min(height_error) > 1.0 {
        return Ok(None);
    }

    let full_frame_residual = median(
        inliers
            .iter()
            .map(|matched| {
                let projected: [f64; 2] = std::array::from_fn(|axis| {
                    scale[axis]
                        * (matrix[axis][0] * matched.source[0]
                            + matrix[axis][1] * matched.source[1]
                            + matrix[axis][2])
                });
                (projected[0] - matched.target[0]).hypot(projected[1] - matched.target[1])
            })
            .collect(),
    );
    // Keep the entire source when the exact geometry agrees within three quarters
    // of a thumbnail pixel and is no more than half a pixel worse than the
    // unconstrained similarity. This avoids resampling from feature location noise.
    let supported = full_frame_residual * reference_scale <= 0.75
        && (full_frame_residual - residual) * reference_scale <= 0.5;
    Ok(supported.then_some(quadrant))
}

fn similarity(
    matches: &[Correspondence],
    reference_scale: f64,
    reference_size: [f64; 2],
    source_size: [u32; 2],
) -> Result<Similarity> {
    let source = Vector::<Point2d>::from_iter(
        matches
            .iter()
            .map(|p| Point2d::new(p.source[0], p.source[1])),
    );
    let target = Vector::<Point2d>::from_iter(
        matches
            .iter()
            .map(|p| Point2d::new(p.target[0], p.target[1])),
    );
    core::set_rng_seed(0)?;
    let mut mask = Mat::default();
    let affine = calib3d::estimate_affine_partial_2d(
        &source,
        &target,
        &mut mask,
        calib3d::RANSAC,
        3.0 / reference_scale,
        3000,
        0.999,
        20,
    )?;
    ensure!(
        !affine.empty() && !mask.empty(),
        "Could not register images: no reliable rotation and crop"
    );
    let affine = affine.data_typed::<f64>()?;
    ensure!(
        affine.len() == 6 && affine.iter().all(|value| value.is_finite()),
        "Could not register images: no reliable rotation and crop"
    );

    let inliers: Vec<_> = matches
        .iter()
        .zip(mask.data_typed::<u8>()?)
        .filter_map(|(matched, &is_inlier)| (is_inlier != 0).then_some(*matched))
        .collect();
    ensure!(
        inliers.len() >= MIN_INLIERS && inliers.len() as f64 / matches.len() as f64 >= 0.25,
        "Could not register images: too few features agree on a rotation and crop"
    );

    let mut minimum = [f64::INFINITY; 2];
    let mut maximum = [f64::NEG_INFINITY; 2];
    for matched in &inliers {
        for axis in 0..2 {
            minimum[axis] = minimum[axis].min(matched.target[axis]);
            maximum[axis] = maximum[axis].max(matched.target[axis]);
        }
    }
    ensure!(
        (0..2).all(|axis| (maximum[axis] - minimum[axis]) / reference_size[axis] >= 0.15),
        "Could not register images: matching features cover too little of the reference"
    );

    let mut linear = [[affine[0], affine[1]], [affine[3], affine[4]]];
    let mut offset = [affine[2], affine[5]];
    let mut scale = linear[0][0].hypot(linear[1][0]);
    ensure!(
        scale > 0.0 && linear[0][0] * linear[1][1] - linear[0][1] * linear[1][0] > 0.0,
        "Could not register images: invalid or reflected similarity"
    );
    let mut rotation = (-linear[1][0]).atan2(linear[0][0]).to_degrees();

    // Snap to exact right angles when the inferred tilt is merely estimation
    // noise. Refit scale and offset to the inlier features at that angle.
    let quadrant = (rotation / 90.0).round_ties_even() * 90.0;
    if (rotation - quadrant).abs() < 0.02 {
        rotation = quadrant;
        let (sine, cosine) = rotation.to_radians().sin_cos();
        let rotated: Vec<_> = inliers
            .iter()
            .map(|matched| transform([[cosine, sine], [-sine, cosine]], matched.source))
            .collect();
        let mut source_mean = [0.0; 2];
        let mut target_mean = [0.0; 2];
        for (point, matched) in rotated.iter().zip(&inliers) {
            for axis in 0..2 {
                source_mean[axis] += point[axis];
                target_mean[axis] += matched.target[axis];
            }
        }
        for axis in 0..2 {
            source_mean[axis] /= rotated.len() as f64;
            target_mean[axis] /= rotated.len() as f64;
        }

        let mut numerator = 0.0;
        let mut denominator = 0.0;
        for (point, matched) in rotated.iter().zip(&inliers) {
            for axis in 0..2 {
                let centered = point[axis] - source_mean[axis];
                numerator += centered * (matched.target[axis] - target_mean[axis]);
                denominator += centered * centered;
            }
        }
        scale = numerator / denominator;
        for axis in 0..2 {
            offset[axis] = median(
                rotated
                    .iter()
                    .zip(&inliers)
                    .map(|(point, matched)| matched.target[axis] - scale * point[axis])
                    .collect(),
            );
        }
        linear = [
            [scale * cosine, scale * sine],
            [-scale * sine, scale * cosine],
        ];
    }

    let residual = median(
        inliers
            .iter()
            .map(|matched| {
                let projected = transform(linear, matched.source);
                (projected[0] + offset[0] - matched.target[0])
                    .hypot(projected[1] + offset[1] - matched.target[1])
            })
            .collect(),
    );
    ensure!(
        scale.is_finite() && scale > 0.0 && residual * reference_scale <= 2.5,
        "Could not register images: feature positions disagree"
    );
    let full_frame_rotation = full_frame_rotation(
        &inliers,
        source_size,
        reference_size,
        reference_scale,
        rotation,
        residual,
    )?;
    Ok(Similarity {
        rotation,
        scale,
        offset,
        inliers: inliers.len(),
        residual,
        full_frame_rotation,
    })
}

fn crop_from_similarity(
    width: u32,
    height: u32,
    reference_size: [f64; 2],
    fit: &Similarity,
) -> Result<[f64; 4]> {
    if fit.full_frame_rotation.is_some() {
        return Ok([0.0, 0.0, 1.0, 1.0]);
    }
    let (matrix, canvas_size) = rotation_canvas(width, height, fit.rotation)?;
    // reference = scale * (rotated_canvas - translation) + offset.
    let start =
        std::array::from_fn::<_, 2, _>(|axis| matrix[axis][2] - fit.offset[axis] / fit.scale);
    let end = std::array::from_fn::<_, 2, _>(|axis| start[axis] + reference_size[axis] / fit.scale);

    // Shrink the estimated crop symmetrically if it extends a few pixels
    // outside the actual source, retaining the reference aspect ratio.
    let center = std::array::from_fn::<_, 2, _>(|axis| (start[axis] + end[axis]) / 2.0);
    let half_size = std::array::from_fn::<_, 2, _>(|axis| (end[axis] - start[axis]) / 2.0);
    let original_center = std::array::from_fn::<_, 2, _>(|axis| {
        (center[0] - matrix[0][2]) * matrix[0][axis] + (center[1] - matrix[1][2]) * matrix[1][axis]
    });
    let original_size = [f64::from(width), f64::from(height)];
    ensure!(
        (0..2)
            .all(|axis| original_center[axis] > 0.0 && original_center[axis] < original_size[axis]),
        "Could not register images: estimated crop is outside the image"
    );
    let extent = std::array::from_fn::<_, 2, _>(|axis| {
        matrix[0][axis].abs() * half_size[0] + matrix[1][axis].abs() * half_size[1]
    });
    let mut fraction = 1.0_f64;
    for axis in 0..2 {
        fraction = fraction.min(original_center[axis] / extent[axis]);
        fraction = fraction.min((original_size[axis] - original_center[axis]) / extent[axis]);
    }
    ensure!(
        fraction >= 0.98,
        "Could not register images: estimated crop extends too far outside the image"
    );
    let crop = std::array::from_fn(|index| {
        let axis = index % 2;
        let direction = if index < 2 { -1.0 } else { 1.0 };
        ((center[axis] + direction * fraction * half_size[axis]) / f64::from(canvas_size[axis]))
            .clamp(0.0, 1.0)
    });
    ensure!(
        crop[2] > crop[0] && crop[3] > crop[1],
        "Could not register images: estimated crop is empty"
    );
    Ok(crop)
}

/// Estimate rotation and normalized crop using only the two images' pixels.
pub fn estimate_geometry(source: &Rgb32FImage, reference: &RgbImage) -> Result<(f64, [f64; 4])> {
    estimate_geometry_with_report(source, reference, None)
}

pub fn estimate_geometry_with_report(
    source: &Rgb32FImage,
    reference: &RgbImage,
    mut report: Option<&mut Diagnostics>,
) -> Result<(f64, [f64; 4])> {
    let (mut source_thumb, source_scale) = negative_thumbnail(source)?;
    let (width, height, target_scale) =
        thumbnail_dimensions(reference.width(), reference.height())?;
    let reference_thumb = resize_reference(reference, width, height)?;
    let reference_size = [f64::from(reference.width()), f64::from(reference.height())];
    let reference_scale = target_scale[0].min(target_scale[1]);

    let mut detector = features2d::SIFT::create_def()?;
    detector.set_n_features(6000)?;
    detector.set_contrast_threshold(0.01)?;
    let target = detect_features(&mut detector, &reference_thumb, target_scale)?;
    let mut register = |thumbnail: &RgbImage| -> Result<(Similarity, [f64; 4], usize)> {
        let features = detect_features(&mut detector, thumbnail, source_scale)?;
        let matches = matched_points(&features, &target)?;
        let fit = similarity(
            &matches,
            reference_scale,
            reference_size,
            [source.width(), source.height()],
        )?;
        let crop = crop_from_similarity(source.width(), source.height(), reference_size, &fit)?;
        Ok((fit, crop, matches.len()))
    };

    // Evaluate both contrast polarities. Only geometries that pass all the
    // existing reliability checks are eligible for selection.
    let negative = register(&source_thumb);
    image::imageops::invert(&mut source_thumb);
    let positive = register(&source_thumb);
    let describe = |result: &Result<(Similarity, [f64; 4], usize)>| match result {
        Ok((fit, crop, matches)) => serde_json::json!({
            "correspondences": matches,
            "inliers": fit.inliers,
            "median_residual_reference_pixels": fit.residual,
            "rotation": fit.full_frame_rotation.unwrap_or(fit.rotation),
            "crop": crop,
        }),
        Err(error) => serde_json::json!({"rejected": format!("{error:#}")}),
    };
    if let Some(report) = report.as_deref_mut() {
        report.alignment = Some(serde_json::json!({
            "inverted": describe(&negative),
            "direct": describe(&positive),
        }));
    }
    let (polarity, chosen) = match (negative, positive) {
        (Ok(negative), Ok(positive)) => {
            if positive.0.inliers > negative.0.inliers
                || (positive.0.inliers == negative.0.inliers
                    && positive.0.residual < negative.0.residual)
            {
                ("direct", positive)
            } else {
                ("inverted", negative)
            }
        }
        (Ok(fit), Err(_)) => ("inverted", fit),
        (Err(_), Ok(fit)) => ("direct", fit),
        (Err(negative), Err(positive)) => anyhow::bail!(
            "Could not register images in either contrast polarity (inverted: {negative:#}; direct: {positive:#})"
        ),
    };
    let (fit, crop, _) = chosen;
    if let Some(attempts) = report.and_then(|report| report.alignment.as_mut()) {
        attempts["selected_polarity"] = serde_json::json!(polarity);
    }
    Ok((fit.full_frame_rotation.unwrap_or(fit.rotation), crop))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_estimate_uses_expanded_canvas_coordinates() {
        let fit = Similarity {
            rotation: 90.0,
            scale: 2.0,
            offset: [-100.0, 700.0],
            inliers: MIN_INLIERS,
            residual: 0.0,
            full_frame_rotation: None,
        };
        let crop = crop_from_similarity(500, 300, [400.0, 600.0], &fit).unwrap();
        for (actual, expected) in crop.iter().zip([1.0 / 6.0, 0.3, 5.0 / 6.0, 0.9]) {
            assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
        }
    }

    #[test]
    fn aligns_rotated_crop_for_both_contrast_polarities() {
        // Deterministic patterns at several scales give SIFT distinct features
        // distributed across the image.
        let texture = |x: u32, y: u32, block: u32| {
            let seed = (x / block).wrapping_mul(0x9E3779B9) ^ (y / block).wrapping_mul(0x85EBCA6B);
            ((seed ^ (seed >> 16)).wrapping_mul(0x7FEB352D) >> 24) as u16
        };
        let positive = RgbImage::from_fn(540, 430, |x, y| {
            let intensity =
                (texture(x, y, 11) + 2 * texture(x, y, 29) + texture(x + 17, y + 5, 7)) / 4;
            image::Rgb([intensity as u8; 3])
        });
        let rotated = image::imageops::rotate90(&positive);
        let reference = image::imageops::crop_imm(&rotated, 37, 53, 350, 410).to_image();
        let expected_crop = [37.0 / 430.0, 53.0 / 540.0, 387.0 / 430.0, 463.0 / 540.0];
        let same_aspect_crop = image::imageops::crop_imm(&positive, 54, 43, 432, 344).to_image();

        for inverted in [false, true] {
            let source = Rgb32FImage::from_fn(positive.width(), positive.height(), |x, y| {
                let value = f32::from(positive.get_pixel(x, y)[0]) / 255.0;
                image::Rgb([if inverted { 1.0 - value } else { value }; 3])
            });
            let (rotation, crop) = estimate_geometry(&source, &rotated).unwrap();
            assert_eq!(rotation, -90.0);
            assert_eq!(crop, [0.0, 0.0, 1.0, 1.0]);

            let (rotation, crop) = estimate_geometry(&source, &reference).unwrap();
            assert!((rotation + 90.0).abs() < 0.1, "{rotation}");
            for (actual, expected) in crop.iter().zip(expected_crop) {
                assert!((actual - expected).abs() < 0.003, "{actual} != {expected}");
            }

            let (rotation, crop) = estimate_geometry(&source, &same_aspect_crop).unwrap();
            assert!(rotation.abs() < 0.1, "{rotation}");
            for (actual, expected) in crop.iter().zip([0.1, 0.1, 0.9, 0.9]) {
                assert!((actual - expected).abs() < 0.003, "{actual} != {expected}");
            }
        }
    }

    #[test]
    fn rejects_images_without_distinctive_features() {
        let source = Rgb32FImage::from_pixel(100, 100, image::Rgb([0.5; 3]));
        let reference = RgbImage::from_pixel(100, 100, image::Rgb([128; 3]));
        assert!(estimate_geometry(&source, &reference).is_err());
    }
}

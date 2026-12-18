//! Refine the control point coordinates using paired, perceptual colour error.

use super::{Curves, Point, Rgb, quantile, sort_values, trim_edges};
use crate::bezier::PreparedBezier;
use crate::color::PreparedTransform;
use crate::geometry::resize_pair;
use anyhow::{Result, ensure};
use image::{Rgb32FImage, RgbImage};
use rand::{SeedableRng, rngs::StdRng, seq::index};
use rayon::prelude::*;

const MAX_THUMBNAIL_EDGE: u32 = 800;
const MAX_SAMPLES: usize = 12_000;
pub(super) const MAX_MOVABLE_ANCHORS: usize = 12;
const SCORE_CHUNK_SIZE: usize = 512;

const LMS: [[f64; 3]; 3] = [
    [0.4122214708, 0.5363325363, 0.0514459929],
    [0.2119034982, 0.6806995451, 0.1073969566],
    [0.0883024619, 0.2817188376, 0.6299787005],
];
const OKLAB: [[f64; 3]; 3] = [
    [0.2104542553, 0.7936177850, -0.0040720468],
    [1.9779984951, -2.4285922050, 0.4505937099],
    [0.0259040371, 0.7827717662, -0.8086757660],
];

fn matrix_product(matrix: [[f64; 3]; 3], rgb: Rgb) -> Rgb {
    matrix.map(|row| row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2])
}

fn oklab(linear_rgb: Rgb) -> Rgb {
    matrix_product(OKLAB, matrix_product(LMS, linear_rgb).map(f64::cbrt))
}

fn srgb_decode(value: f64) -> f64 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn sample_pairs<S: Send, T: Send>(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    sample: impl Fn(&[f32], &[u8]) -> (S, T) + Sync,
) -> Result<(Vec<S>, Vec<T>)> {
    let (source, target) = resize_pair(scan, reference, MAX_THUMBNAIL_EDGE)?;
    let source = trim_edges(&source, trim);
    let target = trim_edges(&target, trim);
    let count = source.as_raw().len() / 3;
    // Sample pairs without replacement, reproducibly on a fixed Rust build.
    // The Rust sampler need not generate the same indices as NumPy's PCG64.
    let indices: Vec<_> = if count > MAX_SAMPLES {
        index::sample(&mut StdRng::seed_from_u64(42), count, MAX_SAMPLES).into_vec()
    } else {
        (0..count).collect()
    };
    let samples: Vec<_> = indices
        .into_par_iter()
        .map(|index| {
            let start = 3 * index;
            sample(
                &source.as_raw()[start..start + 3],
                &target.as_raw()[start..start + 3],
            )
        })
        .collect();
    Ok(samples.into_iter().unzip())
}

fn sample_rgb_pairs(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    transform: &PreparedTransform,
) -> Result<(Vec<Rgb>, Vec<Rgb>)> {
    sample_pairs(scan, reference, trim, |input, output| {
        let working = transform.to_working_rgb([
            f64::from(input[0]),
            f64::from(input[1]),
            f64::from(input[2]),
        ]);
        let lab = oklab([
            srgb_decode(f64::from(output[0]) / 255.0),
            srgb_decode(f64::from(output[1]) / 255.0),
            srgb_decode(f64::from(output[2]) / 255.0),
        ]);
        (working, lab)
    })
}

/// Partially compensate for uncommon hues while retaining the whole image's
/// brightness and colour fidelity.
fn hue_weights(target_lab: &[Rgb]) -> Vec<f64> {
    let groups: Vec<_> = target_lab
        .iter()
        .map(|&[_, a, b]| {
            if a.hypot(b) < 0.025 {
                0
            } else {
                let hue = b.atan2(a).rem_euclid(std::f64::consts::TAU);
                (hue / std::f64::consts::TAU * 12.0).floor().min(11.0) as usize + 1
            }
        })
        .collect();
    let mut frequency = [0; 13];
    for &group in &groups {
        frequency[group] += 1;
    }
    let balanced: Vec<_> = groups
        .into_iter()
        .map(|group| 1.0 / (frequency[group] as f64 / target_lab.len() as f64 + 0.02).sqrt())
        .collect();
    let mean = balanced.iter().sum::<f64>() / balanced.len() as f64;
    balanced
        .into_iter()
        .map(|weight| 0.65 + 0.35 * weight / mean)
        .collect()
}

/// Minimize a hue-balanced Huber loss with a colour-bias penalty. Scoring
/// needs only clipped linear sRGB; applying and reversing the sRGB transfer
/// curve would cancel out before OKLab. Use separate partial sums per chunk
/// and combine them in order so parallel scheduling cannot affect the score.
fn score(
    mapped: &[Vec<f64>; 3],
    target_lab: &[Rgb],
    weights: &[f64],
    transform: &PreparedTransform,
) -> f64 {
    let partials: Vec<_> = target_lab
        .par_chunks(SCORE_CHUNK_SIZE)
        .enumerate()
        .map(|(chunk, target)| {
            let start = chunk * SCORE_CHUNK_SIZE;
            let (mut loss, mut bias_a, mut bias_b) = (0.0, 0.0, 0.0);
            for (index, &[l, a, b]) in target.iter().enumerate() {
                let i = start + index;
                let rgb =
                    transform.linear_working_to_srgb([mapped[0][i], mapped[1][i], mapped[2][i]]);
                let [actual_l, actual_a, actual_b] = oklab(rgb);
                let delta = [actual_l - l, actual_a - a, actual_b - b];
                let distance_squared = delta.iter().map(|v| v * v).sum::<f64>();
                loss += weights[i] * robust_loss(distance_squared);
                bias_a += delta[1];
                bias_b += delta[2];
            }
            [loss, bias_a, bias_b]
        })
        .collect();
    let totals = partials
        .into_iter()
        .fold([0.0; 3], |a, b| std::array::from_fn(|i| a[i] + b[i]));
    let [loss, bias_a, bias_b] = totals.map(|v| v / target_lab.len() as f64);
    loss + 0.25 * (bias_a * bias_a + bias_b * bias_b)
}

fn robust_loss(distance_squared: f64) -> f64 {
    let threshold = 0.08;
    if distance_squared <= threshold * threshold {
        distance_squared
    } else {
        2.0 * threshold * distance_squared.sqrt() - threshold * threshold
    }
}

/// On the neutral axis, perceptual OKLab luminance is the cube root of the
/// linear intensity. Optimize this lone degree of freedom with the same
/// robust error as the RGB path.
fn gray_score(mapped: &[Vec<f64>; 1], target: &[f64]) -> f64 {
    let partials: Vec<_> = mapped[0]
        .par_chunks(SCORE_CHUNK_SIZE)
        .zip(target.par_chunks(SCORE_CHUNK_SIZE))
        .map(|(mapped, target)| {
            mapped
                .iter()
                .zip(target)
                .map(|(&actual, &expected)| {
                    let delta = actual.cbrt() - expected;
                    robust_loss(delta * delta)
                })
                .sum::<f64>()
        })
        .collect();
    partials.into_iter().sum::<f64>() / target.len() as f64
}

fn map_channel(
    points: &[[f64; 2]],
    values: &[f64],
    transform: &PreparedTransform,
) -> Result<Vec<f64>> {
    let curve = PreparedBezier::new(points)?;
    // Cache the linear working-space channel so the unchanged channels
    // don't repeat the gamma decoding in every trial.
    Ok(values
        .iter()
        .map(|&x| transform.decode_working(curve.evaluate(x)))
        .collect())
}

pub(super) fn refine(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    curves: &mut Curves,
    trim: f64,
    transform: &PreparedTransform,
) -> Result<f64> {
    let (source, target_lab) = sample_rgb_pairs(scan, reference, trim, transform)?;
    let weights = hue_weights(&target_lab);
    let source: [Vec<f64>; 3] =
        std::array::from_fn(|channel| source.iter().map(|rgb| rgb[channel]).collect());
    refine_anchors(curves, &source, transform, |mapped| {
        score(mapped, &target_lab, &weights, transform)
    })
}

pub(super) fn refine_gray(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    curve: &mut Vec<Point>,
    trim: f64,
    transform: &PreparedTransform,
) -> Result<f64> {
    let (source, target) = sample_pairs(scan, reference, trim, |input, output| {
        (
            transform.to_working_gray(f64::from(input[0])),
            srgb_decode(f64::from(output[0]) / 255.0).cbrt(),
        )
    })?;
    refine_anchors(
        std::array::from_mut(curve),
        &[source],
        transform,
        |mapped| gray_score(mapped, &target),
    )
}

/// Refine the chosen number of curves using coordinate descent, preserving
/// monotone anchors. RGB uses three independent curves and monochrome one.
fn refine_anchors<const N: usize>(
    curves: &mut [Vec<Point>; N],
    source: &[Vec<f64>; N],
    transform: &PreparedTransform,
    score: impl Fn(&[Vec<f64>; N]) -> f64,
) -> Result<f64> {
    let ascending: [bool; N] = std::array::from_fn(|channel| {
        let curve = &curves[channel];
        curve
            .first()
            .zip(curve.last())
            .is_some_and(|(first, last)| first[1] < last[1])
    });
    for (curve, ascending) in curves.iter().zip(ascending) {
        ensure!(
            curve.windows(2).all(|p| {
                p[0][0] < p[1][0]
                    && if ascending {
                        p[0][1] <= p[1][1]
                    } else {
                        p[0][1] >= p[1][1]
                    }
            }),
            "Curve refinement requires increasing x and monotone y coordinates"
        );
    }

    let mut mapped: [Vec<f64>; N] = curves
        .iter()
        .zip(source)
        .map(|(curve, values)| map_channel(curve, values, transform))
        .collect::<Result<Vec<_>>>()?
        .try_into()
        .expect("One mapped sample list per curve");
    let mut best = score(&mapped);
    let widths: [f64; N] = std::array::from_fn(|channel| {
        let mut sorted = source[channel].clone();
        sort_values(&mut sorted);
        quantile(&sorted, 0.995) - quantile(&sorted, 0.005)
    });
    // If the user asked to retain a dense fit, refine a representative
    // subset rather than performing an unbounded coordinate search.
    let movable: [Vec<usize>; N] = std::array::from_fn(|channel| {
        let len = curves[channel].len();
        let count = len.min(MAX_MOVABLE_ANCHORS);
        (0..count).map(|i| i * (len - 1) / (count - 1)).collect()
    });
    let sweeps = if curves.iter().any(|curve| curve.len() > MAX_MOVABLE_ANCHORS) {
        1
    } else {
        3
    };

    for (fraction, vertical_step) in [
        (0.15, 0.12),
        (0.06, 0.05),
        (0.02, 0.02),
        (0.006, 0.006),
        (0.002, 0.002),
    ] {
        for sweep in 0..sweeps {
            let previous = best;
            for position in 0..N {
                // Rotate the starting channel between passes.
                let channel = (position + N - sweep % N) % N;
                let curve = &mut curves[channel];
                for &index in &movable[channel] {
                    for (axis, step) in [(0, widths[channel] * fraction), (1, vertical_step)] {
                        for direction in [-1.0, 1.0] {
                            let (low, high) = if axis == 0 {
                                let low = if index > 0 {
                                    curve[index - 1][0] + 1e-8
                                } else {
                                    0.0
                                };
                                let high = if index + 1 < curve.len() {
                                    curve[index + 1][0] - 1e-8
                                } else {
                                    1.0
                                };
                                (low, high)
                            } else {
                                let previous = index.checked_sub(1).map(|i| curve[i][1]);
                                let next = curve.get(index + 1).map(|p| p[1]);
                                let (low, high) = if ascending[channel] {
                                    (previous, next)
                                } else {
                                    (next, previous)
                                };
                                (low.unwrap_or(0.0), high.unwrap_or(1.0))
                            };
                            let coordinate = curve[index][axis];
                            if low > high {
                                continue;
                            }
                            let candidate = (coordinate + direction * step).clamp(low, high);
                            if candidate == coordinate {
                                continue;
                            }
                            curve[index][axis] = candidate;
                            let values = map_channel(curve, &source[channel], transform)?;
                            if values == mapped[channel] {
                                curve[index][axis] = coordinate;
                                continue;
                            }
                            let previous_values = std::mem::replace(&mut mapped[channel], values);
                            let error = score(&mapped);
                            if error < best {
                                best = error;
                            } else {
                                curve[index][axis] = coordinate;
                                mapped[channel] = previous_values;
                            }
                        }
                    }
                }
            }
            if best == previous {
                break;
            }
        }
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorTransform;
    use image::Rgb as Pixel;

    #[test]
    fn hue_weights_preserve_unit_mean() {
        let lab = [[0.5, 0.0, 0.0], [0.5, 0.1, 0.0], [0.5, 0.0, 0.0]];
        let weights = hue_weights(&lab);
        assert!(weights[1] > weights[0]);
        assert!((weights.iter().sum::<f64>() - 3.0).abs() < 1e-12);
    }

    #[test]
    fn refinement_improves_color_error_without_adding_anchors() {
        let scan = Rgb32FImage::from_fn(8, 8, |x, y| {
            Pixel([
                0.1 + x as f32 * 0.035,
                0.12 + y as f32 * 0.028,
                0.08 + (x + y) as f32 * 0.016,
            ])
        });
        let transform = ColorTransform::prophoto().prepare().unwrap();
        for ascending in [[false; 3], [true; 3], [true, false, true]] {
            let target = RgbImage::from_fn(8, 8, |x, y| {
                let working = transform.to_working_rgb(scan.get_pixel(x, y).0.map(f64::from));
                let mapped = std::array::from_fn(|channel| {
                    if ascending[channel] {
                        working[channel]
                    } else {
                        1.0 - working[channel]
                    }
                });
                Pixel(
                    transform
                        .from_working_rgb(mapped)
                        .map(|value| (value * 255.0).round() as u8),
                )
            });
            let mut curves: Curves = std::array::from_fn(|channel| {
                if ascending[channel] {
                    vec![[0.0, 0.1], [0.6, 0.9], [1.0, 1.0]]
                } else {
                    vec![[0.0, 0.9], [0.6, 0.1], [1.0, 0.0]]
                }
            });
            let (source, target_lab) = sample_rgb_pairs(&scan, &target, 0.0, &transform).unwrap();
            let weights = hue_weights(&target_lab);
            let error = |curves: &Curves| {
                let mapped = std::array::from_fn(|channel| {
                    let values: Vec<_> = source.iter().map(|rgb| rgb[channel]).collect();
                    map_channel(&curves[channel], &values, &transform).unwrap()
                });
                score(&mapped, &target_lab, &weights, &transform)
            };
            let initial_error = error(&curves);
            refine(&scan, &target, &mut curves, 0.0, &transform).unwrap();
            assert!(error(&curves) < initial_error);
            for (curve, ascending) in curves.iter().zip(ascending) {
                assert_eq!(curve.len(), 3);
                assert!(curve.windows(2).all(|p| p[0][0] < p[1][0]
                    && if ascending {
                        p[0][1] <= p[1][1]
                    } else {
                        p[0][1] >= p[1][1]
                    }));
            }
        }
    }

    #[test]
    fn gray_refinement_improves_luminance_error() {
        let scan = Rgb32FImage::from_fn(8, 8, |x, y| Pixel([0.1 + (x + y) as f32 * 0.035; 3]));
        let transform = ColorTransform::prophoto().prepare().unwrap();
        for ascending in [false, true] {
            let target = RgbImage::from_fn(8, 8, |x, y| {
                let working = transform.to_working_gray(f64::from(scan.get_pixel(x, y)[0]));
                let mapped = if ascending { working } else { 1.0 - working };
                let output = (transform.from_working_gray(mapped) * 255.0).round() as u8;
                Pixel([output; 3])
            });
            let mut curve = if ascending {
                vec![[0.0, 0.1], [0.6, 0.9], [1.0, 1.0]]
            } else {
                vec![[0.0, 0.9], [0.6, 0.1], [1.0, 0.0]]
            };
            let (source, target_lightness) = sample_pairs(&scan, &target, 0.0, |input, output| {
                (
                    transform.to_working_gray(f64::from(input[0])),
                    srgb_decode(f64::from(output[0]) / 255.0).cbrt(),
                )
            })
            .unwrap();
            let error = |curve: &[Point]| {
                let mapped = [map_channel(curve, &source, &transform).unwrap()];
                gray_score(&mapped, &target_lightness)
            };
            let initial_error = error(&curve);
            refine_gray(&scan, &target, &mut curve, 0.0, &transform).unwrap();
            assert!(error(&curve) < initial_error);
            assert_eq!(curve.len(), 3);
            assert!(curve.windows(2).all(|p| p[0][0] < p[1][0]
                && if ascending {
                    p[0][1] <= p[1][1]
                } else {
                    p[0][1] >= p[1][1]
                }));
        }
    }
}

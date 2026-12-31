//! Refine the control point coordinates using paired, perceptual colour error.

use super::{Curves, Point, Rgb, quantile, sort_values};
use crate::bezier::PreparedBezier;
use crate::color::{PreparedTransform, oklab, srgb_decode, srgb8_to_oklab};
use anyhow::{Result, ensure};
use image::{Rgb32FImage, RgbImage};
use rand::{SeedableRng, rngs::StdRng, seq::index};
use rayon::prelude::*;

pub(super) const MAX_SAMPLES: usize = 12_000;
pub(super) const MAX_MOVABLE_ANCHORS: usize = 12;
const SCORE_CHUNK_SIZE: usize = 512;

/// Map a sampling-grid pixel center to the nearest actual pixel center in an
/// aligned image. Integer arithmetic avoids rounding at image boundaries.
fn corresponding_pixel(coordinate: u32, grid_extent: u32, image_extent: u32) -> u32 {
    let image_extent = u64::from(image_extent);
    ((u64::from(coordinate) * image_extent + image_extent / 2) / u64::from(grid_extent)) as u32
}

pub(super) fn sample_pairs<S: Send, T: Send>(
    source: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    limit: usize,
    sample: impl Fn(&[f32], &[u8]) -> (S, T) + Sync,
) -> Result<(Vec<S>, Vec<T>)> {
    ensure!(
        source.width() > 0
            && source.height() > 0
            && reference.width() > 0
            && reference.height() > 0,
        "Cannot sample empty images"
    );
    ensure!(
        (0.0..0.5).contains(&trim),
        "Trim must be at least 0 and less than 0.5"
    );
    ensure!(limit > 0, "Sampling requires at least one pair");

    // Sample the smaller supplied grid and find corresponding pixels in both
    // aligned images without further averaging.
    let pixel_count = |(width, height): (u32, u32)| u64::from(width) * u64::from(height);
    let (width, height) = if pixel_count(source.dimensions()) <= pixel_count(reference.dimensions())
    {
        source.dimensions()
    } else {
        reference.dimensions()
    };
    let left = (f64::from(width) * trim) as u32;
    let top = (f64::from(height) * trim) as u32;
    let sample_width = (width - 2 * left) as usize;
    let sample_height = (height - 2 * top) as usize;
    let count = sample_width * sample_height;
    // Sample pairs without replacement, reproducibly on a fixed Rust build.
    // The Rust sampler need not generate the same indices as NumPy's PCG64.
    let indices: Vec<_> = if count > limit {
        index::sample(&mut StdRng::seed_from_u64(42), count, limit).into_vec()
    } else {
        (0..count).collect()
    };
    let samples: Vec<_> = indices
        .into_par_iter()
        .map(|index| {
            let x = left + (index % sample_width) as u32;
            let y = top + (index / sample_width) as u32;
            let input = source.get_pixel(
                corresponding_pixel(x, width, source.width()),
                corresponding_pixel(y, height, source.height()),
            );
            let output = reference.get_pixel(
                corresponding_pixel(x, width, reference.width()),
                corresponding_pixel(y, height, reference.height()),
            );
            sample(&input.0, &output.0)
        })
        .collect();
    Ok(samples.into_iter().unzip())
}

fn sample_rgb_pairs(
    source: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    transform: &PreparedTransform,
) -> Result<(Vec<Rgb>, Vec<Rgb>)> {
    sample_pairs(source, reference, trim, MAX_SAMPLES, |input, output| {
        let working = transform.to_working_rgb([
            f64::from(input[0]),
            f64::from(input[1]),
            f64::from(input[2]),
        ]);
        let lab = srgb8_to_oklab([output[0], output[1], output[2]]);
        (working, lab)
    })
}

/// Partially compensate for uncommon hue and lightness combinations while
/// retaining the whole image's brightness and colour fidelity.
fn color_weights(target_lab: &[Rgb]) -> Vec<f64> {
    const HUE_GROUPS: usize = 13;
    const LIGHTNESS_GROUPS: usize = 4;
    let groups: Vec<_> = target_lab
        .iter()
        .map(|&[l, a, b]| {
            let hue_group = if a.hypot(b) < 0.025 {
                0
            } else {
                let hue = b.atan2(a).rem_euclid(std::f64::consts::TAU);
                (hue / std::f64::consts::TAU * 12.0).floor().min(11.0) as usize + 1
            };
            let lightness_group = (l * LIGHTNESS_GROUPS as f64).floor() as usize;
            hue_group * LIGHTNESS_GROUPS + lightness_group.min(LIGHTNESS_GROUPS - 1)
        })
        .collect();
    let mut frequency = [0; HUE_GROUPS * LIGHTNESS_GROUPS];
    for &group in &groups {
        frequency[group] += 1;
    }
    let balanced: Vec<_> = groups
        .into_iter()
        .map(|group| {
            // Scale the frequency prior with the number of lightness groups.
            let frequency = frequency[group] as f64 / target_lab.len() as f64;
            1.0 / (frequency + 0.02 / LIGHTNESS_GROUPS as f64).sqrt()
        })
        .collect();
    let mean = balanced.iter().sum::<f64>() / balanced.len() as f64;
    balanced
        .into_iter()
        .map(|weight| 0.30 + 0.70 * weight / mean)
        .collect()
}

/// Minimize a colour-balanced Huber loss with a colour-bias penalty. Scoring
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

struct Source<const N: usize> {
    values: [Vec<f64>; N],
    widths: [f64; N],
}

impl<const N: usize> Source<N> {
    fn new(values: [Vec<f64>; N]) -> Self {
        let widths = std::array::from_fn(|channel| {
            let mut sorted = values[channel].clone();
            sort_values(&mut sorted);
            quantile(&sorted, 0.995) - quantile(&sorted, 0.005)
        });
        Self { values, widths }
    }
}

pub(super) struct RgbSamples {
    source: Source<3>,
    target_lab: Vec<Rgb>,
    weights: Vec<f64>,
}

impl RgbSamples {
    pub(super) fn len(&self) -> usize {
        self.target_lab.len()
    }

    pub(super) fn new(
        source: &Rgb32FImage,
        reference: &RgbImage,
        trim: f64,
        transform: &PreparedTransform,
    ) -> Result<Self> {
        let (source, target_lab) = sample_rgb_pairs(source, reference, trim, transform)?;
        let weights = color_weights(&target_lab);
        let source = Source::new(std::array::from_fn(|channel| {
            source.iter().map(|rgb| rgb[channel]).collect()
        }));
        Ok(Self {
            source,
            target_lab,
            weights,
        })
    }

    pub(super) fn refine(&self, curves: &mut Curves, transform: &PreparedTransform) -> Result<f64> {
        refine_anchors(curves, &self.source, transform, |mapped| {
            score(mapped, &self.target_lab, &self.weights, transform)
        })
    }
}

pub(super) struct GraySamples {
    source: Source<1>,
    target: Vec<f64>,
}

impl GraySamples {
    pub(super) fn len(&self) -> usize {
        self.target.len()
    }

    pub(super) fn new(
        source: &Rgb32FImage,
        reference: &RgbImage,
        trim: f64,
        transform: &PreparedTransform,
    ) -> Result<Self> {
        let (source, target) =
            sample_pairs(source, reference, trim, MAX_SAMPLES, |input, output| {
                (
                    transform.to_working_gray(f64::from(input[0])),
                    srgb_decode(f64::from(output[0]) / 255.0).cbrt(),
                )
            })?;
        Ok(Self {
            source: Source::new([source]),
            target,
        })
    }

    pub(super) fn refine(
        &self,
        curve: &mut Vec<Point>,
        transform: &PreparedTransform,
    ) -> Result<f64> {
        refine_anchors(
            std::array::from_mut(curve),
            &self.source,
            transform,
            |mapped| gray_score(mapped, &self.target),
        )
    }
}

/// Refine the chosen number of curves using coordinate descent, preserving
/// monotone anchors. RGB uses three independent curves and monochrome one.
fn refine_anchors<const N: usize>(
    curves: &mut [Vec<Point>; N],
    source: &Source<N>,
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
        .zip(&source.values)
        .map(|(curve, values)| map_channel(curve, values, transform))
        .collect::<Result<Vec<_>>>()?
        .try_into()
        .expect("One mapped sample list per curve");
    let mut best = score(&mapped);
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
                    for (axis, step) in [(0, source.widths[channel] * fraction), (1, vertical_step)]
                    {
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
                            let values = map_channel(curve, &source.values[channel], transform)?;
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
    fn sampling_keeps_exact_pixel_pairs_above_thumbnail_size() {
        let source = Rgb32FImage::from_fn(1001, 8, |x, y| Pixel([x as f32, y as f32, 0.0]));
        let reference = RgbImage::from_fn(1001, 8, |x, y| {
            Pixel([(x % 256) as u8, (x / 256) as u8, y as u8])
        });
        let (source, target) =
            sample_pairs(&source, &reference, 0.0, MAX_SAMPLES, |input, output| {
                (
                    (input[0] as u32, input[1] as u32),
                    (
                        u32::from(output[0]) + 256 * u32::from(output[1]),
                        u32::from(output[2]),
                    ),
                )
            })
            .unwrap();
        let expected: Vec<_> = (0..8)
            .flat_map(|y| (0..1001).map(move |x| (x, y)))
            .collect();
        assert_eq!(source, expected);
        assert_eq!(target, expected);
    }

    #[test]
    fn different_image_sizes_sample_corresponding_pixels_on_the_smaller_grid() {
        let source = Rgb32FImage::from_fn(2, 2, |x, y| Pixel([(x + 10 * y) as f32; 3]));
        let reference = RgbImage::from_fn(5, 3, |x, y| Pixel([(x + 10 * y) as u8; 3]));
        let (source, target) =
            sample_pairs(&source, &reference, 0.0, MAX_SAMPLES, |input, output| {
                (input[0] as u8, output[0])
            })
            .unwrap();
        assert_eq!(source, [0, 1, 10, 11]);
        assert_eq!(target, [1, 3, 21, 23]);

        let source = Rgb32FImage::from_fn(5, 3, |x, y| Pixel([(x + 10 * y) as f32; 3]));
        let reference = RgbImage::from_fn(2, 2, |x, y| Pixel([(x + 10 * y) as u8; 3]));
        let (source, target) =
            sample_pairs(&source, &reference, 0.0, MAX_SAMPLES, |input, output| {
                (input[0] as u8, output[0])
            })
            .unwrap();
        assert_eq!(source, [1, 3, 21, 23]);
        assert_eq!(target, [0, 1, 10, 11]);
    }

    #[test]
    fn sampling_trims_fractional_margins_and_rejects_empty_images() {
        let source = Rgb32FImage::from_fn(10, 6, |x, y| Pixel([(x + 10 * y) as f32; 3]));
        let reference = RgbImage::from_fn(10, 6, |x, y| Pixel([(x + 10 * y) as u8; 3]));
        let (samples, target) =
            sample_pairs(&source, &reference, 0.2, MAX_SAMPLES, |input, output| {
                (input[0] as u8, output[0])
            })
            .unwrap();
        let expected: Vec<_> = (1..5)
            .flat_map(|y| (2..8).map(move |x| x + y * 10))
            .collect();
        assert_eq!(samples, expected);
        assert_eq!(target, expected);
        assert!(
            sample_pairs(
                &Rgb32FImage::new(0, 6),
                &reference,
                0.0,
                MAX_SAMPLES,
                |_, _| ((), ())
            )
            .is_err()
        );
        assert!(
            sample_pairs(&source, &RgbImage::new(10, 0), 0.0, MAX_SAMPLES, |_, _| (
                (),
                ()
            ))
            .is_err()
        );
    }

    #[test]
    fn sampling_selects_12_000_unique_deterministic_pairs() {
        let source = Rgb32FImage::from_fn(401, 100, |x, y| Pixel([(x + 401 * y) as f32; 3]));
        let reference = RgbImage::from_fn(401, 100, |x, y| {
            let id = x + 401 * y;
            Pixel([(id % 256) as u8, (id / 256) as u8, 0])
        });
        let sample = |input: &[f32], output: &[u8]| {
            (
                input[0] as u32,
                u32::from(output[0]) + 256 * u32::from(output[1]),
            )
        };
        let first = sample_pairs(&source, &reference, 0.0, MAX_SAMPLES, sample).unwrap();
        let second = sample_pairs(&source, &reference, 0.0, MAX_SAMPLES, sample).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.0, first.1);
        assert_eq!(first.0.len(), MAX_SAMPLES);
        assert_eq!(
            first
                .0
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            MAX_SAMPLES
        );
    }

    #[test]
    fn color_weights_preserve_unit_mean_and_balance_lightness() {
        let lab = [
            [0.35, 0.1, 0.0],
            [0.85, 0.1, 0.0],
            [0.35, 0.1, 0.0],
            [0.35, 0.0, 0.1],
        ];
        let weights = color_weights(&lab);
        assert!(weights[1] > weights[0]);
        assert!(weights[3] > weights[0]);
        assert_eq!(weights[0], weights[2]);
        assert!((weights.iter().sum::<f64>() - lab.len() as f64).abs() < 1e-12);
    }

    #[test]
    fn refinement_improves_color_error_without_adding_anchors() {
        let source = Rgb32FImage::from_fn(8, 8, |x, y| {
            Pixel([
                0.1 + x as f32 * 0.035,
                0.12 + y as f32 * 0.028,
                0.08 + (x + y) as f32 * 0.016,
            ])
        });
        let transform = ColorTransform::prophoto().prepare().unwrap();
        for ascending in [[false; 3], [true; 3], [true, false, true]] {
            let target = RgbImage::from_fn(8, 8, |x, y| {
                let working = transform.to_working_rgb(source.get_pixel(x, y).0.map(f64::from));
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
            let (samples, target_lab) =
                sample_rgb_pairs(&source, &target, 0.0, &transform).unwrap();
            let weights = color_weights(&target_lab);
            let error = |curves: &Curves| {
                let mapped = std::array::from_fn(|channel| {
                    let values: Vec<_> = samples.iter().map(|rgb| rgb[channel]).collect();
                    map_channel(&curves[channel], &values, &transform).unwrap()
                });
                score(&mapped, &target_lab, &weights, &transform)
            };
            let initial_error = error(&curves);
            RgbSamples::new(&source, &target, 0.0, &transform)
                .unwrap()
                .refine(&mut curves, &transform)
                .unwrap();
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
        let source = Rgb32FImage::from_fn(8, 8, |x, y| Pixel([0.1 + (x + y) as f32 * 0.035; 3]));
        let transform = ColorTransform::prophoto().prepare().unwrap();
        for ascending in [false, true] {
            let target = RgbImage::from_fn(8, 8, |x, y| {
                let working = transform.to_working_gray(f64::from(source.get_pixel(x, y)[0]));
                let mapped = if ascending { working } else { 1.0 - working };
                let output = (transform.from_working_gray(mapped) * 255.0).round() as u8;
                Pixel([output; 3])
            });
            let mut curve = if ascending {
                vec![[0.0, 0.1], [0.6, 0.9], [1.0, 1.0]]
            } else {
                vec![[0.0, 0.9], [0.6, 0.1], [1.0, 0.0]]
            };
            let (samples, target_lightness) =
                sample_pairs(&source, &target, 0.0, MAX_SAMPLES, |input, output| {
                    (
                        transform.to_working_gray(f64::from(input[0])),
                        srgb_decode(f64::from(output[0]) / 255.0).cbrt(),
                    )
                })
                .unwrap();
            let error = |curve: &[Point]| {
                let mapped = [map_channel(curve, &samples, &transform).unwrap()];
                gray_score(&mapped, &target_lightness)
            };
            let initial_error = error(&curve);
            GraySamples::new(&source, &target, 0.0, &transform)
                .unwrap()
                .refine(&mut curve, &transform)
                .unwrap();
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

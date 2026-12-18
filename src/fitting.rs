//! Fit compact ProPhoto RGB curves to scanner negatives and reference images.

mod optimize;
mod simplify;

use crate::color::{ColorTransform, PreparedTransform, is_monochrome};
use crate::geometry::resize_pair;
use crate::settings::CurveSet;
use anyhow::{Result, ensure};
use image::{ImageBuffer, Pixel, Rgb32FImage, RgbImage};
use rayon::prelude::*;
use std::borrow::Cow;

const MAX_HISTOGRAM_SAMPLES: usize = 1_000_000;
const MAX_PAIRED_EDGE: u32 = 850;

type Point = [f64; 2];
type Curves = [Vec<Point>; 3];
type Rgb = [f64; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum FitMethod {
    Paired,
    Histogram,
    Optimize,
}

/// Fit editable control points in the standard ProPhoto working space.
///
/// The paired and optimize methods require scan and reference to have the
/// same geometry. The scan must be normalized linear RGB and the reference
/// must be display-encoded sRGB.
pub fn fit_curves(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    points: usize,
    trim: f64,
    max_control_points: usize,
    method: FitMethod,
) -> Result<CurveSet> {
    ensure!(
        (2..=1024).contains(&points),
        "Fitting requires 2 to 1024 sample points"
    );
    ensure!(
        (0.0..0.5).contains(&trim),
        "Trim must be at least 0 and less than 0.5"
    );
    ensure!(
        max_control_points != 1,
        "A curve requires at least two control points"
    );
    ensure!(
        scan.width() > 0 && scan.height() > 0 && reference.width() > 0 && reference.height() > 0,
        "Cannot fit empty images"
    );

    let working = ColorTransform::prophoto().prepare()?;
    if is_monochrome(scan.as_raw()) && is_monochrome(reference.as_raw()) {
        let (source, target) = match method {
            FitMethod::Histogram => gray_histogram_samples(scan, reference, trim, &working),
            FitMethod::Paired | FitMethod::Optimize => paired_samples(
                scan,
                reference,
                trim,
                |pixel| working.to_working_gray(f64::from(pixel[0])),
                |pixel| working.reference_gray_to_working(f64::from(pixel[0]) / 255.0),
            )?,
        };
        let mut gray = fit_channel(source, target, points, max_control_points, method)?;
        if method == FitMethod::Optimize {
            optimize::refine_gray(scan, reference, &mut gray, trim, &working)?;
        }
        return Ok(CurveSet::Monochrome { gray });
    }

    let (source, target) = match method {
        FitMethod::Histogram => histogram_samples(scan, reference, trim, &working),
        FitMethod::Paired | FitMethod::Optimize => paired_samples(
            scan,
            reference,
            trim,
            |p| working.to_working_rgb([f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]),
            |p| {
                working.reference_to_working([
                    f64::from(p[0]) / 255.0,
                    f64::from(p[1]) / 255.0,
                    f64::from(p[2]) / 255.0,
                ])
            },
        )?,
    };

    let channels = (0..3_usize)
        .into_par_iter()
        .map(|channel| {
            let source: Vec<_> = source.iter().map(|pixel| pixel[channel]).collect();
            let target: Vec<_> = target.iter().map(|pixel| pixel[channel]).collect();
            fit_channel(source, target, points, max_control_points, method)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut channels: Curves = channels.try_into().expect("Exactly three RGB channels");

    if method == FitMethod::Optimize {
        optimize::refine(scan, reference, &mut channels, trim, &working)?;
    }
    let [red, green, blue] = channels;
    Ok(CurveSet::Rgb { red, green, blue })
}

fn fit_channel(
    source: Vec<f64>,
    target: Vec<f64>,
    points: usize,
    max_control_points: usize,
    method: FitMethod,
) -> Result<Vec<Point>> {
    let curve = if method == FitMethod::Histogram {
        fit_histogram_channel(source, target, points)
    } else {
        fit_paired_channel(source, target, points)
    };
    if max_control_points == 0 {
        Ok(curve)
    } else {
        simplify::simplify(&curve, max_control_points, method == FitMethod::Optimize)
    }
}

/// Crop fractional margins while avoiding a full-image copy for zero trim.
fn trim_edges<P: Pixel + 'static>(
    image: &ImageBuffer<P, Vec<P::Subpixel>>,
    trim: f64,
) -> Cow<'_, ImageBuffer<P, Vec<P::Subpixel>>>
where
    P::Subpixel: 'static,
{
    let left = (image.width() as f64 * trim) as u32;
    let top = (image.height() as f64 * trim) as u32;
    if left == 0 && top == 0 {
        Cow::Borrowed(image)
    } else {
        Cow::Owned(
            image::imageops::crop_imm(
                image,
                left,
                top,
                image.width() - 2 * left,
                image.height() - 2 * top,
            )
            .to_image(),
        )
    }
}

fn sample_pixels<P: Pixel + Sync, T: Send>(
    image: &ImageBuffer<P, Vec<P::Subpixel>>,
    trim: f64,
    limit: usize,
    transform: impl Fn(P) -> T + Sync,
) -> Vec<T>
where
    P::Subpixel: Sync,
{
    let left = (image.width() as f64 * trim) as u32;
    let top = (image.height() as f64 * trim) as u32;
    let width = (image.width() - 2 * left) as usize;
    let height = (image.height() - 2 * top) as usize;
    let count = width * height;
    let samples = limit.min(count);
    // Sample uniformly across the row-major pixel sequence, including both
    // ends. Use integer arithmetic to avoid resampling the same coordinates.
    (0..samples)
        .into_par_iter()
        .map(|sample| {
            let index = if samples > 1 {
                (sample as u128 * (count - 1) as u128 / (samples - 1) as u128) as usize
            } else {
                0
            };
            let (x, y) = (left + (index % width) as u32, top + (index / width) as u32);
            transform(*image.get_pixel(x, y))
        })
        .collect()
}

fn histogram_samples(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    working: &PreparedTransform,
) -> (Vec<Rgb>, Vec<Rgb>) {
    let source = sample_pixels(scan, trim, MAX_HISTOGRAM_SAMPLES, |pixel| {
        working.to_working_rgb(pixel.0.map(f64::from))
    });
    let target = sample_pixels(reference, 0.0, MAX_HISTOGRAM_SAMPLES, |pixel| {
        // The histogram sampler in the reference implementation normalizes
        // an 8-bit image in single precision before the working conversion.
        working.reference_to_working(pixel.0.map(|value| f64::from(f32::from(value) / 255.0)))
    });
    (source, target)
}

fn gray_histogram_samples(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    working: &PreparedTransform,
) -> (Vec<f64>, Vec<f64>) {
    let source = sample_pixels(scan, trim, MAX_HISTOGRAM_SAMPLES, |pixel| {
        working.to_working_gray(f64::from(pixel[0]))
    });
    let target = sample_pixels(reference, 0.0, MAX_HISTOGRAM_SAMPLES, |pixel| {
        working.reference_gray_to_working(f64::from(f32::from(pixel[0]) / 255.0))
    });
    (source, target)
}

fn paired_samples<T: Send>(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    source_transform: impl Fn(&[f32]) -> T + Send + Sync,
    target_transform: impl Fn(&[u8]) -> T + Send + Sync,
) -> Result<(Vec<T>, Vec<T>)> {
    let source = trim_edges(scan, trim);
    let target = trim_edges(reference, trim);
    let (source, target) = resize_pair(&source, &target, MAX_PAIRED_EDGE)?;
    let source = source
        .as_raw()
        .par_chunks_exact(3)
        .map(source_transform)
        .collect();
    let target = target
        .as_raw()
        .par_chunks_exact(3)
        .map(target_transform)
        .collect();
    Ok((source, target))
}

fn extend_endpoints(curve: &mut Vec<Point>) {
    if curve[0][0] > 0.0 {
        curve.insert(0, [0.0, curve[0][1]]);
    }
    let last = *curve.last().expect("A fitted curve has anchors");
    if last[0] < 1.0 {
        curve.push([1.0, last[1]]);
    }
}

/// Linearly interpolate a quantile of already-sorted values.
fn quantile(sorted: &[f64], fraction: f64) -> f64 {
    let position = (sorted.len() - 1) as f64 * fraction;
    let low = position.floor() as usize;
    let high = (low + 1).min(sorted.len() - 1);
    let t = position - low as f64;
    let delta = sorted[high] - sorted[low];
    if t >= 0.5 {
        sorted[high] - delta * (1.0 - t)
    } else {
        sorted[low] + delta * t
    }
}

fn sort_values(values: &mut [f64]) {
    values.sort_unstable_by(f64::total_cmp);
}

fn median(values: &mut [f64]) -> f64 {
    sort_values(values);
    median_sorted(values)
}

fn median_sorted(values: &[f64]) -> f64 {
    if values.len().is_multiple_of(2) {
        (values[values.len() / 2 - 1] + values[values.len() / 2]) / 2.0
    } else {
        values[values.len() / 2]
    }
}

fn constant_curve(value: f64) -> Vec<Point> {
    vec![[0.0, value], [1.0, value]]
}

fn fit_histogram_channel(mut source: Vec<f64>, mut target: Vec<f64>, points: usize) -> Vec<Point> {
    sort_values(&mut source);
    sort_values(&mut target);
    if source.first() == source.last() {
        return constant_curve(median_sorted(&target));
    }

    let knots: Vec<Point> = (0..points)
        .map(|index| {
            let q = index as f64 / (points - 1) as f64;
            [quantile(&source, q), quantile(&target, 1.0 - q)]
        })
        .collect();
    // Several percentiles can have an identical input intensity. Combine
    // their outputs into a single anchor using the median.
    let mut curve = Vec::new();
    for group in knots.chunk_by(|a, b| a[0] == b[0]) {
        let mut ys: Vec<_> = group.iter().map(|point| point[1]).collect();
        curve.push([group[0][0], median(&mut ys)]);
    }
    if curve.len() == 1 {
        return constant_curve(median_sorted(&target));
    }
    extend_endpoints(&mut curve);
    curve
}

/// Pool adjacent weighted medians until the entire curve is descending.
fn descending_medians(medians: &[f64], counts: &[usize]) -> Vec<f64> {
    let mut blocks: Vec<(f64, usize, usize)> = Vec::new();
    for (&value, &count) in medians.iter().zip(counts) {
        blocks.push((value, count, 1));
        while blocks.len() > 1 && blocks[blocks.len() - 2].0 < blocks[blocks.len() - 1].0 {
            let right = blocks.pop().unwrap();
            let left = blocks.pop().unwrap();
            let count = left.1 + right.1;
            let value = (left.0 * left.1 as f64 + right.0 * right.1 as f64) / count as f64;
            blocks.push((value, count, left.2 + right.2));
        }
    }
    blocks
        .into_iter()
        .flat_map(|(value, _, n)| std::iter::repeat_n(value, n))
        .collect()
}

fn fit_paired_channel(source: Vec<f64>, mut target: Vec<f64>, points: usize) -> Vec<Point> {
    let mut sorted = source.clone();
    sort_values(&mut sorted);
    let mut centers: Vec<_> = (0..points)
        .map(|index| quantile(&sorted, index as f64 / (points - 1) as f64))
        .collect();
    centers.dedup();
    if centers.len() == 1 {
        return constant_curve(median(&mut target));
    }

    let boundaries: Vec<_> = centers
        .windows(2)
        .map(|pair| (pair[0] + pair[1]) / 2.0)
        .collect();
    let mut bins = vec![Vec::new(); centers.len()];
    for (input, output) in source.into_iter().zip(target) {
        let index = boundaries.partition_point(|&boundary| boundary <= input);
        bins[index].push(output);
    }
    let (mut occupied, mut medians, mut counts) = (Vec::new(), Vec::new(), Vec::new());
    for (center, mut bin) in centers.into_iter().zip(bins) {
        if !bin.is_empty() {
            occupied.push(center);
            medians.push(median(&mut bin));
            counts.push(bin.len());
        }
    }
    let medians = descending_medians(&medians, &counts);
    let mut curve: Vec<Point> = occupied
        .into_iter()
        .zip(medians)
        .map(|(x, y)| [x, y])
        .collect();
    extend_endpoints(&mut curve);
    curve
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb as Pixel;

    #[test]
    fn histogram_matches_reverse_percentiles() {
        let curve = fit_histogram_channel(vec![0.1, 0.2, 0.3], vec![0.2, 0.5, 0.8], 3);
        assert_eq!(
            curve,
            [[0.0, 0.8], [0.1, 0.8], [0.2, 0.5], [0.3, 0.2], [1.0, 0.2]]
        );
    }

    #[test]
    fn constant_negative_gives_constant_output() {
        let curve = fit_paired_channel(vec![0.2; 3], vec![0.7, 0.4, 0.3], 65);
        assert_eq!(curve, [[0.0, 0.4], [1.0, 0.4]]);
    }

    #[test]
    fn paired_fit_pools_nonmonotone_bins() {
        let curve = fit_paired_channel(vec![0.2, 0.2, 0.4, 0.6], vec![0.0, 0.2, 0.7, 0.0], 4);
        assert!(
            curve
                .windows(2)
                .all(|p| p[0][0] < p[1][0] && p[0][1] >= p[1][1])
        );
    }

    #[test]
    fn neutral_scan_and_reference_fit_one_curve_in_each_method() {
        let scan = Rgb32FImage::from_fn(8, 8, |x, y| Pixel([0.1 + (x + y) as f32 * 0.035; 3]));
        let transform = ColorTransform::prophoto().prepare().unwrap();
        let reference = RgbImage::from_fn(8, 8, |x, y| {
            let input = transform.to_working_gray(f64::from(scan.get_pixel(x, y)[0]));
            Pixel([(transform.from_working_gray(1.0 - input) * 255.0).round() as u8; 3])
        });
        for method in [FitMethod::Histogram, FitMethod::Paired, FitMethod::Optimize] {
            let curves = fit_curves(&scan, &reference, 65, 0.0, 6, method).unwrap();
            let CurveSet::Monochrome { gray } = curves else {
                panic!("Pure monochrome images should fit one intensity curve");
            };
            assert!((2..=6).contains(&gray.len()));
            assert!(
                gray.windows(2)
                    .all(|p| p[0][0] < p[1][0] && p[0][1] >= p[1][1])
            );
        }
    }

    #[test]
    fn tinted_reference_or_scan_retains_rgb_fitting() {
        let gray_scan = Rgb32FImage::from_pixel(8, 8, Pixel([0.3; 3]));
        let gray_reference = RgbImage::from_pixel(8, 8, Pixel([200; 3]));
        let tinted_scan = Rgb32FImage::from_pixel(8, 8, Pixel([0.3, 0.4, 0.3]));
        let tinted_reference = RgbImage::from_pixel(8, 8, Pixel([200, 190, 180]));
        for (scan, reference) in [
            (&gray_scan, &tinted_reference),
            (&tinted_scan, &gray_reference),
        ] {
            let curves = fit_curves(scan, reference, 65, 0.0, 6, FitMethod::Paired).unwrap();
            assert!(matches!(curves, CurveSet::Rgb { .. }));
        }
    }
}

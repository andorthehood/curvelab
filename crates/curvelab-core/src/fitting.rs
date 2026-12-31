//! Fit compact curves in the selected working space to aligned image pairs.

mod adjustment;
mod optimize;
mod simplify;

use crate::color::{ColorTransform, PreparedTransform, is_monochrome, srgb8_to_oklab};
use crate::diagnostics::Diagnostics;
use crate::geometry::{resize_pair, resize_reference};
use crate::renderer::render_curves;
use crate::settings::{CurveSet, Settings};
use anyhow::{Result, ensure};
use image::{ImageBuffer, Pixel, Rgb32FImage, RgbImage};
use rayon::prelude::*;
use serde::Serialize;
use serde_json::json;
use std::{borrow::Cow, collections::BTreeMap};

const MAX_PAIRED_EDGE: u32 = 850;
const PREVIEW_WIDTH: u32 = 800;
const CALIBRATION_CONTROL_POINTS: usize = 6;

// Calibrated by visually reviewing two- through six-point fits for eight scanner
// samples against their six-point fits, then measuring every rejected reduction.
// The smallest worst-channel difference was 14 in 800-pixel-wide quality-95
// JPEG previews (Spain, four points), and 13 when remeasured on the uncompressed
// area-resampled sRGB previews used here. The default is the largest integer
// strictly below that runtime boundary, independent of JPEG export quality.
pub const DEFAULT_CONTROL_POINT_TOLERANCE: u8 = 12;
/// Divide each image dimension by this factor for optimizer sampling.
pub const DEFAULT_DOWNSAMPLE: f64 = 2.0;

type Point = [f64; 2];
type Curves = [Vec<Point>; 3];
type Rgb = [f64; 3];

#[derive(Clone, Debug)]
pub struct FitOptions {
    pub points: usize,
    pub trim: f64,
    pub max_control_points: Option<usize>,
    pub tolerance: u8,
    /// Divide the dimensions used for optimizer sampling by this factor.
    pub downsample: f64,
    pub color_transform: ColorTransform,
}

impl Default for FitOptions {
    fn default() -> Self {
        Self {
            points: 65,
            trim: 0.0,
            max_control_points: None,
            tolerance: DEFAULT_CONTROL_POINT_TOLERANCE,
            downsample: DEFAULT_DOWNSAMPLE,
            color_transform: ColorTransform::prophoto(),
        }
    }
}

impl FitOptions {
    /// Validate numeric fitting options before processing either input.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (2..=1024).contains(&self.points),
            "--points must be between 2 and 1024"
        );
        ensure!(
            (0.0..0.5).contains(&self.trim),
            "--trim must be at least 0 and less than 0.5"
        );
        ensure!(
            self.max_control_points != Some(1),
            "--max-control-points must be 0 or at least 2"
        );
        ensure!(
            self.downsample.is_finite() && self.downsample >= 1.0,
            "--downsample must be finite and at least 1"
        );
        Ok(())
    }
}

/// Fit editable curves and, for RGB fitting, refine the relative
/// input color matrix. A matrix candidate is accepted only when the rendered
/// preview improves on the curve-only fit without increasing either RGB or
/// perceptual error.
/// Monochrome fitting uses the supplied transform unchanged.
/// The source image and reference must have the same geometry and contain normalized
/// linear RGB and display-encoded sRGB, respectively.
pub fn fit(
    source: &Rgb32FImage,
    reference: &RgbImage,
    options: &FitOptions,
) -> Result<(CurveSet, ColorTransform)> {
    fit_with_report(source, reference, options, None)
}

/// Fit the same curves while optionally recording candidate decisions and previews.
pub fn fit_with_report(
    source: &Rgb32FImage,
    reference: &RgbImage,
    options: &FitOptions,
    mut report: Option<&mut Diagnostics>,
) -> Result<(CurveSet, ColorTransform)> {
    options.validate()?;
    let FitOptions {
        points,
        trim,
        downsample,
        ref color_transform,
        ..
    } = *options;

    ensure!(
        source.width() > 0
            && source.height() > 0
            && reference.width() > 0
            && reference.height() > 0,
        "Cannot fit empty images"
    );

    let working = color_transform.prepare()?;
    let dense = initial_curves(source, reference, points, trim, &working)?;
    let (optimizer_source, optimizer_reference) = optimizer_pair(source, reference, downsample)?;
    let (curves, baseline_preview) = fit_curve_baseline(
        source,
        &optimizer_source,
        &optimizer_reference,
        &dense,
        options,
        &working,
        report.as_deref_mut(),
    )?;
    let candidates = adjustment::candidates(
        &optimizer_source,
        &optimizer_reference,
        trim,
        color_transform,
        &curves,
    )?;
    drop(optimizer_source);
    drop(optimizer_reference);
    choose_matrix_fit(
        source,
        reference,
        curves,
        color_transform.clone(),
        baseline_preview,
        candidates,
        report,
    )
}

fn channel_values<T: Serialize>(
    curves: &CurveSet,
    value: impl Fn(&[Point]) -> T,
) -> serde_json::Value {
    match curves {
        CurveSet::Monochrome { gray, .. } => json!({"gray": value(gray)}),
        CurveSet::Rgb {
            red, green, blue, ..
        } => json!({
            "red": value(red), "green": value(green), "blue": value(blue),
        }),
    }
}

#[derive(Serialize)]
struct CurveCandidate {
    limit: usize,
    anchors: serde_json::Value,
    score: f64,
    max_difference_baseline: Option<u8>,
    max_difference_six: Option<u8>,
    decision: &'static str,
}

fn polarity(points: &[Point]) -> &'static str {
    let first = points[0][1];
    let last = points[points.len() - 1][1];
    if first < last {
        "ascending"
    } else if first > last {
        "descending"
    } else {
        "constant"
    }
}

/// Choose the fewest curve anchors whose preview meets the calibrated
/// worst-channel tolerance. No ceiling allows all sampled points; zero
/// explicitly retains the dense curves.
fn fit_curve_baseline(
    source: &Rgb32FImage,
    optimizer_source: &Rgb32FImage,
    optimizer_reference: &RgbImage,
    dense: &CurveSet,
    options: &FitOptions,
    working: &PreparedTransform,
    report: Option<&mut Diagnostics>,
) -> Result<(CurveSet, Option<RgbImage>)> {
    let FitOptions {
        trim,
        max_control_points,
        tolerance,
        ref color_transform,
        ..
    } = *options;
    let mut prepared =
        PreparedFit::new(optimizer_source, optimizer_reference, dense, trim, working)?;
    let mut measured = Vec::new();
    let mut fit = |limit, measured: &mut Vec<CurveCandidate>| {
        let candidate = prepared.finish(limit, working)?;
        if report.is_some() {
            measured.push(CurveCandidate {
                limit,
                anchors: channel_values(&candidate.curves, |points| points.len()),
                score: candidate.score,
                max_difference_baseline: None,
                max_difference_six: None,
                decision: "baseline comparison",
            });
        }
        Ok::<_, anyhow::Error>(candidate)
    };
    let dense_count = largest_curve(dense);
    let maximum = max_control_points.unwrap_or(dense_count).min(dense_count);
    let limits = if max_control_points == Some(0) {
        vec![0]
    } else if maximum == 2 {
        vec![2]
    } else {
        baseline_limits(maximum, max_control_points.is_none())
    };
    let mut fitted = BTreeMap::new();
    let mut best = None::<(usize, f64)>;
    for limit in limits {
        let candidate = fit(limit, &mut measured)?;
        if best.is_none_or(|(_, score)| candidate.score < score) {
            best = Some((limit, candidate.score));
        }
        fitted.insert(limit, candidate.curves);
    }

    let (baseline_limit, _) = best.expect("At least one baseline fit");
    let baseline = fitted[&baseline_limit].clone();
    let baseline_count = largest_curve(&baseline);
    let mut selected_limit = baseline_limit;
    let mut selected = baseline;
    let mut selected_preview = None;
    if baseline_count > 2 && max_control_points != Some(0) {
        let baseline_preview = preview(source, &selected, color_transform)?;

        // A richer fit can differ from six even when its reference score improves.
        // Reductions below six must also preserve the calibrated six-point preview.
        let calibration_preview = if maximum >= CALIBRATION_CONTROL_POINTS {
            if let std::collections::btree_map::Entry::Vacant(entry) =
                fitted.entry(CALIBRATION_CONTROL_POINTS)
            {
                entry.insert(fit(CALIBRATION_CONTROL_POINTS, &mut measured)?.curves);
            }
            Some(preview(
                source,
                &fitted[&CALIBRATION_CONTROL_POINTS],
                color_transform,
            )?)
        } else {
            None
        };

        for limit in 2..baseline_count {
            let candidate = match fitted.remove(&limit) {
                Some(curves) => curves,
                None => fit(limit, &mut measured)?.curves,
            };
            let candidate_preview = preview(source, &candidate, color_transform)?;
            let difference = maximum_channel_difference(&candidate_preview, &baseline_preview);
            let calibration_difference = if difference <= tolerance
                && largest_curve(&candidate) < CALIBRATION_CONTROL_POINTS
            {
                calibration_preview
                    .as_ref()
                    .map(|calibration| maximum_channel_difference(&candidate_preview, calibration))
            } else {
                None
            };
            let decision = if difference > tolerance {
                "exceeds baseline tolerance"
            } else if calibration_difference.is_some_and(|value| value > tolerance) {
                "exceeds six-point tolerance"
            } else {
                "first candidate within tolerance"
            };
            if let Some(record) = measured.iter_mut().find(|record| record.limit == limit) {
                record.max_difference_baseline = Some(difference);
                record.max_difference_six = calibration_difference;
                record.decision = decision;
            }
            if difference <= tolerance
                && calibration_difference.is_none_or(|value| value <= tolerance)
            {
                selected_limit = limit;
                selected = candidate;
                selected_preview = Some(candidate_preview);
                break;
            }
        }
        if selected_preview.is_none() {
            selected_preview = Some(baseline_preview);
        }
    }
    if let Some(report) = report {
        let reason = if max_control_points == Some(0) {
            "dense curves requested"
        } else if baseline_count == 2 {
            "baseline already has the minimum anchor count"
        } else if selected_limit == baseline_limit {
            "no smaller candidate passed the tolerance checks"
        } else {
            "first candidate within tolerance"
        };
        for candidate in &mut measured {
            if candidate.limit == selected_limit {
                candidate.decision = reason;
            } else if candidate.limit == baseline_limit {
                candidate.decision = "lowest baseline score";
            }
        }
        let sample_pairs = match &prepared {
            PreparedFit::Monochrome { samples, .. } => samples.len(),
            PreparedFit::Rgb { samples, .. } => samples.len(),
        };
        report.fitting = Some(json!({
            "working_color_space": color_transform.working_color_space,
            "points": options.points,
            "downsample": options.downsample,
            "optimizer_source_dimensions": optimizer_source.dimensions(),
            "optimizer_reference_dimensions": optimizer_reference.dimensions(),
            "sample_pairs": sample_pairs,
            "trim": trim,
            "tolerance": tolerance,
            "max_control_points": max_control_points,
            "initial_polarity": channel_values(dense, polarity),
            "baseline_limit": baseline_limit,
            "selected_limit": selected_limit,
            "selection_reason": reason,
            "candidates": measured,
        }));
    }
    Ok((selected, selected_preview))
}

/// Use the same native-to-preview rendering as adaptive anchor selection,
/// checking displayed colors after resampling instead of pointwise sample loss.
fn choose_matrix_fit(
    source: &Rgb32FImage,
    reference: &RgbImage,
    curves: CurveSet,
    transform: ColorTransform,
    baseline_preview: Option<RgbImage>,
    candidates: Vec<adjustment::Candidate>,
    mut report: Option<&mut Diagnostics>,
) -> Result<(CurveSet, ColorTransform)> {
    if candidates.is_empty() && report.is_none() {
        return Ok((curves, transform));
    }
    let baseline = match baseline_preview {
        Some(image) => image,
        None => preview(source, &curves, &transform)?,
    };
    let target = if reference.dimensions() == baseline.dimensions() {
        Cow::Borrowed(reference)
    } else {
        Cow::Owned(resize_reference(
            reference,
            baseline.width(),
            baseline.height(),
        )?)
    };
    let target_lab: Vec<_> = target
        .as_raw()
        .par_chunks_exact(3)
        .map(|pixel| srgb8_to_oklab([pixel[0], pixel[1], pixel[2]]))
        .collect();
    let reference_error = preview_error(&baseline, &target, &target_lab);
    let mut best_error = reference_error;
    let mut measured = Vec::new();
    let mut preview_index = None;
    let mut selected_index = None;
    let mut best = (curves, transform);
    for (index, candidate) in candidates.into_iter().enumerate() {
        let adjustment::Candidate {
            curves,
            transform,
            balance,
            score,
            sample_pairs,
        } = candidate;
        let identical = curves == best.0 && transform == best.1;
        if identical && report.is_none() {
            continue;
        }
        let candidate = preview(source, &curves, &transform)?;
        let error = preview_error(&candidate, &target, &target_lab);
        let accepted = !identical && error.improves(reference_error) && error.prefers(best_error);
        if let Some(report) = report.as_deref_mut() {
            let decision = if identical {
                "identical to current best"
            } else if error.rgb > reference_error.rgb {
                "mean RGB error increased"
            } else if error.perceptual > reference_error.perceptual {
                "mean OKLab error increased"
            } else if !error.improves(reference_error) {
                "no improvement over curve-only fit"
            } else if accepted {
                "accepted"
            } else {
                "current best has lower error or ties"
            };
            measured.push(json!({
                "index": index,
                "balance": balance,
                "score": score,
                "sample_pairs": sample_pairs,
                "matrix": transform.input_adjustment_matrix,
                "curves": curves,
                "errors": error,
                "decision": decision,
            }));
            if preview_index.is_none() || accepted {
                report.previews.insert("matrix-candidate.jpg", candidate);
                preview_index = Some(index);
            }
        }
        if accepted {
            best_error = error;
            best = (curves, transform);
            selected_index = Some(index);
        }
    }
    if let Some(report) = report {
        let (status, reason) = if matches!(best.0, CurveSet::Monochrome { .. }) {
            ("skipped", "monochrome input requires no RGB adjustment")
        } else if measured.is_empty() {
            ("skipped", "initial matrix outside optimizer range")
        } else if selected_index.is_some() {
            (
                "accepted",
                "lowest mean OKLab error, then RGB error, without worsening either baseline metric",
            )
        } else {
            ("retained", "no candidate improved on the curve-only fit")
        };
        report.matrix = Some(json!({
            "status": status,
            "reason": reason,
            "baseline_errors": reference_error,
            "candidates": measured,
            "selected_candidate": selected_index,
            "preview_candidate": preview_index,
            "final_matrix": best.1.input_adjustment_matrix,
            "final_errors": best_error,
        }));
        report.aligned_source(source, baseline.dimensions())?;
        report.previews.insert("reference.jpg", target.into_owned());
        report.previews.insert("curve-only.jpg", baseline);
    }
    Ok(best)
}

#[derive(Clone, Copy, Debug, Serialize)]
struct PreviewError {
    #[serde(rename = "mean_absolute_rgb")]
    rgb: f64,
    #[serde(rename = "mean_oklab")]
    perceptual: f64,
}

impl PreviewError {
    fn improves(self, baseline: Self) -> bool {
        self.rgb <= baseline.rgb
            && self.perceptual <= baseline.perceptual
            && (self.rgb < baseline.rgb || self.perceptual < baseline.perceptual)
    }

    fn prefers(self, other: Self) -> bool {
        (self.perceptual, self.rgb) < (other.perceptual, other.rgb)
    }
}

fn preview_error(image: &RgbImage, reference: &RgbImage, target_lab: &[Rgb]) -> PreviewError {
    assert_eq!(image.dimensions(), reference.dimensions());
    let lab = |rgb: &[u8]| srgb8_to_oklab([rgb[0], rgb[1], rgb[2]]);
    // Sum fixed-size chunks in order to make near-tie comparisons reproducible.
    let chunks: Vec<_> = image
        .as_raw()
        .par_chunks(512 * 3)
        .zip(reference.as_raw().par_chunks(512 * 3))
        .zip(target_lab.par_chunks(512))
        .map(|((actual, target), target_lab)| {
            let mut rgb = 0u64;
            let mut perceptual = 0.0;
            for ((actual, target), &b) in actual
                .chunks_exact(3)
                .zip(target.chunks_exact(3))
                .zip(target_lab)
            {
                rgb += actual
                    .iter()
                    .zip(target)
                    .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                    .sum::<u64>();
                let a = lab(actual);
                perceptual += a
                    .iter()
                    .zip(b)
                    .map(|(a, b)| (a - b).powi(2))
                    .sum::<f64>()
                    .sqrt();
            }
            (rgb, perceptual)
        })
        .collect();
    let (rgb, perceptual) = chunks
        .into_iter()
        .fold((0u64, 0.0), |(rgb, perceptual), (r, p)| {
            (rgb + r, perceptual + p)
        });
    let pixels = f64::from(image.width()) * f64::from(image.height());
    PreviewError {
        rgb: rgb as f64 / (3.0 * pixels),
        perceptual: perceptual / pixels,
    }
}

/// Prepare the optimizer's sampling images once per fit, preserving the
/// original images for paired curve initialization and preview comparisons.
fn optimizer_pair<'a>(
    source: &'a Rgb32FImage,
    reference: &'a RgbImage,
    downsample: f64,
) -> Result<(Cow<'a, Rgb32FImage>, Cow<'a, RgbImage>)> {
    if downsample == 1.0 {
        return Ok((Cow::Borrowed(source), Cow::Borrowed(reference)));
    }
    let edge = source
        .width()
        .max(source.height())
        .min(reference.width().max(reference.height()));
    let max_edge = (f64::from(edge) / downsample).round_ties_even().max(1.0) as u32;
    let (source, reference) = resize_pair(source, reference, max_edge)?;
    Ok((Cow::Owned(source), Cow::Owned(reference)))
}

/// Optimizer scores can regress with additional anchors. Sample several rich
/// fits, including every count through the fully movable optimizer limit, to
/// select the strongest baseline using its existing reference loss.
fn baseline_limits(maximum: usize, uncapped: bool) -> Vec<usize> {
    let first = maximum.min(CALIBRATION_CONTROL_POINTS);
    let last = maximum.min(optimize::MAX_MOVABLE_ANCHORS);
    let mut limits: Vec<_> = (first..=last).collect();
    let mut limit = last;
    while limit < maximum {
        limit = (limit * 2).min(maximum);
        limits.push(limit);
    }
    if uncapped {
        limits.push(0);
    }
    limits
}

fn largest_curve(curves: &CurveSet) -> usize {
    match curves {
        CurveSet::Rgb {
            red, green, blue, ..
        } => red.len().max(green.len()).max(blue.len()),
        CurveSet::Monochrome { gray, .. } => gray.len(),
    }
}

/// Render at the native cropped size first, then compare the same 8-bit
/// sRGB preview regardless of the requested JPEG quality.
fn preview(
    source: &Rgb32FImage,
    curves: &CurveSet,
    color_transform: &ColorTransform,
) -> Result<RgbImage> {
    let settings = Settings::new(
        0.0,
        [0.0, 0.0, 1.0, 1.0],
        color_transform.clone(),
        curves.clone(),
    );
    let image = render_curves(source, &settings)?;
    if image.width() <= PREVIEW_WIDTH {
        return Ok(image);
    }
    let height = (f64::from(image.height()) * f64::from(PREVIEW_WIDTH) / f64::from(image.width()))
        .round_ties_even()
        .max(1.0) as u32;
    resize_reference(&image, PREVIEW_WIDTH, height)
}

fn maximum_channel_difference(left: &RgbImage, right: &RgbImage) -> u8 {
    assert_eq!(left.dimensions(), right.dimensions());
    left.as_raw()
        .iter()
        .zip(right.as_raw())
        .map(|(&left, &right)| left.abs_diff(right))
        .max()
        .unwrap_or(0)
}

fn initial_curves(
    source: &Rgb32FImage,
    reference: &RgbImage,
    points: usize,
    trim: f64,
    working: &PreparedTransform,
) -> Result<CurveSet> {
    if is_monochrome(source.as_raw()) && is_monochrome(reference.as_raw()) {
        let (source, target) = paired_samples(
            source,
            reference,
            trim,
            |pixel| working.to_working_gray(f64::from(pixel[0])),
            |pixel| working.reference_gray_to_working(f64::from(pixel[0]) / 255.0),
        )?;
        let gray = fit_paired_channel(source, target, points);
        return Ok(CurveSet::monochrome(gray));
    }

    let (source, target) = paired_samples(
        source,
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
    )?;

    let channels = (0..3_usize)
        .into_par_iter()
        .map(|channel| {
            let source: Vec<_> = source.iter().map(|pixel| pixel[channel]).collect();
            let target: Vec<_> = target.iter().map(|pixel| pixel[channel]).collect();
            fit_paired_channel(source, target, points)
        })
        .collect::<Vec<_>>();
    let [red, green, blue]: Curves = channels.try_into().expect("Exactly three RGB channels");
    Ok(CurveSet::rgb(red, green, blue))
}

struct FittedCurves {
    curves: CurveSet,
    score: f64,
}

/// Keep the dense curves and immutable samples across candidate requests.
struct PreparedCurve<'a> {
    dense: &'a [Point],
    simplifier: simplify::Simplifier,
}

impl<'a> PreparedCurve<'a> {
    fn new(dense: &'a [Point]) -> Self {
        Self {
            dense,
            simplifier: simplify::Simplifier::new(dense),
        }
    }

    fn anchors(&mut self, limit: usize) -> Result<Vec<Point>> {
        if limit == 0 {
            Ok(self.dense.to_vec())
        } else {
            self.simplifier.simplify(limit)
        }
    }
}

enum PreparedFit<'a> {
    Monochrome {
        curve: PreparedCurve<'a>,
        samples: optimize::GraySamples,
    },
    Rgb {
        curves: [PreparedCurve<'a>; 3],
        samples: optimize::RgbSamples,
    },
}

impl<'a> PreparedFit<'a> {
    fn new(
        source: &Rgb32FImage,
        reference: &RgbImage,
        dense: &'a CurveSet,
        trim: f64,
        working: &PreparedTransform,
    ) -> Result<Self> {
        Ok(match dense {
            CurveSet::Monochrome { gray, .. } => Self::Monochrome {
                curve: PreparedCurve::new(gray),
                samples: optimize::GraySamples::new(source, reference, trim, working)?,
            },
            CurveSet::Rgb {
                red, green, blue, ..
            } => Self::Rgb {
                curves: [red, green, blue].map(|curve| PreparedCurve::new(curve)),
                samples: optimize::RgbSamples::new(source, reference, trim, working)?,
            },
        })
    }

    /// Refine independent copies so earlier candidates cannot affect later ones.
    fn finish(&mut self, limit: usize, working: &PreparedTransform) -> Result<FittedCurves> {
        let (curves, score) = match self {
            Self::Monochrome { curve, samples } => {
                let mut gray = curve.anchors(limit)?;
                let score = samples.refine(&mut gray, working)?;
                (CurveSet::monochrome(gray), score)
            }
            Self::Rgb { curves, samples } => {
                let channels = curves
                    .par_iter_mut()
                    .map(|curve| curve.anchors(limit))
                    .collect::<Result<Vec<_>>>()?;
                let mut channels: Curves = channels.try_into().expect("Exactly three RGB channels");
                let score = samples.refine(&mut channels, working)?;
                let [red, green, blue] = channels;
                (CurveSet::rgb(red, green, blue), score)
            }
        };
        Ok(FittedCurves { curves, score })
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

fn paired_samples<T: Send>(
    source: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    source_transform: impl Fn(&[f32]) -> T + Send + Sync,
    target_transform: impl Fn(&[u8]) -> T + Send + Sync,
) -> Result<(Vec<T>, Vec<T>)> {
    let source = trim_edges(source, trim);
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

/// Pool adjacent weighted medians until the entire curve is monotone.
fn monotone_medians(medians: &[f64], counts: &[usize], ascending: bool) -> Vec<f64> {
    let out_of_order = |left, right| {
        if ascending {
            left > right
        } else {
            left < right
        }
    };
    let mut blocks: Vec<(f64, usize, usize)> = Vec::new();
    for (&value, &count) in medians.iter().zip(counts) {
        blocks.push((value, count, 1));
        while blocks.len() > 1
            && out_of_order(blocks[blocks.len() - 2].0, blocks[blocks.len() - 1].0)
        {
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

/// Choose the monotone direction that best fits the corresponding pixels.
/// Weight each bin by its sample count; retain descending curves on ties.
fn best_monotone_medians(medians: &[f64], counts: &[usize]) -> Vec<f64> {
    let ascending = monotone_medians(medians, counts, true);
    let descending = monotone_medians(medians, counts, false);
    let error = |fit: &[f64]| {
        medians
            .iter()
            .zip(counts)
            .zip(fit)
            .map(|((&median, &count), &value)| (median - value).powi(2) * count as f64)
            .sum::<f64>()
    };
    if error(&ascending) < error(&descending) {
        ascending
    } else {
        descending
    }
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
    let medians = best_monotone_medians(&medians, &counts);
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
    use crate::color::WorkingColorSpace;
    use image::Rgb as Pixel;

    fn fit_curves(
        source: &Rgb32FImage,
        reference: &RgbImage,
        options: &FitOptions,
    ) -> Result<CurveSet> {
        fit(source, reference, options).map(|(curves, _)| curves)
    }

    #[test]
    fn matrix_candidate_must_pass_both_preview_errors() {
        let baseline = PreviewError {
            rgb: 2.0,
            perceptual: 0.02,
        };
        assert!(
            PreviewError {
                rgb: 1.0,
                perceptual: 0.01
            }
            .improves(baseline)
        );
        assert!(
            PreviewError {
                rgb: 1.0,
                perceptual: 0.02
            }
            .improves(baseline)
        );
        assert!(
            PreviewError {
                rgb: 2.0,
                perceptual: 0.01
            }
            .improves(baseline)
        );
        assert!(
            !PreviewError {
                rgb: 1.0,
                perceptual: 0.03
            }
            .improves(baseline)
        );
        assert!(
            !PreviewError {
                rgb: 3.0,
                perceptual: 0.01
            }
            .improves(baseline)
        );
        assert!(!baseline.improves(baseline));
    }

    #[test]
    fn matrix_candidate_is_accepted_or_rejected_on_the_rendered_preview() {
        let source = Rgb32FImage::from_fn(16, 8, |x, y| {
            Pixel([
                0.1 + x as f32 * 0.04,
                0.2 + y as f32 * 0.06,
                0.7 - x as f32 * 0.02,
            ])
        });
        let identity = vec![[0.0, 0.0], [1.0, 1.0]];
        let curves = CurveSet::rgb(identity.clone(), identity.clone(), identity);
        let baseline = ColorTransform::new(WorkingColorSpace::LinearSrgb);
        let mut adjusted = baseline.clone();
        adjusted.input_adjustment_matrix = [[0.8, 0.2, 0.0], [0.0, 0.9, 0.1], [0.1, 0.0, 0.9]];
        let target = preview(&source, &curves, &adjusted).unwrap();
        let result = choose_matrix_fit(
            &source,
            &target,
            curves.clone(),
            baseline.clone(),
            None,
            vec![adjustment::Candidate {
                curves: curves.clone(),
                transform: adjusted.clone(),
                balance: 0.30,
                score: None,
                sample_pairs: 0,
            }],
            None,
        )
        .unwrap();
        assert_eq!(result, (curves.clone(), adjusted.clone()));
        let target = preview(&source, &curves, &baseline).unwrap();
        let result = choose_matrix_fit(
            &source,
            &target,
            curves.clone(),
            baseline.clone(),
            None,
            vec![adjustment::Candidate {
                curves: curves.clone(),
                transform: adjusted.clone(),
                balance: 0.30,
                score: None,
                sample_pairs: 0,
            }],
            None,
        )
        .unwrap();
        assert_eq!(result, (curves.clone(), baseline.clone()));
    }

    #[test]
    fn constant_input_gives_constant_output() {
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
    fn polarity_uses_weighted_binned_medians_despite_noisy_endpoints() {
        let medians = [0.8, 0.1, 0.25, 0.72, 0.9, 0.2];
        let counts = [1, 20, 20, 20, 20, 1];
        let ascending = best_monotone_medians(&medians, &counts);
        assert!(ascending[0] < ascending[5]);
        assert!(ascending.windows(2).all(|p| p[0] <= p[1]));
        let descending = best_monotone_medians(&medians.map(|y| 1.0 - y), &counts);
        assert!(descending[0] > descending[5]);
        assert!(descending.windows(2).all(|p| p[0] >= p[1]));
    }

    #[test]
    fn equal_polarity_errors_prefer_descending_curve() {
        assert_eq!(
            best_monotone_medians(&[0.5, 0.0, 0.5], &[1; 3]),
            [0.5, 0.25, 0.25]
        );
    }

    #[test]
    fn maximum_preview_difference_preserves_single_channel_errors() {
        let baseline = RgbImage::from_pixel(800, 4, Pixel([100; 3]));
        let mut candidate = baseline.clone();
        candidate.put_pixel(
            799,
            3,
            Pixel([100 - DEFAULT_CONTROL_POINT_TOLERANCE, 100, 100]),
        );
        assert_eq!(
            maximum_channel_difference(&candidate, &baseline),
            DEFAULT_CONTROL_POINT_TOLERANCE
        );
        candidate.put_pixel(
            799,
            3,
            Pixel([100, 100, 100 + DEFAULT_CONTROL_POINT_TOLERANCE + 1]),
        );
        assert_eq!(
            maximum_channel_difference(&candidate, &baseline),
            DEFAULT_CONTROL_POINT_TOLERANCE + 1
        );
        assert_eq!(maximum_channel_difference(&baseline, &baseline), 0);
    }

    #[test]
    fn richer_limits_include_dense_and_respect_an_explicit_ceiling() {
        assert_eq!(
            baseline_limits(63, true),
            [6, 7, 8, 9, 10, 11, 12, 24, 48, 63, 0]
        );
        assert_eq!(baseline_limits(10, false), [6, 7, 8, 9, 10]);
        assert_eq!(baseline_limits(4, false), [4]);
    }

    #[test]
    fn optimizer_pair_uses_configurable_resolution() {
        let source = Rgb32FImage::new(12, 8);
        let reference = RgbImage::new(12, 8);
        for (factor, dimensions) in [
            (DEFAULT_DOWNSAMPLE, (6, 4)),
            (1.5, (8, 5)),
            (f64::MAX, (1, 1)),
        ] {
            let (source, target) = optimizer_pair(&source, &reference, factor).unwrap();
            assert_eq!(source.dimensions(), dimensions);
            assert_eq!(target.dimensions(), dimensions);
        }

        let smaller_reference = RgbImage::new(6, 4);
        let (reduced, target) = optimizer_pair(&source, &smaller_reference, 2.0).unwrap();
        assert_eq!(reduced.dimensions(), (3, 2));
        assert_eq!(target.dimensions(), (3, 2));

        let (source, target) = optimizer_pair(&source, &smaller_reference, 1.0).unwrap();
        assert!(matches!(source, Cow::Borrowed(_)));
        assert!(matches!(target, Cow::Borrowed(_)));
        assert_eq!(source.dimensions(), (12, 8));
        assert_eq!(target.dimensions(), (6, 4));
    }

    #[test]
    fn fit_checks_numeric_option_boundaries() {
        let source = Rgb32FImage::new(2, 2);
        let target = RgbImage::new(2, 2);
        for (points, trim, ceiling) in [(2, 0.0, Some(0)), (1024, 0.499, Some(2))] {
            let options = FitOptions {
                points,
                trim,
                max_control_points: ceiling,
                downsample: 1.0,
                ..FitOptions::default()
            };
            fit(&source, &target, &options).unwrap();
        }
        for (points, trim, ceiling) in [
            (1, 0.0, None),
            (1025, 0.0, None),
            (2, -0.01, None),
            (2, 0.5, None),
            (2, f64::NAN, None),
            (2, 0.0, Some(1)),
        ] {
            let options = FitOptions {
                points,
                trim,
                max_control_points: ceiling,
                ..FitOptions::default()
            };
            assert!(fit(&source, &target, &options).is_err());
        }
    }

    #[test]
    fn fit_rejects_invalid_downsampling_factors() {
        let source = Rgb32FImage::new(2, 2);
        let reference = RgbImage::new(2, 2);
        for factor in [f64::NAN, f64::INFINITY, -1.0, 0.0, 0.5] {
            let result = fit_curves(
                &source,
                &reference,
                &FitOptions {
                    downsample: factor,
                    ..FitOptions::default()
                },
            );
            assert_eq!(
                result.unwrap_err().to_string(),
                "--downsample must be finite and at least 1"
            );
        }
    }

    #[test]
    fn prepared_candidates_are_independent_of_previous_requests() {
        let transform = ColorTransform::prophoto().prepare().unwrap();
        for monochrome in [false, true] {
            let source = Rgb32FImage::from_fn(16, 1, |x, _| {
                let value = x as f32 / 15.0;
                Pixel(if monochrome {
                    [value; 3]
                } else {
                    [value, 1.0 - value, value * value]
                })
            });
            let target = RgbImage::from_fn(16, 1, |x, _| Pixel([(x * x) as u8; 3]));
            let dense = initial_curves(&source, &target, 16, 0.0, &transform).unwrap();
            let prepare = || PreparedFit::new(&source, &target, &dense, 0.0, &transform).unwrap();
            let mut prepared = prepare();
            for limit in [2, 6, 3, 0, 6, 2] {
                let candidate = prepared.finish(limit, &transform).unwrap();
                let fresh = prepare().finish(limit, &transform).unwrap();
                assert_eq!(candidate.curves, fresh.curves);
                assert_eq!(candidate.score, fresh.score);
            }
        }
    }

    #[test]
    fn monochrome_fit_selects_the_fewest_points_within_tolerance() {
        let source = Rgb32FImage::from_fn(64, 1, |x, _| Pixel([(x as f32 + 1.0) / 65.0; 3]));
        let transform = ColorTransform::prophoto().prepare().unwrap();
        let reference = RgbImage::from_fn(64, 1, |x, _| {
            let input = transform.to_working_gray(f64::from(source.get_pixel(x, 0)[0]));
            let output = (1.0 - input).powi(3);
            Pixel([(transform.from_working_gray(output) * 255.0).round() as u8; 3])
        });

        let dense = fit_curves(
            &source,
            &reference,
            &FitOptions {
                max_control_points: Some(0),
                tolerance: 255,
                ..FitOptions::default()
            },
        )
        .unwrap();
        let loose = fit_curves(
            &source,
            &reference,
            &FitOptions {
                tolerance: 255,
                ..FitOptions::default()
            },
        )
        .unwrap();
        let exact = fit_curves(
            &source,
            &reference,
            &FitOptions {
                tolerance: 0,
                ..FitOptions::default()
            },
        )
        .unwrap();

        assert!(largest_curve(&dense) > 6);
        assert_eq!(largest_curve(&loose), 2);
        assert!(largest_curve(&exact) > 6);
        // The optimizer can obtain a better reference score with a compact
        // candidate than with every sampled anchor. Zero tolerance preserves
        // the best optimized baseline's preview, which need not be the dense fit.
        let options = FitOptions::default();
        let initial = initial_curves(
            &source,
            &reference,
            options.points,
            options.trim,
            &transform,
        )
        .unwrap();
        let (source, target) = optimizer_pair(&source, &reference, options.downsample).unwrap();
        let mut prepared =
            PreparedFit::new(&source, &target, &initial, options.trim, &transform).unwrap();
        let baseline = baseline_limits(largest_curve(&initial), true)
            .into_iter()
            .map(|limit| prepared.finish(limit, &transform).unwrap())
            .min_by(|a, b| a.score.total_cmp(&b.score))
            .unwrap();
        assert_eq!(
            maximum_channel_difference(
                &preview(&source, &exact, &ColorTransform::prophoto()).unwrap(),
                &preview(&source, &baseline.curves, &ColorTransform::prophoto()).unwrap()
            ),
            0
        );
    }

    fn assert_curve_direction(curve: &[Point], ascending: bool) {
        assert!((2..=6).contains(&curve.len()));
        let first = curve[0][1];
        let last = curve[curve.len() - 1][1];
        assert!(if ascending {
            first < last
        } else {
            first > last
        });
        assert!(curve.windows(2).all(|p| {
            p[0][0] < p[1][0]
                && if ascending {
                    p[0][1] <= p[1][1]
                } else {
                    p[0][1] >= p[1][1]
                }
        }));
    }

    #[test]
    fn fitting_and_preview_use_selected_profile_and_adjustment() {
        let source = Rgb32FImage::from_fn(2, 1, |x, _| {
            if x == 0 {
                Pixel([0.18, 0.23, 0.3])
            } else {
                Pixel([0.56, 0.65, 0.74])
            }
        });
        let mut color_transform = ColorTransform::new(WorkingColorSpace::LinearSrgb);
        color_transform.input_adjustment_matrix =
            [[0.9, 0.05, 0.05], [0.04, 0.92, 0.04], [0.03, 0.02, 0.95]];
        let transform = color_transform.prepare().unwrap();
        let reference = RgbImage::from_fn(2, 1, |x, _| {
            let input = transform.to_working_rgb(source.get_pixel(x, 0).0.map(f64::from));
            let output = input.map(|value| 0.85 - 0.6 * value);
            Pixel(
                transform
                    .from_working_rgb(output)
                    .map(|value| (value * 255.0).round() as u8),
            )
        });
        let curves = initial_curves(&source, &reference, 2, 0.0, &transform).unwrap();
        let CurveSet::Rgb {
            red, green, blue, ..
        } = &curves
        else {
            panic!("Color images should fit independent channel curves");
        };
        for (channel, curve) in [red, green, blue].into_iter().enumerate() {
            for x in 0..2 {
                let expected = transform.to_working_rgb(source.get_pixel(x, 0).0.map(f64::from));
                assert!(
                    curve
                        .iter()
                        .any(|point| (point[0] - expected[channel]).abs() < 1e-12)
                );
            }
        }
        let selected_preview = preview(&source, &curves, &color_transform).unwrap();
        assert_eq!(selected_preview, reference);
        assert_ne!(
            selected_preview,
            preview(&source, &curves, &ColorTransform::prophoto()).unwrap()
        );

        let (optimized, optimized_transform) = fit(
            &source,
            &reference,
            &FitOptions {
                points: 2,
                max_control_points: Some(0),
                downsample: 1.0,
                color_transform: color_transform.clone(),
                ..FitOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            optimized_transform.working_color_space,
            color_transform.working_color_space
        );
        let optimized_preview = preview(&source, &optimized, &optimized_transform).unwrap();
        assert!(maximum_channel_difference(&optimized_preview, &reference) <= 1);
    }

    #[test]
    fn neutral_source_and_reference_fit_one_curve_in_either_direction() {
        let source = Rgb32FImage::from_fn(8, 8, |x, y| Pixel([0.1 + (x + y) as f32 * 0.035; 3]));
        let transform = ColorTransform::prophoto().prepare().unwrap();
        for ascending in [false, true] {
            let reference = RgbImage::from_fn(8, 8, |x, y| {
                let input = transform.to_working_gray(f64::from(source.get_pixel(x, y)[0]));
                let output = if ascending { input } else { 1.0 - input };
                Pixel([(transform.from_working_gray(output) * 255.0).round() as u8; 3])
            });
            let curves = fit_curves(
                &source,
                &reference,
                &FitOptions {
                    max_control_points: Some(6),
                    ..FitOptions::default()
                },
            )
            .unwrap();
            let CurveSet::Monochrome { gray, .. } = curves else {
                panic!("Pure monochrome images should fit one intensity curve");
            };
            assert_curve_direction(&gray, ascending);
        }
    }

    #[test]
    fn rgb_fitting_infers_each_channel_direction_independently() {
        let source = Rgb32FImage::from_fn(8, 8, |x, y| {
            Pixel([
                0.1 + x as f32 * 0.035,
                0.12 + y as f32 * 0.028,
                0.08 + (x + y) as f32 * 0.016,
            ])
        });
        let transform = ColorTransform::prophoto().prepare().unwrap();
        for ascending in [[false; 3], [true; 3], [true, false, true]] {
            let reference = RgbImage::from_fn(8, 8, |x, y| {
                let input = transform.to_working_rgb(source.get_pixel(x, y).0.map(f64::from));
                let output = std::array::from_fn(|channel| {
                    let value = input[channel];
                    let mapped = if ascending[channel] {
                        value
                    } else {
                        1.0 - value
                    };
                    // Keep even the mixed-direction reference inside the sRGB gamut.
                    0.3 + 0.4 * mapped
                });
                Pixel(
                    transform
                        .from_working_rgb(output)
                        .map(|value| (value * 255.0).round() as u8),
                )
            });
            let curves = fit_curves(
                &source,
                &reference,
                &FitOptions {
                    max_control_points: Some(6),
                    ..FitOptions::default()
                },
            )
            .unwrap();
            let CurveSet::Rgb {
                red, green, blue, ..
            } = curves
            else {
                panic!("Color images should fit independent channel curves");
            };
            for (curve, ascending) in [red, green, blue].iter().zip(ascending) {
                assert_curve_direction(curve, ascending);
            }
        }
    }

    #[test]
    fn tinted_reference_or_source_retains_rgb_fitting() {
        let gray_source = Rgb32FImage::from_pixel(8, 8, Pixel([0.3; 3]));
        let gray_reference = RgbImage::from_pixel(8, 8, Pixel([200; 3]));
        let tinted_source = Rgb32FImage::from_pixel(8, 8, Pixel([0.3, 0.4, 0.3]));
        let tinted_reference = RgbImage::from_pixel(8, 8, Pixel([200, 190, 180]));
        for (source, reference) in [
            (&gray_source, &tinted_reference),
            (&tinted_source, &gray_reference),
        ] {
            let curves = fit_curves(
                source,
                reference,
                &FitOptions {
                    max_control_points: Some(6),
                    ..FitOptions::default()
                },
            )
            .unwrap();
            assert!(matches!(curves, CurveSet::Rgb { .. }));
        }
    }
}

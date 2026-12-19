//! Jointly refine the working-space adjustment and the selected curve anchors.

use super::{
    Curves, Rgb,
    optimize::{self, HUBER_THRESHOLD, MAX_MOVABLE_ANCHORS},
    quantile, sort_values,
};
use crate::{
    bezier::PreparedBezier,
    color::{ColorTransform, srgb_decode},
    settings::CurveSet,
};
use anyhow::{Result, ensure};
use image::{Rgb32FImage, RgbImage};
use opencv::{
    core::{self, Mat},
    prelude::*,
};
use rayon::prelude::*;

// A weak identity prior discourages unnecessary cross-channel changes while
// leaving the perceptual image match as the main objective.
const MATRIX_PRIOR: f64 = 0.0001;
const MAX_OFF_DIAGONAL: f64 = 0.20;
const MAX_DIAGONAL_CHANGE: f64 = 0.30;
const MAX_ITERATIONS: usize = 35;
const DIFFERENCE_STEP: f64 = 0.001;

#[derive(Clone)]
struct FitState {
    transform: ColorTransform,
    curves: Curves,
}

/// The matrix is expressed by six independent off-diagonals. Diagonals are
/// derived from the row sums, so every accepted adjustment preserves gray.
#[derive(Clone, Copy)]
enum Parameter {
    Adjustment {
        row: usize,
        col: usize,
    },
    Anchor {
        channel: usize,
        index: usize,
        axis: usize,
        ascending: bool,
        scale: f64,
    },
}

impl Parameter {
    /// A step is expressed in dimensionless units. Return its actual size
    /// after imposing the bounds, for the one-sided numerical derivative.
    fn move_by(self, state: &mut FitState, step: f64) -> f64 {
        match self {
            Self::Adjustment { row, col } => {
                let a = &mut state.transform.adjustment_matrix[row];
                let old = a[col];
                let scale = 0.10;
                a[col] = (old + step * scale).clamp(-MAX_OFF_DIAGONAL, MAX_OFF_DIAGONAL);
                a[row] = 1.0
                    - a.iter()
                        .enumerate()
                        .filter(|(index, _)| *index != row)
                        .map(|(_, value)| value)
                        .sum::<f64>();
                (a[col] - old) / scale
            }
            Self::Anchor {
                channel,
                index,
                axis,
                ascending,
                scale,
            } => {
                let curve = &mut state.curves[channel];
                let (low, high) = optimize::anchor_bounds(curve, index, axis, ascending);
                if low > high {
                    return 0.0;
                }
                let coordinate = &mut curve[index][axis];
                let old = *coordinate;
                *coordinate = (old + step * scale).clamp(low, high);
                (*coordinate - old) / scale
            }
        }
    }
}

fn parameters(state: &FitState, source: &[Rgb]) -> Result<Vec<Parameter>> {
    let mut parameters = Vec::new();
    for row in 0..3 {
        for col in 0..3 {
            if row != col {
                parameters.push(Parameter::Adjustment { row, col });
            }
        }
    }
    let working = state.transform.prepare()?;
    for (channel, curve) in state.curves.iter().enumerate() {
        let ascending = curve
            .first()
            .zip(curve.last())
            .is_some_and(|(first, last)| first[1] < last[1]);
        ensure!(
            curve.len() >= 2
                && curve.windows(2).all(|p| {
                    p[0][0] < p[1][0]
                        && if ascending {
                            p[0][1] <= p[1][1]
                        } else {
                            p[0][1] >= p[1][1]
                        }
                }),
            "Matrix refinement requires increasing x and monotone y coordinates"
        );
        let mut values: Vec<_> = source
            .iter()
            .map(|&rgb| working.to_working_rgb(rgb)[channel])
            .collect();
        sort_values(&mut values);
        let width = quantile(&values, 0.995) - quantile(&values, 0.005);
        let movable = curve.len().min(MAX_MOVABLE_ANCHORS);
        for i in 0..movable {
            let index = i * (curve.len() - 1) / (movable - 1);
            for (axis, scale) in [(0, (0.15 * width).max(0.003)), (1, 0.13)] {
                parameters.push(Parameter::Anchor {
                    channel,
                    index,
                    axis,
                    ascending,
                    scale,
                });
            }
        }
    }
    Ok(parameters)
}

/// Do not introduce gamut clipping before the curves, or accept a matrix too
/// far from the standard basis. With these bounds the adjustment is also
/// strictly diagonally dominant, and ColorTransform validates the inverse.
fn is_bounded(state: &FitState) -> bool {
    state
        .transform
        .adjustment_matrix
        .iter()
        .enumerate()
        .all(|(row, values)| {
            values.iter().enumerate().all(|(col, &value)| {
                if row == col {
                    (value - 1.0).abs() <= MAX_DIAGONAL_CHANGE
                } else {
                    value.abs() <= MAX_OFF_DIAGONAL
                }
            })
        })
        && state
            .transform
            .effective_matrix()
            .iter()
            .flatten()
            .all(|&value| value >= -1e-10)
}

struct Samples {
    source: Vec<Rgb>,
    target_lab: Vec<Rgb>,
    weights: Vec<f64>,
}

impl Samples {
    fn new(scan: &Rgb32FImage, reference: &RgbImage, trim: f64) -> Result<Self> {
        let (source, target_lab) =
            optimize::sample_pairs(scan, reference, trim, |input, output| {
                let source = [
                    f64::from(input[0]),
                    f64::from(input[1]),
                    f64::from(input[2]),
                ];
                let target = [
                    srgb_decode(f64::from(output[0]) / 255.0),
                    srgb_decode(f64::from(output[1]) / 255.0),
                    srgb_decode(f64::from(output[2]) / 255.0),
                ];
                (source, optimize::oklab(target))
            })?;
        let weights = optimize::color_weights(&target_lab);
        Ok(Self {
            source,
            target_lab,
            weights,
        })
    }

    fn deltas(&self, state: &FitState) -> Option<Vec<Rgb>> {
        if !is_bounded(state) {
            return None;
        }
        let transform = state.transform.prepare().ok()?;
        let curves = [
            PreparedBezier::new(&state.curves[0]).ok()?,
            PreparedBezier::new(&state.curves[1]).ok()?,
            PreparedBezier::new(&state.curves[2]).ok()?,
        ];
        Some(
            self.source
                .iter()
                .zip(&self.target_lab)
                .map(|(&source, &target)| {
                    let working = transform.to_working_rgb(source);
                    let linear = std::array::from_fn(|channel| {
                        transform.decode_working(curves[channel].evaluate(working[channel]))
                    });
                    let actual = optimize::oklab(transform.linear_working_to_srgb(linear));
                    std::array::from_fn(|channel| actual[channel] - target[channel])
                })
                .collect(),
        )
    }

    fn error(&self, delta: &[Rgb], state: &FitState) -> f64 {
        let mut loss = 0.0;
        let mut bias = [0.0; 2];
        for (d, &weight) in delta.iter().zip(&self.weights) {
            loss += weight * optimize::robust_loss(d.iter().map(|v| v * v).sum());
            bias[0] += d[1];
            bias[1] += d[2];
        }
        let total = delta.len() as f64;
        loss / total
            + 0.25 * bias.iter().map(|v| (v / total).powi(2)).sum::<f64>()
            + MATRIX_PRIOR * matrix_delta(state).map(|value| value * value).sum::<f64>()
    }

    /// Freeze the Huber weights when linearizing the nonlinear residual. The
    /// actual acceptance test still uses the original robust objective.
    fn residual_scales(&self, delta: &[Rgb]) -> Vec<f64> {
        let count = delta.len() as f64;
        delta
            .iter()
            .zip(&self.weights)
            .map(|(d, &weight)| {
                let length = d.iter().map(|v| v * v).sum::<f64>().sqrt();
                let robust = if length <= HUBER_THRESHOLD {
                    1.0
                } else {
                    HUBER_THRESHOLD / length
                };
                (weight * robust / count).sqrt()
            })
            .collect()
    }
}

fn matrix_delta(state: &FitState) -> impl Iterator<Item = f64> + '_ {
    state
        .transform
        .adjustment_matrix
        .iter()
        .enumerate()
        .flat_map(|(row, values)| {
            values
                .iter()
                .enumerate()
                .map(move |(col, &v)| if row == col { v - 1.0 } else { v })
        })
}

/// The least-squares representation also carries the existing global color-bias
/// penalty and the identity prior on the adjustment matrix.
fn residual(delta: &[Rgb], scales: &[f64], state: &FitState) -> Vec<f64> {
    let mut residual = Vec::with_capacity(delta.len() * 3 + 11);
    let mut bias = [0.0; 2];
    for (d, scale) in delta.iter().zip(scales) {
        residual.extend(d.map(|v| v * scale));
        bias[0] += d[1];
        bias[1] += d[2];
    }
    residual.extend(bias.map(|value| 0.5 * value / delta.len() as f64));
    residual.extend(matrix_delta(state).map(|value| value * MATRIX_PRIOR.sqrt()));
    residual
}

fn derivative(
    parameter: Parameter,
    state: &FitState,
    samples: &Samples,
    scales: &[f64],
    initial: &[f64],
) -> Vec<f64> {
    for sign in [1.0, -1.0] {
        let mut trial = state.clone();
        let step = parameter.move_by(&mut trial, sign * DIFFERENCE_STEP);
        if step.abs() <= 1e-12 {
            continue;
        }
        if let Some(delta) = samples.deltas(&trial) {
            return residual(&delta, scales, &trial)
                .iter()
                .zip(initial)
                .map(|(after, before)| (after - before) / step)
                .collect();
        }
    }
    vec![0.0; initial.len()]
}

/// Form the small damped normal-equation system in scaled parameter space.
/// Jacobian columns are stored as rows so each finite difference is contiguous.
fn normal_equations(columns: &[Vec<f64>], residual: &[f64]) -> Result<(Mat, Mat)> {
    let jacobian_t = Mat::from_slice_2d(columns)?;
    let residual_t = Mat::from_slice(residual)?;
    let mut normal = Mat::default();
    let mut gradient = Mat::default();
    core::gemm(
        &jacobian_t,
        &jacobian_t,
        1.0,
        &core::no_array(),
        0.0,
        &mut normal,
        core::GEMM_2_T,
    )?;
    core::gemm(
        &jacobian_t,
        &residual_t,
        -1.0,
        &core::no_array(),
        0.0,
        &mut gradient,
        core::GEMM_2_T,
    )?;
    Ok((normal, gradient))
}

fn damped_step(normal: &Mat, gradient: &Mat, damping: f64) -> Result<Option<Vec<f64>>> {
    let mut damped = normal.try_clone()?;
    for index in 0..damped.rows() {
        *damped.at_2d_mut::<f64>(index, index)? += damping;
    }
    let mut step = Mat::default();
    if !core::solve(&damped, gradient, &mut step, core::DECOMP_CHOLESKY)? {
        return Ok(None);
    }
    let step = step.data_typed::<f64>()?;
    if step.iter().any(|value| !value.is_finite()) {
        return Ok(None);
    }
    let largest = step.iter().map(|v| v.abs()).fold(1.0_f64, f64::max);
    Ok(Some(step.iter().map(|value| value / largest).collect()))
}

pub(super) fn refine(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    transform: &mut ColorTransform,
    curves: &mut CurveSet,
) -> Result<()> {
    let CurveSet::Rgb { red, green, blue } = curves else {
        return Ok(());
    };
    let samples = Samples::new(scan, reference, trim)?;
    let mut state = FitState {
        transform: transform.clone(),
        curves: [red.clone(), green.clone(), blue.clone()],
    };
    let Some(mut delta) = samples.deltas(&state) else {
        return Ok(());
    };
    let parameters = parameters(&state, &samples.source)?;
    let mut best = samples.error(&delta, &state);
    let mut damping = 1e-4;
    // Iteratively reweighted Gauss–Newton with a projected line search. The
    // finite differences vary matrix entries and curve anchors together, so
    // that moving a working-space coordinate can be compensated by adjusting
    // the curve rather than judged against the old anchors in isolation.
    for _ in 0..MAX_ITERATIONS {
        let scales = samples.residual_scales(&delta);
        let initial = residual(&delta, &scales, &state);
        let columns: Vec<_> = parameters
            .par_iter()
            .map(|&parameter| derivative(parameter, &state, &samples, &scales, &initial))
            .collect();
        let (normal, gradient) = normal_equations(&columns, &initial)?;
        let previous = best;
        'search: for _ in 0..6 {
            if let Some(step) = damped_step(&normal, &gradient, damping)? {
                for fraction in [1.0, 0.5, 0.25, 0.125, 0.0625, 0.03125] {
                    let mut trial = state.clone();
                    for (&parameter, &amount) in parameters.iter().zip(&step) {
                        parameter.move_by(&mut trial, fraction * amount);
                    }
                    if let Some(trial_delta) = samples.deltas(&trial) {
                        let error = samples.error(&trial_delta, &trial);
                        if error < best - 1e-13 {
                            state = trial;
                            delta = trial_delta;
                            best = error;
                            damping = (damping / 1.5).max(1e-8);
                            break 'search;
                        }
                    }
                }
            }
            damping *= 5.0;
        }
        if previous - best < 1e-12 {
            break;
        }
    }
    let [new_red, new_green, new_blue] = state.curves;
    *red = new_red;
    *green = new_green;
    *blue = new_blue;
    *transform = state.transform;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb as Pixel;

    #[test]
    fn jointly_refines_curves_and_matrix_without_adding_anchors() {
        let scan = Rgb32FImage::from_fn(24, 24, |x, y| {
            Pixel([
                0.04 + x as f32 * 0.034,
                0.05 + y as f32 * 0.028,
                0.03 + ((x * 7 + y * 11) % 24) as f32 * 0.035,
            ])
        });
        let base = ColorTransform::prophoto();
        let mut desired = base.clone();
        desired.adjustment_matrix = [
            [1.05, 0.0, -0.05],
            [0.035, 0.945, 0.02],
            [0.012, -0.03, 1.018],
        ];
        let prepared = desired.prepare().unwrap();
        let anchors = [
            vec![[0.0, 0.92], [0.4, 0.52], [1.0, 0.02]],
            vec![[0.0, 0.05], [0.3, 0.25], [0.7, 0.82], [1.0, 0.97]],
            vec![[0.0, 0.98], [0.3, 0.4], [0.7, 0.1], [1.0, 0.0]],
        ];
        let curves = anchors
            .each_ref()
            .map(|points| PreparedBezier::new(points).unwrap());
        let reference = RgbImage::from_fn(scan.width(), scan.height(), |x, y| {
            let working = prepared.to_working_rgb(scan.get_pixel(x, y).0.map(f64::from));
            let mapped = std::array::from_fn(|k| curves[k].evaluate(working[k]));
            Pixel(
                prepared
                    .from_working_rgb(mapped)
                    .map(|v| (v * 255.0).round() as u8),
            )
        });
        let samples = Samples::new(&scan, &reference, 0.0).unwrap();
        let initial = FitState {
            transform: base.clone(),
            curves: anchors.clone(),
        };
        let before = samples.error(&samples.deltas(&initial).unwrap(), &initial);
        let [red, green, blue] = anchors.clone();
        let mut fitted = CurveSet::Rgb { red, green, blue };
        let mut transform = base.clone();
        refine(&scan, &reference, 0.0, &mut transform, &mut fitted).unwrap();
        let CurveSet::Rgb { red, green, blue } = fitted else {
            panic!("expected RGB")
        };
        let final_state = FitState {
            transform: transform.clone(),
            curves: [red, green, blue],
        };
        let after = samples.error(&samples.deltas(&final_state).unwrap(), &final_state);
        assert!(after < before * 0.95, "before {before}, after {after}");
        assert_ne!(transform.adjustment_matrix, base.adjustment_matrix);
        assert_eq!(
            final_state.curves.each_ref().map(Vec::len),
            anchors.each_ref().map(Vec::len)
        );
        for (curve, original) in final_state.curves.iter().zip(&anchors) {
            let ascending = original.last().unwrap()[1] > original[0][1];
            assert!(curve.windows(2).all(|p| p[0][0] < p[1][0]
                && if ascending {
                    p[0][1] <= p[1][1]
                } else {
                    p[0][1] >= p[1][1]
                }));
        }
        assert!(is_bounded(&final_state));
        assert!(transform.prepare().is_ok());
    }
}

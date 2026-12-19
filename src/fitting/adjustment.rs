//! Jointly refine an input-only working-space adjustment and compact curves.

use super::{Curves, MatrixFit, Rgb, optimize};
use crate::{
    bezier::PreparedBezier,
    color::{ColorTransform, oklab, srgb_to_oklab},
    settings::CurveSet,
};
use anyhow::{Result, ensure};
use image::{Rgb32FImage, RgbImage};
use opencv::{
    core::{self, Mat},
    prelude::*,
};
use rand::{SeedableRng, rngs::StdRng, seq::index};
use rayon::prelude::*;

// Six independently bounded coefficients determine a neutral-preserving
// matrix. The diagonal is 1 minus the other two values in each row.
const COEFFICIENTS: [(usize, usize); 6] = [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)];
const MAX_OFF_DIAGONAL: f64 = 0.65;
const MAX_ITERATIONS: usize = 45;
const DENSE_ITERATIONS: usize = 20;
const DIFFERENCE_STEP: f64 = 0.001;
const COLOR_GROUPS: usize = 5 * 13 * 3;
const GROUP_BALANCE_EXPONENT: f64 = 0.35;
const CANDIDATE_POOL_MULTIPLIER: usize = 8;

#[derive(Clone)]
struct State {
    transform: ColorTransform,
    curves: Curves,
}

impl State {
    fn settings_pair(&self) -> (CurveSet, ColorTransform) {
        let [red, green, blue] = self.curves.clone();
        (CurveSet::Rgb { red, green, blue }, self.transform.clone())
    }

    fn coefficients(&self) -> [f64; 6] {
        COEFFICIENTS.map(|(row, col)| self.transform.input_adjustment_matrix[row][col])
    }
}

#[derive(Clone, Copy)]
enum Coordinate {
    Matrix(usize, usize),
    Anchor(usize, usize, usize),
}

#[derive(Clone, Copy)]
struct Parameter {
    coordinate: Coordinate,
    scale: f64,
}

impl Parameter {
    fn value(self, state: &State) -> f64 {
        match self.coordinate {
            Coordinate::Matrix(row, col) => state.transform.input_adjustment_matrix[row][col],
            Coordinate::Anchor(channel, index, axis) => state.curves[channel][index][axis],
        }
    }

    fn apply(self, state: &mut State, step: f64) {
        let value = self.value(state) + step * self.scale;
        match self.coordinate {
            Coordinate::Matrix(row, col) => {
                state.transform.input_adjustment_matrix[row][col] = value
            }
            Coordinate::Anchor(channel, index, axis) => state.curves[channel][index][axis] = value,
        }
    }
}

struct Layout {
    parameters: Vec<Parameter>,
    movable: [Vec<bool>; 3],
    ascending: [bool; 3],
    minimum_gap: Rgb,
}

impl Layout {
    fn new(state: &State, method: MatrixFit) -> Result<Self> {
        let matrix_scale = if method == MatrixFit::Perceptual {
            0.12
        } else {
            0.15
        };
        let mut parameters: Vec<_> = COEFFICIENTS
            .into_iter()
            .map(|(row, col)| Parameter {
                coordinate: Coordinate::Matrix(row, col),
                scale: matrix_scale,
            })
            .collect();
        let ascending = state.curves.each_ref().map(|curve| {
            curve
                .first()
                .zip(curve.last())
                .is_some_and(|(first, last)| first[1] <= last[1])
        });
        let mut movable = state
            .curves
            .each_ref()
            .map(|curve| vec![false; curve.len()]);
        let mut minimum_gap = [1e-8; 3];
        for (channel, curve) in state.curves.iter().enumerate() {
            ensure!(
                curve.len() >= 2
                    && curve.windows(2).all(|p| {
                        p[0][0] < p[1][0]
                            && if ascending[channel] {
                                p[0][1] <= p[1][1]
                            } else {
                                p[0][1] >= p[1][1]
                            }
                    }),
                "Matrix fitting requires increasing x and monotone y coordinates"
            );
            // Do not impose a new spacing constraint on previously valid dense
            // curves. The original gaps establish a feasible projected range.
            minimum_gap[channel] = curve
                .windows(2)
                .map(|p| (p[1][0] - p[0][0]) / 2.0)
                .fold(1e-8, f64::min);
            let width = curve[curve.len() - 1][0] - curve[0][0];
            let count = curve.len().min(optimize::MAX_MOVABLE_ANCHORS);
            for i in 0..count {
                let index = i * (curve.len() - 1) / (count - 1);
                movable[channel][index] = true;
                for (axis, scale) in [(0, (0.15 * width).max(0.003)), (1, 0.14)] {
                    parameters.push(Parameter {
                        coordinate: Coordinate::Anchor(channel, index, axis),
                        scale,
                    });
                }
            }
        }
        Ok(Self {
            parameters,
            movable,
            ascending,
            minimum_gap,
        })
    }

    /// Project the complete trial, allowing correlated changes between adjacent
    /// movable anchors. Unselected anchors in dense fits remain fixed.
    fn project(&self, trial: &mut State) {
        let matrix = &mut trial.transform.input_adjustment_matrix;
        for (row, col) in COEFFICIENTS {
            matrix[row][col] = matrix[row][col].clamp(-MAX_OFF_DIAGONAL, MAX_OFF_DIAGONAL);
        }
        for (row, values) in matrix.iter_mut().enumerate() {
            values[row] = 1.0
                - values
                    .iter()
                    .enumerate()
                    .filter(|(col, _)| *col != row)
                    .map(|(_, value)| *value)
                    .sum::<f64>();
        }
        for channel in 0..3 {
            let curve = &mut trial.curves[channel];
            let movable = &self.movable[channel];
            let gap = self.minimum_gap[channel];
            let ascending = self.ascending[channel];
            for (point, &move_point) in curve.iter_mut().zip(movable) {
                if move_point {
                    *point = point.map(|value| value.clamp(0.0, 1.0));
                }
            }
            for i in 1..curve.len() {
                if movable[i] {
                    curve[i][0] = curve[i][0].max(curve[i - 1][0] + gap);
                    curve[i][1] = if ascending {
                        curve[i][1].max(curve[i - 1][1])
                    } else {
                        curve[i][1].min(curve[i - 1][1])
                    };
                }
            }
            for i in (0..curve.len()).rev() {
                if !movable[i] {
                    continue;
                }
                let max_x = curve.get(i + 1).map_or(1.0, |next| next[0] - gap);
                curve[i][0] = curve[i][0].min(max_x);
                if let Some(next) = curve.get(i + 1) {
                    curve[i][1] = if ascending {
                        curve[i][1].min(next[1])
                    } else {
                        curve[i][1].max(next[1])
                    };
                }
            }
        }
    }

    fn moved(&self, state: &State, step: &[f64], fraction: f64) -> State {
        let mut trial = state.clone();
        for (&parameter, &amount) in self.parameters.iter().zip(step) {
            parameter.apply(&mut trial, amount * fraction);
        }
        self.project(&mut trial);
        trial
    }
}

/// Generic groups distinguish neutral and colored pixels, split hues into
/// twelve sectors and use independent lightness and chroma ranges in OKLab.
fn color_group([lightness, a, b]: Rgb) -> usize {
    let chroma = a.hypot(b);
    let hue = if chroma < 0.025 {
        12
    } else {
        ((b.atan2(a).rem_euclid(std::f64::consts::TAU) / std::f64::consts::TAU * 12.0) as usize)
            .min(11)
    };
    let lightness = ((lightness * 5.0) as usize).min(4);
    let chroma = if chroma < 0.025 {
        0
    } else if chroma < 0.115 {
        1
    } else {
        2
    };
    (lightness * 13 + hue) * 3 + chroma
}

struct Samples {
    source: Vec<Rgb>,
    target: Vec<Rgb>,
    global_weights: Vec<f64>,
    balanced_weights: Vec<f64>,
    method: MatrixFit,
}

impl Samples {
    fn new(scan: &Rgb32FImage, reference: &RgbImage, trim: f64, method: MatrixFit) -> Result<Self> {
        // Look at a larger uniform pool to estimate color frequencies and
        // choose representative pairs. Only MAX_SAMPLES enter the fit loss.
        let (source, encoded) = optimize::sample_pairs(
            scan,
            reference,
            trim,
            optimize::MAX_SAMPLES * CANDIDATE_POOL_MULTIPLIER,
            |input, output| {
                (
                    std::array::from_fn(|i| f64::from(input[i])),
                    std::array::from_fn(|i| f64::from(output[i]) / 255.0),
                )
            },
        )?;
        let labs: Vec<_> = encoded
            .iter()
            .map(|rgb: &Rgb| srgb_to_oklab(*rgb))
            .collect();
        let groups: Vec<_> = labs.iter().copied().map(color_group).collect();
        let mut counts = [0usize; COLOR_GROUPS];
        for &group in &groups {
            counts[group] += 1;
        }
        let frequencies = counts.map(|count| count as f64 / groups.len() as f64);
        let mut balanced_mass = frequencies.map(|frequency| frequency.powf(GROUP_BALANCE_EXPONENT));
        let total: f64 = balanced_mass.iter().sum();
        for mass in &mut balanced_mass {
            *mass /= total;
        }
        let indices = if source.len() <= optimize::MAX_SAMPLES {
            (0..source.len()).collect()
        } else {
            index::sample_weighted(
                &mut StdRng::seed_from_u64(43),
                source.len(),
                |i| {
                    let group = groups[i];
                    (0.5 * frequencies[group] + 0.5 * balanced_mass[group]) / counts[group] as f64
                },
                optimize::MAX_SAMPLES,
            )?
            .into_vec()
        };
        let mut selected_counts = [0usize; COLOR_GROUPS];
        for &i in &indices {
            selected_counts[groups[i]] += 1;
        }
        let weights = |mass: &[f64; COLOR_GROUPS]| {
            let mut selected: Vec<_> = indices
                .iter()
                .map(|&i| {
                    let group = groups[i];
                    mass[group] / selected_counts[group] as f64
                })
                .collect();
            let total: f64 = selected.iter().sum();
            for weight in &mut selected {
                *weight /= total;
            }
            selected
        };
        let global_weights = weights(&frequencies);
        let balanced_weights = weights(&balanced_mass);
        let target = indices
            .iter()
            .map(|&i| match method {
                MatrixFit::Perceptual => labs[i].map(|value| value * 100.0),
                MatrixFit::Rgb => encoded[i].map(|value| value * 255.0),
                MatrixFit::Off => unreachable!("Disabled matrix fitting does not sample pixels"),
            })
            .collect();
        Ok(Self {
            source: indices.iter().map(|&i| source[i]).collect(),
            target,
            global_weights,
            balanced_weights,
            method,
        })
    }

    fn deltas(&self, state: &State) -> Option<Vec<Rgb>> {
        // prepare() validates the input adjustment and retains the standard
        // output inverse. Invalid trial matrices or curves are discarded.
        let transform = state.transform.prepare().ok()?;
        let curves = [
            PreparedBezier::new(&state.curves[0]).ok()?,
            PreparedBezier::new(&state.curves[1]).ok()?,
            PreparedBezier::new(&state.curves[2]).ok()?,
        ];
        let delta: Vec<_> =
            self.source
                .iter()
                .zip(&self.target)
                .map(|(&source, &target)| {
                    let working = transform.to_working_rgb(source);
                    let mapped =
                        std::array::from_fn(|channel| curves[channel].evaluate(working[channel]));
                    let actual = match self.method {
                        MatrixFit::Perceptual => oklab(transform.from_working_linear_rgb(mapped))
                            .map(|value| value * 100.0),
                        MatrixFit::Rgb => transform
                            .from_working_rgb(mapped)
                            .map(|value| value * 255.0),
                        MatrixFit::Off => {
                            unreachable!("Disabled matrix fitting does not render trials")
                        }
                    };
                    std::array::from_fn(|i| actual[i] - target[i])
                })
                .collect();
        delta
            .iter()
            .flatten()
            .all(|value| value.is_finite())
            .then_some(delta)
    }
}

struct Objective<'a> {
    samples: &'a Samples,
    weights: Vec<f64>,
}

impl<'a> Objective<'a> {
    fn new(samples: &'a Samples, balance: f64) -> Self {
        let weights = samples
            .global_weights
            .iter()
            .zip(&samples.balanced_weights)
            .map(|(&global, &balanced)| (1.0 - balance) * global + balance * balanced)
            .collect();
        Self { samples, weights }
    }

    // Loss units are explicit: OKLab differences are scaled by 100, or
    // display RGB differences by 255. Thresholds and priors use those units.
    fn threshold(&self) -> f64 {
        if self.samples.method == MatrixFit::Perceptual {
            3.0
        } else {
            8.0
        }
    }

    fn matrix_prior(&self) -> f64 {
        if self.samples.method == MatrixFit::Perceptual {
            0.3
        } else {
            0.015
        }
    }

    fn bias_prior(&self) -> f64 {
        if self.samples.method == MatrixFit::Perceptual {
            0.25
        } else {
            0.0
        }
    }

    fn bias(&self, delta: &[Rgb]) -> Rgb {
        let mut bias = [0.0; 3];
        for (residual, &weight) in delta.iter().zip(&self.samples.global_weights) {
            for c in 0..3 {
                bias[c] += residual[c] * weight;
            }
        }
        bias
    }

    fn error(&self, delta: &[Rgb], state: &State) -> f64 {
        let threshold = self.threshold();
        // Pseudo-Huber: the algebraically equivalent expression avoids
        // cancellation for residuals close to zero.
        let robust =
            |squared: f64| 2.0 * squared / ((1.0 + squared / threshold.powi(2)).sqrt() + 1.0);
        let mut loss = delta
            .iter()
            .zip(&self.weights)
            .map(|(d, &weight)| {
                let error = if self.samples.method == MatrixFit::Perceptual {
                    robust(d.iter().map(|value| value * value).sum())
                } else {
                    d.iter().map(|value| robust(value * value)).sum()
                };
                error * weight
            })
            .sum::<f64>();
        if self.bias_prior() > 0.0 {
            loss += self.bias_prior()
                * self
                    .bias(delta)
                    .iter()
                    .map(|value| value * value)
                    .sum::<f64>();
        }
        loss + self.matrix_prior()
            * state
                .coefficients()
                .iter()
                .map(|value| value * value)
                .sum::<f64>()
    }

    /// Freeze the robust weights while differentiating. The projected line
    /// search evaluates the original nonlinear loss for every trial.
    fn residual_scales(&self, delta: &[Rgb]) -> Vec<Rgb> {
        let threshold = self.threshold();
        let scale = |weight: f64, squared: f64| {
            (weight / (1.0 + squared / threshold.powi(2)).sqrt()).sqrt()
        };
        delta
            .iter()
            .zip(&self.weights)
            .map(|(d, &weight)| {
                if self.samples.method == MatrixFit::Perceptual {
                    [scale(weight, d.iter().map(|value| value * value).sum()); 3]
                } else {
                    d.map(|value| scale(weight, value * value))
                }
            })
            .collect()
    }

    fn residual(&self, delta: &[Rgb], scales: &[Rgb], state: &State) -> Vec<f64> {
        let mut residual = Vec::with_capacity(delta.len() * 3 + 9);
        for (d, scale) in delta.iter().zip(scales) {
            residual.extend((0..3).map(|c| d[c] * scale[c]));
        }
        if self.bias_prior() > 0.0 {
            residual.extend(
                self.bias(delta)
                    .map(|value| value * self.bias_prior().sqrt()),
            );
        }
        residual.extend(
            state
                .coefficients()
                .map(|value| value * self.matrix_prior().sqrt()),
        );
        residual
    }
}

fn derivative(
    parameter: Parameter,
    layout: &Layout,
    state: &State,
    objective: &Objective<'_>,
    scales: &[Rgb],
    initial: &[f64],
) -> Vec<f64> {
    let trial = |sign| {
        let mut trial = state.clone();
        parameter.apply(&mut trial, sign * DIFFERENCE_STEP);
        layout.project(&mut trial);
        let step = (parameter.value(&trial) - parameter.value(state)) / parameter.scale;
        if step.abs() <= 1e-12 {
            return None;
        }
        let delta = objective.samples.deltas(&trial)?;
        Some((objective.residual(&delta, scales, &trial), step))
    };
    match (trial(1.0), trial(-1.0)) {
        (Some((plus, a)), Some((minus, b))) if (a - b).abs() > 1e-12 => plus
            .iter()
            .zip(minus)
            .map(|(p, m)| (p - m) / (a - b))
            .collect(),
        (Some((values, step)), _) | (_, Some((values, step))) => values
            .iter()
            .zip(initial)
            .map(|(after, before)| (after - before) / step)
            .collect(),
        _ => vec![0.0; initial.len()],
    }
}

/// Form a small normal-equation system in scaled parameter space. Keeping the
/// Jacobian columns as rows also gives each parallel difference contiguous storage.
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
    for i in 0..damped.rows() {
        let diagonal = damped.at_2d_mut::<f64>(i, i)?;
        *diagonal += damping * diagonal.max(1e-7);
    }
    let mut step = Mat::default();
    if !core::solve(&damped, gradient, &mut step, core::DECOMP_CHOLESKY)? {
        return Ok(None);
    }
    let step = step.data_typed::<f64>()?;
    if step.iter().any(|value| !value.is_finite()) {
        return Ok(None);
    }
    let largest = step.iter().map(|value| value.abs()).fold(1.0, f64::max);
    Ok(Some(step.iter().map(|value| value / largest).collect()))
}

fn refine(mut state: State, objective: &Objective<'_>, layout: &Layout) -> State {
    let Some(mut delta) = objective.samples.deltas(&state) else {
        return state;
    };
    let mut best = objective.error(&delta, &state);
    let mut damping = 1e-3;
    let iterations = if state
        .curves
        .iter()
        .any(|curve| curve.len() > optimize::MAX_MOVABLE_ANCHORS)
    {
        DENSE_ITERATIONS
    } else {
        MAX_ITERATIONS
    };
    // Iteratively reweighted damped Gauss–Newton. Matrix entries and anchors
    // move together, so adjustments are evaluated in the resulting coordinates.
    for _ in 0..iterations {
        let scales = objective.residual_scales(&delta);
        let initial = objective.residual(&delta, &scales, &state);
        let columns: Vec<_> = layout
            .parameters
            .par_iter()
            .map(|&parameter| derivative(parameter, layout, &state, objective, &scales, &initial))
            .collect();
        let Ok((normal, gradient)) = normal_equations(&columns, &initial) else {
            break;
        };
        let previous = best;
        'search: for _ in 0..7 {
            if let Ok(Some(step)) = damped_step(&normal, &gradient, damping) {
                for fraction in [1.0, 0.5, 0.25, 0.125, 0.0625, 0.03125] {
                    let trial = layout.moved(&state, &step, fraction);
                    if let Some(trial_delta) = objective.samples.deltas(&trial) {
                        let error = objective.error(&trial_delta, &trial);
                        if error < best - 1e-7 {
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
        if previous - best < 1e-6 {
            break;
        }
    }
    state
}

/// Propose a moderately and a strongly color-balanced joint fit. The caller
/// compares the rendered previews with the original curve-only result.
pub(super) fn candidates(
    scan: &Rgb32FImage,
    reference: &RgbImage,
    trim: f64,
    transform: &ColorTransform,
    curves: &CurveSet,
    method: MatrixFit,
) -> Result<Vec<(CurveSet, ColorTransform)>> {
    let CurveSet::Rgb { red, green, blue } = curves else {
        return Ok(Vec::new());
    };
    if method == MatrixFit::Off {
        return Ok(Vec::new());
    }
    let mut state = State {
        transform: transform.clone(),
        curves: [red.clone(), green.clone(), blue.clone()],
    };
    // Preserve a manually supplied adjustment outside the optimizer's range.
    if state
        .coefficients()
        .iter()
        .any(|value| value.abs() > MAX_OFF_DIAGONAL)
    {
        return Ok(Vec::new());
    }
    let layout = Layout::new(&state, method)?;
    let samples = Samples::new(scan, reference, trim, method)?;
    let mut candidates = Vec::with_capacity(2);
    for balance in [0.30, 0.75] {
        state = refine(state, &Objective::new(&samples, balance), &layout);
        candidates.push(state.settings_pair());
    }
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb as Pixel;

    #[test]
    fn color_stratified_samples_are_deterministic_and_bounded() {
        let scan = Rgb32FImage::from_fn(160, 100, |x, y| {
            Pixel([x as f32 / 160.0, y as f32 / 100.0, 0.4])
        });
        let reference = RgbImage::from_fn(160, 100, |x, y| {
            Pixel([x as u8, y as u8, ((x + y) % 256) as u8])
        });
        let a = Samples::new(&scan, &reference, 0.0, MatrixFit::Rgb).unwrap();
        let b = Samples::new(&scan, &reference, 0.0, MatrixFit::Rgb).unwrap();
        assert_eq!(a.source.len(), optimize::MAX_SAMPLES);
        assert_eq!(a.source, b.source);
        assert_eq!(a.target, b.target);
        assert_eq!(a.global_weights, b.global_weights);
        assert_eq!(a.balanced_weights, b.balanced_weights);
        for weights in [&a.global_weights, &a.balanced_weights] {
            assert!(
                weights
                    .iter()
                    .all(|weight| weight.is_finite() && *weight > 0.0)
            );
            assert!((weights.iter().sum::<f64>() - 1.0).abs() < 1e-10);
        }
    }

    #[test]
    fn fits_independent_input_matrix_with_unequal_monotone_curves() {
        let scan = Rgb32FImage::from_fn(20, 20, |x, y| {
            Pixel([
                0.04 + x as f32 * 0.036,
                0.05 + y as f32 * 0.031,
                0.03 + ((x * 7 + y * 11) % 20) as f32 * 0.039,
            ])
        });
        let base = ColorTransform::prophoto();
        let mut desired = base.clone();
        desired.input_adjustment_matrix = [
            [1.05, 0.0, -0.05],
            [0.035, 0.945, 0.02],
            [0.012, -0.08, 1.068],
        ];
        let prepared = desired.prepare().unwrap();
        let points = [
            vec![[0.0, 0.9], [0.4, 0.52], [1.0, 0.02]],
            vec![[0.0, 0.05], [0.3, 0.25], [0.7, 0.82], [1.0, 0.97]],
            vec![
                [0.0, 0.95],
                [0.2, 0.63],
                [0.35, 0.4],
                [0.7, 0.1],
                [1.0, 0.0],
            ],
        ];
        let prepared_curves = points
            .each_ref()
            .map(|points| PreparedBezier::new(points).unwrap());
        let reference = RgbImage::from_fn(scan.width(), scan.height(), |x, y| {
            let input = prepared.to_working_rgb(scan.get_pixel(x, y).0.map(f64::from));
            let mapped = std::array::from_fn(|c| prepared_curves[c].evaluate(input[c]));
            Pixel(
                prepared
                    .from_working_rgb(mapped)
                    .map(|v| (v * 255.0).round() as u8),
            )
        });
        let [red, green, blue] = points.clone();
        let curves = CurveSet::Rgb { red, green, blue };
        let scoring = Samples::new(&scan, &reference, 0.0, MatrixFit::Rgb).unwrap();
        let error = |transform: &ColorTransform, curves: Curves| {
            scoring
                .deltas(&State {
                    transform: transform.clone(),
                    curves,
                })
                .unwrap()
                .iter()
                .flatten()
                .map(|v| v.abs())
                .sum::<f64>()
                / (scoring.source.len() * 3) as f64
        };
        let before = error(&base, points.clone());
        for method in [MatrixFit::Rgb, MatrixFit::Perceptual] {
            let fitted = candidates(&scan, &reference, 0.0, &base, &curves, method).unwrap();
            assert_eq!(fitted.len(), 2);
            let mut best = before;
            for (fit, transform) in fitted {
                transform.prepare().unwrap();
                assert_ne!(
                    transform.input_adjustment_matrix,
                    base.input_adjustment_matrix
                );
                let CurveSet::Rgb { red, green, blue } = fit else {
                    panic!("expected RGB curves")
                };
                let candidate = [red, green, blue];
                for (channel, curve) in candidate.iter().enumerate() {
                    assert_eq!(curve.len(), points[channel].len());
                    assert!(curve.windows(2).all(|p| p[0][0] < p[1][0]
                        && if channel == 1 {
                            p[0][1] <= p[1][1]
                        } else {
                            p[0][1] >= p[1][1]
                        }));
                }
                assert!(
                    transform
                        .input_adjustment_matrix
                        .iter()
                        .all(|row| (row.iter().sum::<f64>() - 1.0).abs() < 1e-12)
                );
                best = best.min(error(&transform, candidate));
            }
            assert!(
                best < before * 0.8,
                "{method:?} did not improve RGB error: {before} → {best}"
            );
        }
    }

    #[test]
    fn dense_parameter_projection_preserves_unselected_anchors() {
        let points: Vec<_> = (0..31)
            .map(|i| [i as f64 / 30.0, 1.0 - i as f64 / 30.0])
            .collect();
        let state = State {
            transform: ColorTransform::prophoto(),
            curves: std::array::from_fn(|_| points.clone()),
        };
        let layout = Layout::new(&state, MatrixFit::Rgb).unwrap();
        assert_eq!(
            layout.parameters.len(),
            6 + 3 * 2 * optimize::MAX_MOVABLE_ANCHORS
        );
        let trial = layout.moved(&state, &vec![1.0; layout.parameters.len()], 1.0);
        for (curve, movable) in trial.curves.iter().zip(&layout.movable) {
            PreparedBezier::new(curve).unwrap();
            assert!(curve.windows(2).all(|p| p[0][1] >= p[1][1]));
            for (i, &can_move) in movable.iter().enumerate() {
                if !can_move {
                    assert_eq!(curve[i], points[i]);
                }
            }
        }
    }

    #[test]
    fn monochrome_and_off_propose_no_matrix_fit() {
        let scan = Rgb32FImage::new(2, 2);
        let reference = RgbImage::new(2, 2);
        let base = ColorTransform::prophoto();
        let points = vec![[0.0, 0.0], [1.0, 1.0]];
        let gray = CurveSet::Monochrome {
            gray: points.clone(),
        };
        assert!(
            candidates(&scan, &reference, 0.0, &base, &gray, MatrixFit::Perceptual)
                .unwrap()
                .is_empty()
        );
        let rgb = CurveSet::Rgb {
            red: points.clone(),
            green: points.clone(),
            blue: points,
        };
        assert!(
            candidates(&scan, &reference, 0.0, &base, &rgb, MatrixFit::Off)
                .unwrap()
                .is_empty()
        );
    }
}

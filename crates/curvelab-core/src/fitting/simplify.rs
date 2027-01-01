//! Reduce a densely sampled curve to a few shape-preserving Bézier anchors.

use super::Point;
use anyhow::Result;
use model::bezier::PreparedBezier;

fn active_points(curve: &[Point]) -> Vec<Point> {
    let first = curve.windows(2).position(|pair| pair[0][1] != pair[1][1]);
    let last = curve.windows(2).rposition(|pair| pair[0][1] != pair[1][1]);
    match (first, last) {
        (Some(first), Some(last)) => curve[first..=last + 1].to_vec(),
        // A flat curve needs only its two endpoints.
        _ => vec![curve[0], curve[curve.len() - 1]],
    }
}

pub(super) struct Simplifier {
    points: Vec<Point>,
    samples: Vec<Point>,
    errors: Vec<Vec<f64>>,
    best: Vec<Vec<f64>>,
    previous: Vec<Vec<usize>>,
}

impl Simplifier {
    pub(super) fn new(curve: &[Point]) -> Self {
        let points = active_points(curve);
        let samples = sample_segments(&points);
        Self {
            points,
            samples,
            errors: Vec::new(),
            best: Vec::new(),
            previous: Vec::new(),
        }
    }

    /// Extend the endpoint-preserving dynamic program only as far as needed.
    fn linear_seed(&mut self, max_points: usize) -> Vec<usize> {
        let points = &self.points;
        let n = points.len();
        if self.errors.is_empty() {
            let mut errors = vec![vec![f64::INFINITY; n]; n];
            for (start, start_point) in points.iter().enumerate().take(n - 1) {
                for end in start + 1..n {
                    let slope =
                        (points[end][1] - start_point[1]) / (points[end][0] - start_point[0]);
                    errors[start][end] = points[start + 1..end]
                        .iter()
                        .map(|point| {
                            let delta_x = point[0] - start_point[0];
                            let delta_y = point[1] - start_point[1];
                            (delta_x * slope - delta_y).abs()
                        })
                        .fold(0.0, f64::max);
                }
            }

            self.errors = errors;
            self.best = vec![vec![f64::INFINITY; n]; 2];
            self.previous = vec![vec![0; n]; 2];
            self.best[1][0] = 0.0;
        }
        let best = &mut self.best;
        let previous = &mut self.previous;
        for size in best.len()..=max_points {
            best.push(vec![f64::INFINITY; n]);
            previous.push(vec![0; n]);
            for end in size - 1..n {
                for start in size - 2..end {
                    let error = best[size - 1][start].max(self.errors[start][end]);
                    if error < best[size][end] {
                        best[size][end] = error;
                        previous[size][end] = start;
                    }
                }
            }
        }

        // If fewer anchors attain the same error, choose the shorter curve.
        let mut size = (2..=max_points)
            .min_by(|&a, &b| best[a][n - 1].total_cmp(&best[b][n - 1]))
            .unwrap();
        let mut end = n - 1;
        let mut anchors = vec![end];
        while size > 1 {
            end = previous[size][end];
            anchors.push(end);
            size -= 1;
        }
        anchors.reverse();
        anchors
    }

    /// Refine a linear seed for actual cubic interpolation, testing both sampled
    /// points and a few interior values of each interval. Preserve endpoints of
    /// the active range and keep anchors on the original sampled curve.
    pub(super) fn simplify(&mut self, max_points: usize) -> Result<Vec<Point>> {
        if self.points.len() <= max_points {
            return Ok(self.points.clone());
        }
        let mut anchors = self.linear_seed(max_points);
        let points = &self.points;
        let samples = &self.samples;
        let mut best = score(points, &anchors, samples)?;

        // Use spare anchors to address the largest remaining deviations.
        while anchors.len() < max_points {
            let prepared = PreparedBezier::new(&select(points, &anchors))?;
            let mut available: Vec<_> = points
                .iter()
                .enumerate()
                .filter(|(index, _)| anchors.binary_search(index).is_err())
                .map(|(index, &[x, y])| (index, (prepared.evaluate(x) - y).abs()))
                .collect();
            available.sort_by(|a, b| b.1.total_cmp(&a.1));

            let mut improved = None;
            for &(candidate, _) in available.iter().take(16) {
                let mut trial = anchors.clone();
                let position = trial.binary_search(&candidate).unwrap_err();
                trial.insert(position, candidate);
                let quality = score(points, &trial, samples)?;
                if quality < best {
                    best = quality;
                    improved = Some(trial);
                }
            }
            match improved {
                Some(trial) => anchors = trial,
                None => break,
            }
        }

        // Refine anchors one at a time with their neighbours fixed. For long
        // intervals try 33 coarse positions first and search the winning region.
        for sweep in 0..4 {
            let mut changed = false;
            let count = anchors.len();
            for index in 1..count - 1 {
                let position = if sweep % 2 == 0 {
                    index
                } else {
                    count - 1 - index
                };
                let low = anchors[position - 1] + 1;
                let high = anchors[position + 1] - 1;
                let previous = anchors[position];
                let candidates = (high - low + 1).min(33);
                let coarse: Vec<_> = if candidates == 1 {
                    vec![low]
                } else {
                    (0..candidates)
                        .map(|i| low + i * (high - low) / (candidates - 1))
                        .collect()
                };
                let mut trial = anchors.clone();
                let mut best_index = previous;
                for &candidate in &coarse {
                    trial[position] = candidate;
                    let quality = score(points, &trial, samples)?;
                    if quality < best {
                        best = quality;
                        best_index = candidate;
                    }
                }
                if coarse.len() < high - low + 1 {
                    let step = coarse
                        .windows(2)
                        .map(|pair| pair[1] - pair[0])
                        .max()
                        .unwrap();
                    let fine_low = low.max(best_index.saturating_sub(step));
                    let fine_high = high.min(best_index + step);
                    for candidate in fine_low..=fine_high {
                        trial[position] = candidate;
                        let quality = score(points, &trial, samples)?;
                        if quality < best {
                            best = quality;
                            best_index = candidate;
                        }
                    }
                }
                if best_index != previous {
                    changed = true;
                    anchors[position] = best_index;
                }
            }
            if !changed {
                break;
            }
        }
        Ok(select(points, &anchors))
    }
}

fn select(points: &[Point], anchors: &[usize]) -> Vec<Point> {
    anchors.iter().map(|&index| points[index]).collect()
}

fn sample_segments(points: &[Point]) -> Vec<Point> {
    let mut samples = Vec::with_capacity((points.len() - 1) * 4 + 1);
    for pair in points.windows(2) {
        let [a, b] = [pair[0], pair[1]];
        let dx = b[0] - a[0];
        let slope = (b[1] - a[1]) / dx;
        samples.push(a);
        for fraction in [0.25, 0.5, 0.75] {
            let x = a[0] + dx * fraction;
            samples.push([x, a[1] + (x - a[0]) * slope]);
        }
    }
    samples.push(points[points.len() - 1]);
    samples
}

fn score(points: &[Point], anchors: &[usize], samples: &[Point]) -> Result<(f64, f64)> {
    let prepared = PreparedBezier::new(&select(points, anchors))?;
    let (mut max_error, mut sum) = (0.0_f64, 0.0);
    for &[x, y] in samples {
        let error = (prepared.evaluate(x) - y).abs();
        max_error = max_error.max(error);
        sum += error;
    }
    let mean = sum / samples.len() as f64;
    Ok((mean, max_error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_extension_is_implicit() {
        let curve = [[0.0, 1.0], [0.1, 1.0], [0.2, 0.0], [1.0, 0.0]];
        assert_eq!(
            Simplifier::new(&curve).simplify(6).unwrap(),
            [[0.1, 1.0], [0.2, 0.0]]
        );
    }

    #[test]
    fn simplify_uses_at_most_requested_anchors() {
        let curve: Vec<_> = (0..101)
            .map(|i| {
                let x = i as f64 / 100.0;
                [x, 1.0 - x * x]
            })
            .collect();
        let mut prepared = Simplifier::new(&curve);
        for cap in [2, 6, 3, 6, 2, 8] {
            let fitted = prepared.simplify(cap).unwrap();
            assert_eq!(fitted, Simplifier::new(&curve).simplify(cap).unwrap());
            assert!(fitted.len() <= cap);
            assert_eq!(fitted.first(), curve.first());
            assert_eq!(fitted.last(), curve.last());
            assert!(
                fitted
                    .windows(2)
                    .all(|p| p[0][0] < p[1][0] && p[0][1] >= p[1][1])
            );
        }
    }
}

//! Shape-preserving cubic Bézier curves with derived tangents.

use anyhow::{Result, ensure};

pub(crate) fn validate_points(points: &[[f64; 2]]) -> Result<()> {
    ensure!(
        points.len() >= 2,
        "A curve requires at least two [x, y] points"
    );
    ensure!(
        points
            .iter()
            .flatten()
            .all(|value| (0.0..=1.0).contains(value))
            && points.windows(2).all(|pair| pair[0][0] < pair[1][0]),
        "Curve points must be in [0, 1], with strictly increasing x values"
    );
    Ok(())
}

fn endpoint_slope(h0: f64, h1: f64, d0: f64, d1: f64) -> f64 {
    let fraction = h0 / (h0 + h1);
    let slope = d0 + fraction * (d0 - d1);
    if d0 == 0.0 || slope.signum() != d0.signum() {
        0.0
    } else if d0.signum() != d1.signum() && slope.abs() > 3.0 * d0.abs() {
        3.0 * d0
    } else {
        slope
    }
}

fn tangents(points: &[[f64; 2]]) -> Vec<f64> {
    let widths: Vec<_> = points.windows(2).map(|p| p[1][0] - p[0][0]).collect();
    let changes: Vec<_> = points
        .windows(2)
        .zip(&widths)
        .map(|(p, width)| (p[1][1] - p[0][1]) / width)
        .collect();
    let count = points.len();
    let mut slopes = vec![0.0; count];
    if count == 2 {
        slopes.fill(changes[0]);
    } else {
        // Weighted harmonic means preserve the direction of adjacent
        // segments. Flat segments and local extrema have horizontal tangents.
        for i in 1..count - 1 {
            let previous = changes[i - 1];
            let following = changes[i];
            if previous != 0.0 && following != 0.0 && previous.signum() == following.signum() {
                let weight = 1.0 + widths[i] / (widths[i - 1] + widths[i]);
                let smaller = previous.abs().min(following.abs());
                let denominator = weight * (smaller / previous.abs())
                    + (3.0 - weight) * (smaller / following.abs());
                slopes[i] = previous.signum() * smaller * (3.0 / denominator);
            }
        }
        slopes[0] = endpoint_slope(widths[0], widths[1], changes[0], changes[1]);
        slopes[count - 1] = endpoint_slope(
            widths[count - 2],
            widths[count - 3],
            changes[count - 2],
            changes[count - 3],
        );
    }
    // Outside the first and last anchors the curve is extended constantly.
    // Match the corresponding tangents to those horizontal regions.
    if points[0][0] > 0.0 {
        slopes[0] = 0.0;
    }
    if points[count - 1][0] < 1.0 {
        slopes[count - 1] = 0.0;
    }
    slopes
}

#[derive(Clone, Debug)]
struct Segment {
    start: f64,
    end: f64,
    width: f64,
    coefficients: [f64; 3],
}

#[derive(Clone, Debug)]
pub struct PreparedBezier {
    x: Vec<f64>,
    segments: Vec<Segment>,
}

impl PreparedBezier {
    pub fn new(points: &[[f64; 2]]) -> Result<Self> {
        validate_points(points)?;
        let slopes = tangents(points);
        let mut segments = Vec::with_capacity(points.len() - 1);

        for (index, pair) in points.windows(2).enumerate() {
            let width = pair[1][0] - pair[0][0];
            let start = pair[0][1];
            let end = pair[1][1];
            let delta = end - start;
            let first_handle = width * slopes[index] / 3.0;
            let second_handle = delta - width * slopes[index + 1] / 3.0;
            let coefficients = [
                3.0 * first_handle,
                3.0 * (second_handle - 2.0 * first_handle),
                delta + 3.0 * (first_handle - second_handle),
            ];
            ensure!(
                coefficients.iter().all(|value| value.is_finite()),
                "Curve anchor spacing is too small to compute finite tangents"
            );
            segments.push(Segment {
                start,
                end,
                width,
                coefficients,
            });
        }

        Ok(Self {
            x: points.iter().map(|point| point[0]).collect(),
            segments,
        })
    }

    /// Evaluate precomputed cubic coefficients, extending endpoints constantly.
    pub fn evaluate(&self, value: f64) -> f64 {
        let index = self
            .x
            .partition_point(|x| *x <= value)
            .saturating_sub(1)
            .min(self.segments.len() - 1);
        let segment = &self.segments[index];
        let t = (value - self.x[index]) / segment.width;
        if t <= 0.0 {
            return segment.start;
        }
        if t >= 1.0 {
            return segment.end;
        }
        let [first, second, third] = segment.coefficients;
        let result = ((third * t + second) * t + first) * t + segment.start;
        result.clamp(
            segment.start.min(segment.end),
            segment.start.max(segment.end),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_two_point_curve() {
        let curve = PreparedBezier::new(&[[0.0, 1.0], [1.0, 0.0]]).unwrap();
        for i in 0..=100 {
            let x = f64::from(i) / 100.0;
            assert!((curve.evaluate(x) - (1.0 - x)).abs() < 1e-14);
        }
    }

    #[test]
    fn curve_follows_anchors_without_overshoot() {
        let points = [[0.15, 1.0], [0.3, 0.8], [0.55, 0.2], [0.8, 0.0]];
        let curve = PreparedBezier::new(&points).unwrap();
        for [x, y] in points {
            assert_eq!(curve.evaluate(x), y);
        }
        assert_eq!(curve.evaluate(0.0), 1.0);
        assert_eq!(curve.evaluate(1.0), 0.0);
        // Intermediate values from the original Python interpolation.
        for (x, expected) in [0.175, 0.213, 0.4, 0.565, 0.744].into_iter().zip([
            0.9909991386735573,
            0.9494921674418605,
            0.5573209302325581,
            0.18202160000000012,
            0.013928857600000039,
        ]) {
            assert!((curve.evaluate(x) - expected).abs() < 1e-14);
        }
        for i in 1..=200 {
            assert!(
                curve.evaluate(f64::from(i) / 200.0) <= curve.evaluate(f64::from(i - 1) / 200.0)
            );
        }
    }

    #[test]
    fn rejects_invalid_control_point_sequences() {
        assert!(PreparedBezier::new(&[[0.0, 1.0], [0.0, 0.0]]).is_err());
        assert!(PreparedBezier::new(&[[0.0, 1.0], [1.0, f64::NAN]]).is_err());
    }
}

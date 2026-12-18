//! Explicitly stored working-space transform from normalized scanner RGB.

use anyhow::{Result, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

type Matrix = [[f64; 3]; 3];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ColorTransform {
    pub matrix: Matrix,
    pub gamma: f64,
    pub linear_threshold: f64,
    pub linear_scale: f64,
}

impl ColorTransform {
    pub fn prophoto() -> Self {
        // Standard linear sRGB -> XYZ D65 -> Bradford D50 -> linear ProPhoto.
        // https://www.w3.org/TR/css-color-4/#color-conversion-code
        Self {
            matrix: [
                [0.5292769776226118, 0.330154501978493, 0.1405685203988956],
                [
                    0.09836585954044923,
                    0.8734707129069618,
                    0.028163427552589018,
                ],
                [
                    0.016875340921386848,
                    0.11765941425612084,
                    0.8654652448224923,
                ],
            ],
            gamma: 1.8,
            linear_threshold: 1.0 / 512.0,
            linear_scale: 16.0,
        }
    }

    pub(crate) fn validate_neutral_axis(&self) -> Result<()> {
        ensure!(
            self.matrix
                .iter()
                .all(|row| (row.iter().sum::<f64>() - 1.0).abs() <= 1e-12),
            "Monochrome curves require a working-space matrix that preserves neutral gray"
        );
        Ok(())
    }

    pub fn prepare(&self) -> Result<PreparedTransform> {
        ensure!(
            self.matrix.iter().flatten().all(|value| value.is_finite()),
            "Working-space matrix must contain finite values"
        );
        let inverse = invert_matrix(self.matrix)?;

        ensure!(
            self.gamma.is_finite()
                && self.gamma > 0.0
                && self.gamma.recip().is_finite()
                && (0.0..=1.0).contains(&self.linear_threshold)
                && self.linear_scale.is_finite()
                && self.linear_scale > 0.0,
            "Invalid working-space gamma or linear toe"
        );
        let linear = self.linear_scale * self.linear_threshold;
        let nonlinear = self.linear_threshold.powf(self.gamma.recip());
        ensure!(
            linear.is_finite()
                && (linear - nonlinear).abs() <= 1e-9 * linear.abs().max(nonlinear.abs()),
            "Working-space gamma curve must be continuous at the linear threshold"
        );

        Ok(PreparedTransform {
            matrix: self.matrix,
            inverse,
            gamma: self.gamma,
            inverse_gamma: self.gamma.recip(),
            linear_threshold: self.linear_threshold,
            linear_scale: self.linear_scale,
        })
    }
}

pub(crate) fn is_monochrome<T: PartialEq + Sync>(samples: &[T]) -> bool {
    samples
        .par_chunks_exact(3)
        .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2])
}

pub(crate) fn srgb_decode(component: f64) -> f64 {
    let value = component.clamp(0.0, 1.0);
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb_encode(value: f64) -> f64 {
    let encoded = if value <= 0.0031308 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    encoded.clamp(0.0, 1.0)
}

fn multiply(matrix: &Matrix, value: [f64; 3]) -> [f64; 3] {
    matrix.map(|row| row[0] * value[0] + row[1] * value[1] + row[2] * value[2])
}

fn matrix_scale(matrix: &Matrix) -> f64 {
    matrix
        .iter()
        .flatten()
        .map(|value| value.abs())
        .fold(0.0, f64::max)
}

fn determinant(a: Matrix) -> f64 {
    a[0][0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1])
        - a[0][1] * (a[1][0] * a[2][2] - a[1][2] * a[2][0])
        + a[0][2] * (a[1][0] * a[2][1] - a[1][1] * a[2][0])
}

/// Compute the largest singular value from the largest eigenvalue of A^T A.
fn spectral_norm(matrix: Matrix) -> f64 {
    let scale = matrix_scale(&matrix);
    if scale == 0.0 {
        return 0.0;
    }
    let a = matrix.map(|row| row.map(|value| value / scale));
    let gram: Matrix =
        std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[k][i] * a[k][j]).sum()));
    let mean = (gram[0][0] + gram[1][1] + gram[2][2]) / 3.0;
    let centered: Matrix = std::array::from_fn(|i| {
        std::array::from_fn(|j| gram[i][j] - if i == j { mean } else { 0.0 })
    });
    let spread = (centered
        .iter()
        .flatten()
        .map(|value| value * value)
        .sum::<f64>()
        / 6.0)
        .sqrt();
    if spread == 0.0 {
        return mean.sqrt() * scale;
    }
    let normalized = centered.map(|row| row.map(|value| value / spread));
    let angle = (determinant(normalized) / 2.0).clamp(-1.0, 1.0).acos() / 3.0;
    (mean + 2.0 * spread * angle.cos()).sqrt() * scale
}

fn invert_matrix(matrix: Matrix) -> Result<Matrix> {
    // Scale before evaluating cofactors so that a finite, very large or very
    // small matrix does not overflow merely while computing its determinant.
    let scale = matrix_scale(&matrix);
    ensure!(scale > 0.0, "Working-space matrix must be invertible");
    let a = matrix.map(|row| row.map(|value| value / scale));
    let det = determinant(a);
    ensure!(
        det.is_finite() && det != 0.0,
        "Working-space matrix must be invertible"
    );
    let adjugate: Matrix = std::array::from_fn(|row| {
        std::array::from_fn(|col| {
            // Adjugate is the transpose of the cofactor matrix. Cycled indices
            // keep the alternating cofactor signs in the minor determinant.
            a[(col + 1) % 3][(row + 1) % 3] * a[(col + 2) % 3][(row + 2) % 3]
                - a[(col + 1) % 3][(row + 2) % 3] * a[(col + 2) % 3][(row + 1) % 3]
        })
    });
    let inverse = adjugate.map(|row| row.map(|value| value / det));
    ensure!(
        inverse.iter().flatten().all(|value| value.is_finite())
            && spectral_norm(a) * spectral_norm(inverse) <= 1e8,
        "Working-space matrix must be well-conditioned and invertible"
    );
    let inverse = inverse.map(|row| row.map(|value| value / scale));
    ensure!(
        inverse.iter().flatten().all(|value| value.is_finite()),
        "Working-space matrix inverse must be finite"
    );
    Ok(inverse)
}

#[derive(Clone, Debug)]
pub struct PreparedTransform {
    matrix: Matrix,
    inverse: Matrix,
    gamma: f64,
    inverse_gamma: f64,
    linear_threshold: f64,
    linear_scale: f64,
}

impl PreparedTransform {
    /// Convert normalized linear scanner RGB to gamma-encoded working coordinates.
    pub fn to_working_rgb(&self, linear_rgb: [f64; 3]) -> [f64; 3] {
        multiply(&self.matrix, linear_rgb).map(|component| self.to_working_gray(component))
    }

    /// Decode display-encoded sRGB and convert to working coordinates.
    pub fn reference_to_working(&self, reference: [f64; 3]) -> [f64; 3] {
        self.to_working_rgb(reference.map(srgb_decode))
    }

    /// Encode a neutral linear intensity in the working space. On the gray
    /// axis a neutral-preserving RGB matrix reduces to the identity.
    pub fn to_working_gray(&self, component: f64) -> f64 {
        let value = component.clamp(0.0, 1.0);
        if value <= self.linear_threshold {
            value * self.linear_scale
        } else {
            value.powf(self.inverse_gamma)
        }
    }

    pub fn reference_gray_to_working(&self, reference: f64) -> f64 {
        self.to_working_gray(srgb_decode(reference))
    }

    pub fn from_working_gray(&self, encoded: f64) -> f64 {
        srgb_encode(self.decode_working(encoded))
    }

    pub(crate) fn decode_working(&self, component: f64) -> f64 {
        let value = component.clamp(0.0, 1.0);
        if value <= self.linear_threshold * self.linear_scale {
            value / self.linear_scale
        } else {
            value.powf(self.gamma)
        }
    }

    pub(crate) fn linear_working_to_srgb(&self, linear: [f64; 3]) -> [f64; 3] {
        multiply(&self.inverse, linear).map(|value| value.clamp(0.0, 1.0))
    }

    /// Decode working coordinates and return linear sRGB clipped to display gamut.
    pub fn from_working_linear_rgb(&self, encoded: [f64; 3]) -> [f64; 3] {
        self.linear_working_to_srgb(encoded.map(|component| self.decode_working(component)))
    }

    /// Convert gamma-encoded working coordinates to display-encoded sRGB.
    pub fn from_working_rgb(&self, encoded: [f64; 3]) -> [f64; 3] {
        self.from_working_linear_rgb(encoded).map(srgb_encode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_space_round_trips_display_rgb() {
        let transform = ColorTransform::prophoto().prepare().unwrap();
        for rgb in [
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [0.02, 0.4, 0.63],
            [0.9, 0.03, 0.1],
        ] {
            let restored = transform.from_working_rgb(transform.reference_to_working(rgb));
            for channel in 0..3 {
                assert!((rgb[channel] - restored[channel]).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn matches_prophoto_reference_values() {
        let transform = ColorTransform::prophoto().prepare().unwrap();
        let forward = transform.to_working_rgb([0.12, 0.021, 0.009]);
        let inverse = transform.from_working_rgb([0.75, 0.31, 0.16]);
        for (result, expected) in forward
            .into_iter()
            .zip([
                0.23132167870024287,
                0.14359986981905198,
                0.08680470089476262,
            ])
            .chain(
                inverse
                    .into_iter()
                    .zip([1.0, 0.11866992421835557, 0.14819041862833912]),
            )
        {
            assert!((result - expected).abs() < 1e-12);
        }
    }

    #[test]
    fn rejects_singular_and_discontinuous_transform() {
        let mut transform = ColorTransform::prophoto();
        transform.matrix[1] = transform.matrix[0];
        assert!(transform.prepare().is_err());
        let mut transform = ColorTransform::prophoto();
        transform.linear_scale = 15.0;
        assert!(transform.prepare().is_err());
    }
}

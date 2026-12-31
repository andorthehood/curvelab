//! Named working-space transforms from normalized linear source RGB.

use crate::bezier::PreparedBezier;
use anyhow::{Result, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

type Matrix = [[f64; 3]; 3];

const IDENTITY_MATRIX: Matrix = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum WorkingColorSpace {
    #[serde(rename = "prophoto_rgb")]
    ProPhotoRgb,
    #[serde(rename = "adobe_rgb")]
    AdobeRgb,
    #[serde(rename = "display_p3")]
    DisplayP3,
    #[serde(rename = "rec2020")]
    Rec2020,
    #[serde(rename = "linear_srgb")]
    LinearSrgb,
}

impl WorkingColorSpace {
    pub fn label(self) -> &'static str {
        match self {
            Self::ProPhotoRgb => "ProPhoto RGB",
            Self::AdobeRgb => "Adobe RGB (1998)",
            Self::DisplayP3 => "Display P3",
            Self::Rec2020 => "Rec. 2020",
            Self::LinearSrgb => "Linear sRGB",
        }
    }

    /// Standard linear sRGB to linear working RGB, including white-point
    /// adaptation for ProPhoto. The matrices are composed from the reference
    /// XYZ conversion matrices in CSS Color 4.
    /// https://www.w3.org/TR/css-color-4/#color-conversion-code
    pub fn base_matrix(self) -> Matrix {
        match self {
            // Linear sRGB → XYZ D65 → Bradford D50 → linear ProPhoto.
            Self::ProPhotoRgb => [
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
            // The remaining named spaces share sRGB's D65 white point.
            Self::AdobeRgb => [
                [0.7151256068556247, 0.2848743931443754, 0.0],
                [0.0, 1.0, 0.0],
                [0.0, 0.04116194845011847, 0.9588380515498816],
            ],
            Self::DisplayP3 => [
                [0.8224619687143623, 0.17753803128563775, 0.0],
                [0.03319419885096162, 0.9668058011490384, 0.0],
                [
                    0.017082630721120033,
                    0.07239744066396347,
                    0.9105199286149165,
                ],
            ],
            Self::Rec2020 => [
                [0.627403895934699, 0.3292830383778837, 0.043313065687417225],
                [
                    0.06909728935823208,
                    0.9195403950754587,
                    0.011362315566309178,
                ],
                [0.01639143887515028, 0.08801330787722575, 0.895595253247624],
            ],
            Self::LinearSrgb => IDENTITY_MATRIX,
        }
    }

    // Rec. ITU-R BT.2020-2 Table 4, using the continuous OETF coefficients
    // from the footnote rather than the rounded 10- and 12-bit values.
    // https://www.itu.int/rec/R-REC-BT.2020-2-201510-I
    const REC2020_ALPHA: f64 = 1.09929682680944;
    const REC2020_BETA: f64 = 0.018053968510807;

    fn encode(self, value: f64) -> f64 {
        match self {
            Self::ProPhotoRgb if value <= 1.0 / 512.0 => value * 16.0,
            Self::ProPhotoRgb => value.powf(1.0 / 1.8),
            Self::AdobeRgb => value.powf(256.0 / 563.0),
            Self::DisplayP3 => srgb_encode(value),
            Self::Rec2020 if value < Self::REC2020_BETA => value * 4.5,
            Self::Rec2020 => Self::REC2020_ALPHA * value.powf(0.45) - (Self::REC2020_ALPHA - 1.0),
            Self::LinearSrgb => value,
        }
    }

    fn decode(self, value: f64) -> f64 {
        match self {
            Self::ProPhotoRgb if value <= 16.0 / 512.0 => value / 16.0,
            Self::ProPhotoRgb => value.powf(1.8),
            Self::AdobeRgb => value.powf(563.0 / 256.0),
            Self::DisplayP3 => srgb_decode(value),
            Self::Rec2020 if value < 4.5 * Self::REC2020_BETA => value / 4.5,
            Self::Rec2020 => {
                ((value + Self::REC2020_ALPHA - 1.0) / Self::REC2020_ALPHA).powf(1.0 / 0.45)
            }
            Self::LinearSrgb => value,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ColorTransform {
    pub working_color_space: WorkingColorSpace,
    /// Relative input adjustment in linear working RGB, before encoding and curves.
    pub input_adjustment_matrix: Matrix,
}

impl ColorTransform {
    pub fn new(working_color_space: WorkingColorSpace) -> Self {
        Self {
            working_color_space,
            input_adjustment_matrix: IDENTITY_MATRIX,
        }
    }

    pub fn prophoto() -> Self {
        Self::new(WorkingColorSpace::ProPhotoRgb)
    }

    /// Convert linear source RGB to standard linear working RGB, then adjust the input.
    pub fn effective_input_matrix(&self) -> Matrix {
        let standard = self.working_color_space.base_matrix();
        self.input_adjustment_matrix.map(|row| {
            std::array::from_fn(|col| {
                row[0] * standard[0][col] + row[1] * standard[1][col] + row[2] * standard[2][col]
            })
        })
    }

    fn validate_neutral_axis(&self) -> Result<()> {
        ensure!(
            self.input_adjustment_matrix
                .iter()
                .all(|row| (row.iter().sum::<f64>() - 1.0).abs() <= 1e-12),
            "Color input adjustment matrix must preserve neutral gray"
        );
        Ok(())
    }

    pub fn prepare(&self) -> Result<PreparedTransform> {
        ensure!(
            self.input_adjustment_matrix
                .iter()
                .flatten()
                .all(|value| value.is_finite()),
            "Color input adjustment matrix must contain finite values"
        );
        self.validate_neutral_axis()?;
        let input_matrix = self.effective_input_matrix();
        ensure!(
            input_matrix.iter().flatten().all(|value| value.is_finite()),
            "Working-space input matrix must contain finite values"
        );
        invert_matrix(input_matrix)?;

        let reference_matrix = self.working_color_space.base_matrix();
        let output_matrix = invert_matrix(reference_matrix)?;

        Ok(PreparedTransform {
            input_matrix,
            reference_matrix,
            output_matrix,
            working_color_space: self.working_color_space,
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

pub(crate) fn srgb_encode(value: f64) -> f64 {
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

// Linear sRGB to OKLab matrices from https://bottosson.github.io/posts/oklab/.
const LMS: Matrix = [
    [0.4122214708, 0.5363325363, 0.0514459929],
    [0.2119034982, 0.6806995451, 0.1073969566],
    [0.0883024619, 0.2817188376, 0.6299787005],
];
const OKLAB: Matrix = [
    [0.2104542553, 0.7936177850, -0.0040720468],
    [1.9779984951, -2.4285922050, 0.4505937099],
    [0.0259040371, 0.7827717662, -0.8086757660],
];

/// Convert linear sRGB to OKLab.
pub(crate) fn oklab(linear_rgb: [f64; 3]) -> [f64; 3] {
    multiply(&OKLAB, multiply(&LMS, linear_rgb).map(f64::cbrt))
}

/// Decode display-encoded sRGB and convert it to OKLab.
pub(crate) fn srgb_to_oklab(encoded: [f64; 3]) -> [f64; 3] {
    oklab(encoded.map(srgb_decode))
}

/// Decode 8-bit display-encoded sRGB and convert it to OKLab.
pub(crate) fn srgb8_to_oklab(encoded: [u8; 3]) -> [f64; 3] {
    srgb_to_oklab(encoded.map(|value| f64::from(value) / 255.0))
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
    input_matrix: Matrix,
    reference_matrix: Matrix,
    output_matrix: Matrix,
    working_color_space: WorkingColorSpace,
}

/// Evaluate all three curves through the standard output conversion.
pub(crate) struct PreparedRgb {
    transform: PreparedTransform,
    curves: [PreparedBezier; 3],
}

impl PreparedRgb {
    pub(crate) fn new(
        transform: PreparedTransform,
        [red, green, blue]: [&[[f64; 2]]; 3],
    ) -> Result<Self> {
        Ok(Self {
            transform,
            curves: [
                PreparedBezier::new(red)?,
                PreparedBezier::new(green)?,
                PreparedBezier::new(blue)?,
            ],
        })
    }

    pub(crate) fn linear_srgb(&self, source: [f64; 3]) -> [f64; 3] {
        let working = self.transform.to_working_rgb(source);
        let mapped = std::array::from_fn(|channel| self.curves[channel].evaluate(working[channel]));
        self.transform.from_working_linear_rgb(mapped)
    }

    pub(crate) fn srgb8(&self, source: [f64; 3]) -> [u8; 3] {
        self.linear_srgb(source)
            .map(|value| (srgb_encode(value) * 255.0).round_ties_even() as u8)
    }
}

impl PreparedTransform {
    /// Convert normalized linear source RGB to encoded working coordinates.
    pub fn to_working_rgb(&self, linear_rgb: [f64; 3]) -> [f64; 3] {
        multiply(&self.input_matrix, linear_rgb).map(|component| self.to_working_gray(component))
    }

    /// Decode display-encoded sRGB and convert to standard working coordinates.
    pub fn reference_to_working(&self, reference: [f64; 3]) -> [f64; 3] {
        multiply(&self.reference_matrix, reference.map(srgb_decode))
            .map(|component| self.to_working_gray(component))
    }

    /// Encode a neutral linear intensity in the working space. On the gray
    /// axis a neutral-preserving RGB matrix reduces to the identity.
    pub fn to_working_gray(&self, component: f64) -> f64 {
        self.working_color_space.encode(component.clamp(0.0, 1.0))
    }

    pub fn reference_gray_to_working(&self, reference: f64) -> f64 {
        self.to_working_gray(srgb_decode(reference))
    }

    pub fn from_working_gray(&self, encoded: f64) -> f64 {
        srgb_encode(self.decode_working(encoded))
    }

    pub(crate) fn decode_working(&self, component: f64) -> f64 {
        self.working_color_space.decode(component.clamp(0.0, 1.0))
    }

    pub(crate) fn linear_working_to_srgb(&self, linear: [f64; 3]) -> [f64; 3] {
        multiply(&self.output_matrix, linear).map(|value| value.clamp(0.0, 1.0))
    }

    /// Decode working coordinates and return linear sRGB clipped to display gamut.
    pub fn from_working_linear_rgb(&self, encoded: [f64; 3]) -> [f64; 3] {
        self.linear_working_to_srgb(encoded.map(|component| self.decode_working(component)))
    }

    /// Convert encoded working coordinates to display-encoded sRGB.
    pub fn from_working_rgb(&self, encoded: [f64; 3]) -> [f64; 3] {
        self.from_working_linear_rgb(encoded).map(srgb_encode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKING_SPACES: [WorkingColorSpace; 5] = [
        WorkingColorSpace::ProPhotoRgb,
        WorkingColorSpace::AdobeRgb,
        WorkingColorSpace::DisplayP3,
        WorkingColorSpace::Rec2020,
        WorkingColorSpace::LinearSrgb,
    ];

    #[test]
    fn working_space_round_trips_display_rgb() {
        for space in WORKING_SPACES {
            let color = ColorTransform::new(space);
            assert_eq!(color.effective_input_matrix(), space.base_matrix());
            let transform = color.prepare().unwrap();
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
    fn matches_other_working_space_reference_values() {
        // Expected values calculated by composing the reference color-space
        // matrices in XYZ and encoding with each standard's transfer curve.
        for (space, expected) in [
            (
                WorkingColorSpace::AdobeRgb,
                [0.33759178113263977, 0.1726241253180953, 0.12031810285196073],
            ),
            (
                WorkingColorSpace::DisplayP3,
                [0.3532435950614832, 0.16912267845277948, 0.11070344143051244],
            ),
            (
                WorkingColorSpace::Rec2020,
                [0.2585852710964454, 0.11961090047474252, 0.05344024234350775],
            ),
            (WorkingColorSpace::LinearSrgb, [0.12, 0.021, 0.009]),
        ] {
            let transform = ColorTransform::new(space).prepare().unwrap();
            let result = transform.to_working_rgb([0.12, 0.021, 0.009]);
            for (actual, expected) in result.into_iter().zip(expected) {
                assert!((actual - expected).abs() < 1e-12, "{space:?}");
            }
        }
    }

    #[test]
    fn working_transfer_curves_round_trip_gray_values() {
        for space in WORKING_SPACES {
            for linear in [
                0.0,
                0.001,
                1.0 / 512.0,
                0.0031308,
                0.018053968510807,
                0.3,
                1.0,
            ] {
                let restored = space.decode(space.encode(linear));
                assert!((restored - linear).abs() < 1e-8, "{space:?}");
            }
        }
    }

    #[test]
    fn oklab_matches_reference_values_for_linear_srgb() {
        for (linear, expected) in [
            ([0.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
            (
                [1.0, 1.0, 1.0],
                [
                    0.9999999934735461,
                    8.095285553011422e-11,
                    3.727390762708893e-08,
                ],
            ),
            (
                [0.12, 0.021, 0.009],
                [
                    0.3547526956055687,
                    0.07074954289773566,
                    0.052223900935985695,
                ],
            ),
            (
                [0.9, 0.03, 0.1],
                [0.6323343006501498, 0.21756524916200515, 0.06229291669443272],
            ),
        ] {
            for (actual, expected) in oklab(linear).into_iter().zip(expected) {
                assert!((actual - expected).abs() < 1e-12, "{linear:?}");
            }
        }
    }

    #[test]
    fn display_encoded_oklab_reuses_srgb_decoding() {
        let encoded = [0.2, 0.6, 0.9];
        assert_eq!(srgb_to_oklab(encoded), oklab(encoded.map(srgb_decode)));
        let eight_bit = [51, 153, 230];
        assert_eq!(
            srgb8_to_oklab(eight_bit),
            srgb_to_oklab(eight_bit.map(|value| f64::from(value) / 255.0))
        );
    }

    #[test]
    fn input_adjustment_changes_color_with_identity_curves() {
        let mut color = ColorTransform::prophoto();
        color.input_adjustment_matrix = [[0.9, 0.1, 0.0], [0.0, 0.8, 0.2], [0.05, 0.0, 0.95]];
        let transform = color.prepare().unwrap();
        let rgb = [0.12, 0.021, 0.009];
        let working = transform.to_working_rgb(rgb);
        for (actual, expected) in working.into_iter().zip([
            0.22382090718146244,
            0.13382473823109614,
            0.09790541994627382,
        ]) {
            assert!((actual - expected).abs() < 1e-12);
        }
        // Identity curves leave the input adjustment in effect. The output
        // conversion uses the inverse of the standard ProPhoto matrix.
        let adjusted = transform.from_working_linear_rgb(working);
        for (actual, expected) in adjusted.into_iter().zip([
            0.11332051169745329,
            0.017473994612259295,
            0.01304281111012637,
        ]) {
            assert!((actual - expected).abs() < 1e-12);
        }
        assert_ne!(adjusted, rgb);
        for channel in transform.to_working_rgb([0.4; 3]) {
            assert!((channel - transform.to_working_gray(0.4)).abs() < 1e-12);
        }
    }

    #[test]
    fn input_adjustment_preserves_reference_and_output_color_space() {
        let reference = [0.6, 0.2, 0.3];
        let linear = reference.map(srgb_decode);
        for space in WORKING_SPACES {
            let mut color = ColorTransform::new(space);
            let standard = color.prepare().unwrap();
            color.input_adjustment_matrix = [[0.9, 0.1, 0.0], [0.0, 0.8, 0.2], [0.05, 0.0, 0.95]];
            let adjusted = color.prepare().unwrap();
            let working_reference = adjusted.reference_to_working(reference);
            assert_eq!(working_reference, standard.reference_to_working(reference));
            assert_ne!(adjusted.to_working_rgb(linear), working_reference);
            let restored = adjusted.from_working_rgb(working_reference);
            assert_eq!(restored, standard.from_working_rgb(working_reference));
            for (actual, expected) in restored.into_iter().zip(reference) {
                assert!((actual - expected).abs() < 1e-12, "{space:?}");
            }
        }
    }

    #[test]
    fn rejects_invalid_input_adjustment_matrices() {
        let mut color = ColorTransform::prophoto();
        color.input_adjustment_matrix[1] = color.input_adjustment_matrix[0];
        assert!(color.prepare().is_err());
        let mut color = ColorTransform::prophoto();
        color.input_adjustment_matrix[0][0] = 0.9;
        assert!(color.prepare().is_err());
        let mut color = ColorTransform::prophoto();
        color.input_adjustment_matrix[0][1] = f64::NAN;
        assert!(color.prepare().is_err());
    }

    #[test]
    fn named_transform_schema_requires_an_input_adjustment_matrix() {
        let json = serde_json::json!({"working_color_space": "display_p3", "input_adjustment_matrix": IDENTITY_MATRIX});
        let color: ColorTransform = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(color, ColorTransform::new(WorkingColorSpace::DisplayP3));
        assert_eq!(serde_json::to_value(color).unwrap(), json);
        for invalid in [
            serde_json::json!({"working_color_space": "display_p3"}),
            serde_json::json!({"working_color_space": "unknown", "input_adjustment_matrix": IDENTITY_MATRIX}),
            serde_json::json!({"working_color_space": "display_p3", "adjustment_matrix": IDENTITY_MATRIX}),
            serde_json::json!({"working_color_space": "display_p3", "input_adjustment_matrix": IDENTITY_MATRIX, "adjustment_matrix": IDENTITY_MATRIX}),
            serde_json::json!({"matrix": IDENTITY_MATRIX, "gamma": 1.8, "linear_threshold": 1.0 / 512.0, "linear_scale": 16.0}),
        ] {
            assert!(serde_json::from_value::<ColorTransform>(invalid).is_err());
        }
    }
}

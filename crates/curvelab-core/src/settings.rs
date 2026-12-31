//! Geometry, retouch operations, color transform and editable RGB curves.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{bezier::PreparedBezier, color::ColorTransform, geometry::validate_geometry};

pub const SETTINGS_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CurveInterpolation {
    PchipBezier,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayColorSpace {
    Srgb,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum CurveSet {
    Rgb {
        interpolation: CurveInterpolation,
        red: Vec<[f64; 2]>,
        green: Vec<[f64; 2]>,
        blue: Vec<[f64; 2]>,
    },
    Monochrome {
        interpolation: CurveInterpolation,
        gray: Vec<[f64; 2]>,
    },
}

impl CurveSet {
    pub fn rgb(red: Vec<[f64; 2]>, green: Vec<[f64; 2]>, blue: Vec<[f64; 2]>) -> Self {
        Self::Rgb {
            interpolation: CurveInterpolation::PchipBezier,
            red,
            green,
            blue,
        }
    }

    pub fn monochrome(gray: Vec<[f64; 2]>) -> Self {
        Self::Monochrome {
            interpolation: CurveInterpolation::PchipBezier,
            gray,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetouchMode {
    Clone,
    Heal,
}

/// Destination geometry in the uncropped, stored scanner pixel space.
/// Radii are measured relative to the longest scanner image edge.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "shape", rename_all = "snake_case", deny_unknown_fields)]
pub enum RetouchMask {
    Ellipse {
        destination: [f64; 2],
        radius: [f64; 2],
    },
    Brush {
        /// Raw image positions of the brush dabs, in drawing order.
        dabs: Vec<[f64; 2]>,
        radius: f64,
    },
}

/// A donor-guided retouch spot applied before crop and tone curves.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetouchSpot {
    /// Normalized source position corresponding to the ellipse center or first brush dab.
    pub source: [f64; 2],
    pub mask: RetouchMask,
    /// Fraction of each radius occupied by the feathered edge.
    pub feather: f64,
    /// Maximum opacity of the retouched pixels.
    pub opacity: f64,
}

/// Encoding of a stored patch's normalized RGB values.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchTransferFunction {
    Linear,
    Srgb,
}

/// The mask used when blending a saved replacement image.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PatchMask {
    /// An alpha image already stored in the DNG BigTable.
    Embedded { digest: String },
    /// The original Remove tool selection in uncropped scanner coordinates.
    /// Edge feathering is already part of the stored replacement pixels.
    Geometry { geometry: RetouchMask },
}

/// References to an existing DNG BigTable replacement image and its mask.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPatch {
    pub patch_digest: String,
    pub mask: PatchMask,
    /// Left, top, right, bottom in uncropped scanner pixel coordinates.
    /// Right and bottom are exclusive.
    pub target: [u32; 4],
    /// Linear scanner RGB range [minimum, maximum] for each decoded channel.
    pub linear_rgb_ranges: [[f64; 2]; 3],
    pub transfer_function: PatchTransferFunction,
    pub opacity: f64,
}

fn validate_digest(digest: &str) -> Result<()> {
    ensure!(
        digest.len() == 32 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Patch digests must contain 32 hexadecimal characters"
    );
    Ok(())
}

impl SavedPatch {
    pub fn validate(&self) -> Result<()> {
        validate_digest(&self.patch_digest)?;
        match &self.mask {
            PatchMask::Embedded { digest } => validate_digest(digest)?,
            PatchMask::Geometry { geometry } => geometry.validate()?,
        }
        let [left, top, right, bottom] = self.target;
        ensure!(left < right && top < bottom, "Invalid patch target bounds");
        for [low, high] in self.linear_rgb_ranges {
            ensure!(
                low.is_finite() && high.is_finite() && low <= high,
                "Invalid patch channel range"
            );
        }
        ensure!(
            (0.0..=1.0).contains(&self.opacity),
            "Patch opacity must be finite and between 0 and 1"
        );
        Ok(())
    }
}

/// Operations share one list because overlapping edits depend on their order.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum RetouchOperation {
    Clone(RetouchSpot),
    Heal(RetouchSpot),
    Patch(SavedPatch),
}

impl RetouchOperation {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Clone(spot) | Self::Heal(spot) => spot.validate(),
            Self::Patch(patch) => patch.validate(),
        }
    }
}

fn normalized_coordinate(position: [f64; 2]) -> bool {
    position
        .iter()
        .all(|coordinate| (0.0..=1.0).contains(coordinate))
}

fn normalized_radius(radius: f64) -> bool {
    radius > 0.0 && radius <= 1.0
}

impl RetouchMask {
    fn validate(&self) -> Result<()> {
        match self {
            RetouchMask::Ellipse {
                destination,
                radius,
            } => {
                ensure!(
                    normalized_coordinate(*destination),
                    "Retouch destination coordinates must be finite and between 0 and 1"
                );
                ensure!(
                    radius.iter().copied().all(normalized_radius),
                    "Retouch radii must be finite, positive and at most 1"
                );
            }
            RetouchMask::Brush { dabs, radius } => {
                ensure!(
                    !dabs.is_empty(),
                    "Retouch brush must contain at least one dab"
                );
                ensure!(
                    dabs.iter().copied().all(normalized_coordinate),
                    "Retouch dab coordinates must be finite and between 0 and 1"
                );
                ensure!(
                    normalized_radius(*radius),
                    "Retouch brush radius must be finite, positive and at most 1"
                );
            }
        }
        Ok(())
    }
}

impl RetouchSpot {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            normalized_coordinate(self.source),
            "Retouch source coordinates must be finite and between 0 and 1"
        );
        self.mask.validate()?;
        ensure!(
            (0.0..=1.0).contains(&self.feather),
            "Retouch feather must be finite and between 0 and 1"
        );
        ensure!(
            (0.0..=1.0).contains(&self.opacity),
            "Retouch opacity must be finite and between 0 and 1"
        );
        Ok(())
    }
}

/// A spatial exposure adjustment in the uncropped scanner pixel space.
/// Coordinates are relative to the image width and height and may extend
/// beyond the canvas.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "shape", rename_all = "snake_case", deny_unknown_fields)]
pub enum GradientMask {
    Linear {
        /// Points on the zero- and full-strength lines, respectively.
        zero: [f64; 2],
        full: [f64; 2],
    },
    Radial {
        /// Unrotated ellipse bounds: left, top, right, bottom.
        bounds: [f64; 4],
        /// Ellipse rotation in degrees.
        rotation: f64,
        /// Fraction of the radius occupied by the transition.
        feather: f64,
        /// Whether the adjustment affects the interior of the ellipse.
        inside: bool,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Gradient {
    pub mask: GradientMask,
    pub exposure_stops: f64,
}

impl Gradient {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.exposure_stops.is_finite() && self.exposure_stops.exp2().is_finite(),
            "Invalid gradient exposure"
        );
        match &self.mask {
            GradientMask::Linear { zero, full } => {
                let dx = full[0] - zero[0];
                let dy = full[1] - zero[1];
                let length = dx.hypot(dy);
                ensure!(
                    length.is_finite() && length > 0.0,
                    "Linear gradient endpoints must be finite and distinct"
                );
            }
            GradientMask::Radial {
                bounds,
                rotation,
                feather,
                ..
            } => {
                let [left, top, right, bottom] = *bounds;
                let width = right - left;
                let height = bottom - top;
                ensure!(
                    width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0,
                    "Invalid radial gradient bounds"
                );
                ensure!(rotation.is_finite(), "Invalid radial gradient rotation");
                ensure!(
                    (0.0..=1.0).contains(feather),
                    "Invalid radial gradient feather"
                );
            }
        }
        Ok(())
    }
}

/// Global color adjustments independent of crop and spatial edits.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ColorSettings {
    pub display_color_space: DisplayColorSpace,
    pub transform: ColorTransform,
    pub curves: CurveSet,
}

impl ColorSettings {
    fn validate(&self) -> Result<()> {
        self.transform.prepare()?;
        match &self.curves {
            CurveSet::Rgb {
                interpolation: CurveInterpolation::PchipBezier,
                red,
                green,
                blue,
            } => {
                for (name, points) in [("red", red), ("green", green), ("blue", blue)] {
                    PreparedBezier::new(points).with_context(|| format!("Invalid {name} curve"))?;
                }
            }
            CurveSet::Monochrome {
                interpolation: CurveInterpolation::PchipBezier,
                gray,
            } => {
                PreparedBezier::new(gray).context("Invalid gray curve")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeometrySettings {
    pub rotation: f64,
    pub crop: [f64; 4],
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub version: u32,
    pub geometry: GeometrySettings,
    pub color: ColorSettings,
    pub retouches: Vec<RetouchOperation>,
    pub gradients: Vec<Gradient>,
}

impl Settings {
    pub fn new(
        rotation: f64,
        crop: [f64; 4],
        color_transform: ColorTransform,
        curves: CurveSet,
    ) -> Self {
        Self {
            version: SETTINGS_VERSION,
            geometry: GeometrySettings { rotation, crop },
            color: ColorSettings {
                display_color_space: DisplayColorSpace::Srgb,
                transform: color_transform,
                curves,
            },
            retouches: Vec::new(),
            gradients: Vec::new(),
        }
    }

    pub(crate) fn validate_format(&self) -> Result<()> {
        ensure!(
            self.version == SETTINGS_VERSION,
            "Unsupported settings version {}; expected {SETTINGS_VERSION}",
            self.version
        );
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_format()?;
        validate_geometry(self.geometry.rotation, self.geometry.crop)?;
        self.color.validate()?;
        for (index, operation) in self.retouches.iter().enumerate() {
            operation
                .validate()
                .with_context(|| format!("Invalid retouch operation {}", index + 1))?;
        }
        for (index, gradient) in self.gradients.iter().enumerate() {
            gradient
                .validate()
                .with_context(|| format!("Invalid gradient {}", index + 1))?;
        }
        Ok(())
    }

    /// Parse and validate the JSON representation of embedded settings.
    pub fn from_json(text: &str) -> Result<Self> {
        let settings: Self =
            serde_json::from_str(text).context("Invalid CurveLab settings JSON")?;
        settings.validate()?;
        Ok(settings)
    }

    /// Serialize settings with one compact coordinate pair per line.
    pub fn to_json(&self) -> Result<String> {
        self.validate()?;
        Ok(compact_coordinate_arrays(&serde_json::to_string_pretty(
            self,
        )?))
    }
}

/// Keep individual anchors and matrix rows on one line. The serialized
/// settings consist of fixed field names, enum strings, numbers and numeric arrays.
fn compact_coordinate_arrays(mut remaining: &str) -> String {
    let mut result = String::with_capacity(remaining.len());
    while let Some(open) = remaining.find('[') {
        result.push_str(&remaining[..=open]);
        remaining = &remaining[open + 1..];
        if let Some(close) = remaining.find(']') {
            let contents = &remaining[..close];
            if !contents.contains('[') {
                result.push_str(&contents.split_whitespace().collect::<Vec<_>>().join(" "));
                result.push(']');
                remaining = &remaining[close + 1..];
            }
        }
    }
    result.push_str(remaining);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_settings() -> Settings {
        let points = vec![[0.0, 0.0], [1.0, 1.0]];
        Settings::new(
            0.0,
            [0.0, 0.0, 1.0, 1.0],
            ColorTransform::prophoto(),
            CurveSet::rgb(points.clone(), points.clone(), points),
        )
    }

    fn clone_spot() -> RetouchSpot {
        RetouchSpot {
            source: [0.12345678901234567, 1.0],
            mask: RetouchMask::Ellipse {
                destination: [0.0, 0.75],
                radius: [0.020158, 0.030375],
            },
            feather: 0.25,
            opacity: 1.0,
        }
    }

    fn brush_heal() -> RetouchSpot {
        RetouchSpot {
            source: [0.2, 0.3],
            mask: RetouchMask::Brush {
                dabs: vec![[0.4, 0.5], [0.41, 0.51]],
                radius: 0.02,
            },
            feather: 0.3,
            opacity: 0.8,
        }
    }

    fn generated_patch() -> SavedPatch {
        SavedPatch {
            patch_digest: "BD49DCE7621F13CA0F983E5CCE5716C7".to_owned(),
            mask: PatchMask::Embedded {
                digest: "0F79552DC0A33B31E7DCDFA99A0153C8".to_owned(),
            },
            target: [40, 43, 1360, 1684],
            linear_rgb_ranges: [
                [0.028946364, 0.313939124],
                [0.008789197, 0.115907528],
                [0.004791333, 0.053604946],
            ],
            transfer_function: PatchTransferFunction::Srgb,
            opacity: 1.0,
        }
    }

    fn remove_patch() -> SavedPatch {
        SavedPatch {
            mask: PatchMask::Geometry {
                geometry: brush_heal().mask,
            },
            ..generated_patch()
        }
    }

    #[test]
    fn round_trip_preserves_full_precision_coordinates() {
        let mut settings = identity_settings();
        let CurveSet::Rgb { red, .. } = &mut settings.color.curves else {
            unreachable!()
        };
        red.insert(1, [0.12345678901234567, 0.9876543210987654]);
        let json = settings.to_json().unwrap();
        assert!(
            json.lines()
                .any(|line| line.trim_start().starts_with("[0.1234567890")
                    && line.contains(", 0.9876543210")
                    && line.ends_with("],"))
        );
        let decoded = Settings::from_json(&json).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value.as_object().unwrap().len(), 5);
        assert_eq!(value["color"].as_object().unwrap().len(), 3);
        assert_eq!(value["color"]["display_color_space"], "srgb");
        assert_eq!(value["color"]["curves"]["mode"], "rgb");
        assert_eq!(value["color"]["curves"]["interpolation"], "pchip_bezier");
        assert_eq!(value["color"]["curves"].as_object().unwrap().len(), 5);
        assert_eq!(value["retouches"], serde_json::json!([]));
        assert_eq!(value["gradients"], serde_json::json!([]));
        assert_eq!(decoded, settings);
    }

    #[test]
    fn ordered_retouches_round_trip_with_compact_coordinates() {
        let mut settings = identity_settings();
        settings.retouches = vec![
            RetouchOperation::Heal(brush_heal()),
            RetouchOperation::Patch(generated_patch()),
            RetouchOperation::Clone(clone_spot()),
            RetouchOperation::Heal(brush_heal()),
            RetouchOperation::Patch(remove_patch()),
        ];
        let json = settings.to_json().unwrap();
        assert!(json.contains("\"destination\": [0.0, 0.75]"));
        assert!(json.contains("\"radius\": [0.020158, 0.030375]"));
        assert!(json.contains("[0.41, 0.51]"));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["retouches"][0]["mode"], "heal");
        assert_eq!(value["retouches"][0]["mask"]["shape"], "brush");
        assert_eq!(value["retouches"][1]["mode"], "patch");
        assert_eq!(value["retouches"][1]["mask"]["kind"], "embedded");
        assert_eq!(
            value["retouches"][1]["target"],
            serde_json::json!([40, 43, 1360, 1684])
        );
        assert_eq!(value["retouches"][2]["mode"], "clone");
        assert_eq!(value["retouches"][2]["mask"]["shape"], "ellipse");
        assert_eq!(value["retouches"][3]["mode"], "heal");
        assert_eq!(value["retouches"][4]["mode"], "patch");
        assert_eq!(value["retouches"][4]["mask"]["kind"], "geometry");
        assert_eq!(value["retouches"][4]["mask"]["geometry"]["shape"], "brush");
        assert_eq!(Settings::from_json(&json).unwrap(), settings);
    }

    #[test]
    fn rejects_invalid_retouch_values() {
        let valid = clone_spot();
        valid.validate().unwrap();
        for spot in [
            RetouchSpot {
                source: [-0.01, 0.5],
                ..valid.clone()
            },
            RetouchSpot {
                mask: RetouchMask::Ellipse {
                    destination: [0.5, 1.01],
                    radius: [0.1; 2],
                },
                ..valid.clone()
            },
            RetouchSpot {
                mask: RetouchMask::Ellipse {
                    destination: [0.5; 2],
                    radius: [0.0, 0.1],
                },
                ..valid.clone()
            },
            RetouchSpot {
                mask: RetouchMask::Ellipse {
                    destination: [0.5; 2],
                    radius: [0.1, 1.01],
                },
                ..valid.clone()
            },
            RetouchSpot {
                feather: f64::NAN,
                ..valid.clone()
            },
            RetouchSpot {
                opacity: f64::INFINITY,
                ..valid.clone()
            },
            RetouchSpot {
                mask: RetouchMask::Brush {
                    dabs: Vec::new(),
                    radius: 0.02,
                },
                ..brush_heal()
            },
            RetouchSpot {
                mask: RetouchMask::Brush {
                    dabs: vec![[0.4, f64::NAN]],
                    radius: 0.02,
                },
                ..brush_heal()
            },
            RetouchSpot {
                mask: RetouchMask::Brush {
                    dabs: vec![[0.4, 0.5]],
                    radius: 0.0,
                },
                ..brush_heal()
            },
        ] {
            let mut settings = identity_settings();
            settings.retouches = vec![RetouchOperation::Clone(spot.clone())];
            assert!(spot.validate().is_err());
            assert!(settings.validate().is_err());
            assert!(settings.to_json().is_err());
        }
    }

    #[test]
    fn retouches_require_every_field_and_reject_unknown_fields() {
        let mut settings = identity_settings();
        settings
            .retouches
            .push(RetouchOperation::Clone(clone_spot()));
        let value = serde_json::to_value(settings).unwrap();
        for field in ["mode", "source", "mask", "feather", "opacity"] {
            let mut incomplete = value.clone();
            incomplete["retouches"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(Settings::from_json(&incomplete.to_string()).is_err());
        }
        for field in ["shape", "destination", "radius"] {
            let mut incomplete = value.clone();
            incomplete["retouches"][0]["mask"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(Settings::from_json(&incomplete.to_string()).is_err());
        }
        let mut unknown = value.clone();
        unknown["retouches"][0]["transform"] = serde_json::json!("unsupported");
        assert!(Settings::from_json(&unknown.to_string()).is_err());
        let mut unknown = value.clone();
        unknown["retouches"][0]["mask"]["transform"] = serde_json::json!("unsupported");
        assert!(Settings::from_json(&unknown.to_string()).is_err());
    }

    #[test]
    fn saved_patch_requires_valid_references_and_parameters() {
        let valid = generated_patch();
        valid.validate().unwrap();
        remove_patch().validate().unwrap();
        for invalid in [
            SavedPatch {
                patch_digest: "invalid".to_owned(),
                ..valid.clone()
            },
            SavedPatch {
                mask: PatchMask::Embedded {
                    digest: "G".repeat(32),
                },
                ..valid.clone()
            },
            SavedPatch {
                mask: PatchMask::Geometry {
                    geometry: RetouchMask::Brush {
                        dabs: Vec::new(),
                        radius: 0.02,
                    },
                },
                ..valid.clone()
            },
            SavedPatch {
                target: [0, 0, 0, 3],
                ..valid.clone()
            },
            SavedPatch {
                linear_rgb_ranges: [[1.0, 0.0]; 3],
                ..valid.clone()
            },
            SavedPatch {
                linear_rgb_ranges: [[0.0, f64::NAN]; 3],
                ..valid.clone()
            },
            SavedPatch {
                opacity: 1.1,
                ..valid.clone()
            },
        ] {
            assert!(invalid.validate().is_err());
        }
        let value = serde_json::to_value(RetouchOperation::Patch(valid)).unwrap();
        assert_eq!(value["transfer_function"], "srgb");
        for (current, previous) in [
            ("transfer_function", "gamma"),
            ("linear_rgb_ranges", "remap"),
        ] {
            let mut legacy = value.clone();
            let field = legacy.as_object_mut().unwrap().remove(current).unwrap();
            legacy[previous] = field;
            assert!(serde_json::from_value::<RetouchOperation>(legacy).is_err());
        }
        for field in [
            "patch_digest",
            "mask",
            "target",
            "linear_rgb_ranges",
            "transfer_function",
            "opacity",
        ] {
            let mut incomplete = value.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<RetouchOperation>(incomplete).is_err());
        }
        let mut unknown = value;
        unknown["source"] = serde_json::json!([0.0, 0.0]);
        assert!(serde_json::from_value::<RetouchOperation>(unknown).is_err());
        let mut old = serde_json::to_value(RetouchOperation::Patch(generated_patch())).unwrap();
        old["mode"] = serde_json::json!("generated");
        assert!(serde_json::from_value::<RetouchOperation>(old).is_err());
    }

    #[test]
    fn rejects_legacy_or_incomplete_settings() {
        let settings = serde_json::to_value(identity_settings()).unwrap();
        let mut unknown = settings.clone();
        unknown["interpolation"] = serde_json::json!("linear");
        assert!(Settings::from_json(&unknown.to_string()).is_err());
        for field in ["version", "geometry", "color", "retouches", "gradients"] {
            let mut incomplete = settings.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(Settings::from_json(&incomplete.to_string()).is_err());
        }
        for field in ["rotation", "crop"] {
            let mut incomplete = settings.clone();
            incomplete["geometry"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(Settings::from_json(&incomplete.to_string()).is_err());
        }
        let mut unknown = settings.clone();
        unknown["geometry"]["scale"] = serde_json::json!(1.0);
        assert!(Settings::from_json(&unknown.to_string()).is_err());
        let mut flat = settings.clone();
        let geometry = flat.as_object_mut().unwrap().remove("geometry").unwrap();
        flat["rotation"] = geometry["rotation"].clone();
        flat["crop"] = geometry["crop"].clone();
        assert!(Settings::from_json(&flat.to_string()).is_err());
        let mut legacy = settings.clone();
        legacy["color"]["color_transform"] = legacy["color"]
            .as_object_mut()
            .unwrap()
            .remove("transform")
            .unwrap();
        assert!(Settings::from_json(&legacy.to_string()).is_err());
        for field in ["display_color_space", "transform", "curves"] {
            let mut incomplete = settings.clone();
            incomplete["color"].as_object_mut().unwrap().remove(field);
            assert!(Settings::from_json(&incomplete.to_string()).is_err());
        }
        let mut unknown = settings;
        unknown["color"]["interpolation"] = serde_json::json!("linear");
        assert!(Settings::from_json(&unknown.to_string()).is_err());
    }

    #[test]
    fn rejects_flat_or_duplicated_color_settings() {
        let grouped = serde_json::to_value(identity_settings()).unwrap();
        let mut flat = grouped.clone();
        let color = flat.as_object_mut().unwrap().remove("color").unwrap();
        for (field, value) in color.as_object().unwrap() {
            flat[field] = value.clone();

            let mut duplicated = grouped.clone();
            duplicated[field] = value.clone();
            assert!(Settings::from_json(&duplicated.to_string()).is_err());
        }
        assert!(Settings::from_json(&flat.to_string()).is_err());
    }

    #[test]
    fn curve_interpolation_is_required_inside_curves_for_both_modes() {
        let mut settings = identity_settings();
        let rgb = serde_json::to_value(&settings).unwrap();
        settings.color.curves = CurveSet::monochrome(vec![[0.0, 1.0], [1.0, 0.0]]);
        let monochrome = serde_json::to_value(&settings).unwrap();

        for value in [rgb, monochrome] {
            let mut missing = value.clone();
            let interpolation = missing["color"]["curves"]
                .as_object_mut()
                .unwrap()
                .remove("interpolation")
                .unwrap();
            assert!(Settings::from_json(&missing.to_string()).is_err());

            let mut previous_layout = missing;
            previous_layout["color"]["curve_interpolation"] = interpolation.clone();
            assert!(Settings::from_json(&previous_layout.to_string()).is_err());

            let mut duplicated = value.clone();
            duplicated["color"]["curve_interpolation"] = interpolation;
            assert!(Settings::from_json(&duplicated.to_string()).is_err());

            let mut unknown = value;
            unknown["color"]["curves"]["interpolation"] = serde_json::json!("linear");
            assert!(Settings::from_json(&unknown.to_string()).is_err());
        }
    }

    #[test]
    fn gradients_round_trip_with_off_canvas_coordinates() {
        let mut settings = identity_settings();
        settings.gradients = vec![
            Gradient {
                mask: GradientMask::Radial {
                    bounds: [0.754019, 0.707479, 0.975715, 1.07545],
                    rotation: 0.0,
                    feather: 0.5,
                    inside: true,
                },
                exposure_stops: 0.28,
            },
            Gradient {
                mask: GradientMask::Linear {
                    zero: [0.344717, 0.540372],
                    full: [-0.077359, 0.537388],
                },
                exposure_stops: 0.13,
            },
        ];
        let json = settings.to_json().unwrap();
        assert!(json.contains("\"full\": [-0.077359, 0.537388]"));
        assert_eq!(Settings::from_json(&json).unwrap(), settings);
        let value = serde_json::to_value(&settings).unwrap();
        assert_eq!(value["gradients"][0]["mask"]["shape"], "radial");
        assert_eq!(value["gradients"][1]["mask"]["shape"], "linear");
        for field in ["mask", "exposure_stops"] {
            let mut incomplete = value.clone();
            incomplete["gradients"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(Settings::from_json(&incomplete.to_string()).is_err());
        }
        let mut unknown = value;
        unknown["gradients"][0]["mask"]["extra"] = serde_json::json!(true);
        assert!(Settings::from_json(&unknown.to_string()).is_err());
    }

    #[test]
    fn rejects_invalid_gradient_geometry_and_exposure() {
        let valid = Gradient {
            mask: GradientMask::Radial {
                bounds: [0.1, 0.2, 0.8, 0.9],
                rotation: 45.0,
                feather: 0.5,
                inside: true,
            },
            exposure_stops: -0.5,
        };
        valid.validate().unwrap();
        for invalid in [
            Gradient {
                exposure_stops: f64::NAN,
                ..valid.clone()
            },
            Gradient {
                exposure_stops: 1024.0,
                ..valid.clone()
            },
            Gradient {
                mask: GradientMask::Linear {
                    zero: [0.1; 2],
                    full: [0.1; 2],
                },
                ..valid.clone()
            },
            Gradient {
                mask: GradientMask::Linear {
                    zero: [f64::INFINITY, 0.3],
                    full: [0.2, 0.3],
                },
                ..valid.clone()
            },
            Gradient {
                mask: GradientMask::Radial {
                    bounds: [0.0, 0.0, 0.0, 0.8],
                    rotation: 0.0,
                    feather: 0.5,
                    inside: true,
                },
                ..valid.clone()
            },
            Gradient {
                mask: GradientMask::Radial {
                    bounds: [0.0, 0.0, 0.8, 0.8],
                    rotation: 0.0,
                    feather: 1.1,
                    inside: true,
                },
                ..valid.clone()
            },
        ] {
            assert!(invalid.validate().is_err());
        }
    }

    #[test]
    fn monochrome_settings_store_one_curve_and_reject_mixed_modes() {
        let mut settings = identity_settings();
        settings.color.curves = CurveSet::monochrome(vec![[0.0, 1.0], [1.0, 0.0]]);
        let json = settings.to_json().unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["color"]["curves"]["mode"], "monochrome");
        assert_eq!(value["color"]["curves"]["interpolation"], "pchip_bezier");
        assert_eq!(value["color"]["curves"].as_object().unwrap().len(), 3);
        assert_eq!(Settings::from_json(&json).unwrap(), settings);
        value["color"]["curves"]["red"] = serde_json::json!([[0.0, 0.0], [1.0, 1.0]]);
        assert!(Settings::from_json(&value.to_string()).is_err());

        settings.color.transform.input_adjustment_matrix[0][0] += 0.1;
        assert!(settings.to_json().is_err());
    }

    #[test]
    fn named_working_space_and_input_adjustment_are_required() {
        use crate::color::WorkingColorSpace;

        let mut settings = identity_settings();
        settings.color.transform = ColorTransform::new(WorkingColorSpace::DisplayP3);
        settings.color.transform.input_adjustment_matrix =
            [[0.98, 0.02, 0.0], [0.01, 0.99, 0.0], [0.0, 0.0, 1.0]];
        let json = settings.to_json().unwrap();
        assert_eq!(Settings::from_json(&json).unwrap(), settings);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["color"]["transform"]["working_color_space"],
            "display_p3"
        );
        assert_eq!(
            value["color"]["transform"]["input_adjustment_matrix"],
            serde_json::json!(settings.color.transform.input_adjustment_matrix)
        );
        assert_eq!(value["color"]["transform"].as_object().unwrap().len(), 2);

        let mut missing = value.clone();
        missing["color"]["transform"]
            .as_object_mut()
            .unwrap()
            .remove("input_adjustment_matrix");
        assert!(Settings::from_json(&missing.to_string()).is_err());

        let mut previous_adjustment = missing;
        previous_adjustment["color"]["transform"]["adjustment_matrix"] =
            serde_json::json!(settings.color.transform.input_adjustment_matrix);
        assert!(Settings::from_json(&previous_adjustment.to_string()).is_err());

        let mut mixed_adjustments = value.clone();
        mixed_adjustments["color"]["transform"]["adjustment_matrix"] =
            serde_json::json!(settings.color.transform.input_adjustment_matrix);
        assert!(Settings::from_json(&mixed_adjustments.to_string()).is_err());

        let mut unknown = value.clone();
        unknown["color"]["transform"]["working_color_space"] = serde_json::json!("custom");
        assert!(Settings::from_json(&unknown.to_string()).is_err());

        let mut legacy = value;
        legacy["color"]["transform"] = serde_json::json!({
            "matrix": [[1, 0, 0], [0, 1, 0], [0, 0, 1]],
            "transfer_function": 1.8,
            "linear_threshold": 0.001953125,
            "linear_scale": 16.0
        });
        assert!(Settings::from_json(&legacy.to_string()).is_err());
    }

    #[test]
    fn rejects_flat_rgb_format() {
        let mut value = serde_json::to_value(identity_settings()).unwrap();
        let curves = value["color"]
            .as_object_mut()
            .unwrap()
            .remove("curves")
            .unwrap();
        for channel in ["red", "green", "blue"] {
            value["color"][channel] = curves[channel].clone();
        }
        assert!(Settings::from_json(&value.to_string()).is_err());
    }

    #[test]
    fn rejects_unsupported_format_choices() {
        let settings = identity_settings();
        let mut version = settings.clone();
        version.version = 2;
        assert!(version.to_json().is_err());
        assert!(Settings::from_json(&serde_json::to_string(&version).unwrap()).is_err());
        let mut unknown = serde_json::to_value(settings).unwrap();
        unknown["color"]["display_color_space"] = serde_json::json!("display_p3");
        assert!(Settings::from_json(&unknown.to_string()).is_err());
    }
}

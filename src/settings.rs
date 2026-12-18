//! Self-contained rotation, crop, color transform and editable RGB curves.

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
        red: Vec<[f64; 2]>,
        green: Vec<[f64; 2]>,
        blue: Vec<[f64; 2]>,
    },
    Monochrome {
        gray: Vec<[f64; 2]>,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub version: u32,
    pub curve_interpolation: CurveInterpolation,
    pub display_color_space: DisplayColorSpace,
    pub rotation: f64,
    pub crop: [f64; 4],
    pub color_transform: ColorTransform,
    pub curves: CurveSet,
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
            curve_interpolation: CurveInterpolation::PchipBezier,
            display_color_space: DisplayColorSpace::Srgb,
            rotation,
            crop,
            color_transform,
            curves,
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
        validate_geometry(self.rotation, self.crop)?;
        self.color_transform.prepare()?;
        match &self.curves {
            CurveSet::Rgb { red, green, blue } => {
                for (name, points) in [("red", red), ("green", green), ("blue", blue)] {
                    PreparedBezier::new(points).with_context(|| format!("Invalid {name} curve"))?;
                }
            }
            CurveSet::Monochrome { gray } => {
                self.color_transform.validate_neutral_axis()?;
                PreparedBezier::new(gray).context("Invalid gray curve")?;
            }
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
            CurveSet::Rgb {
                red: points.clone(),
                green: points.clone(),
                blue: points,
            },
        )
    }

    #[test]
    fn round_trip_preserves_full_precision_coordinates() {
        let mut settings = identity_settings();
        let CurveSet::Rgb { red, .. } = &mut settings.curves else {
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
        assert_eq!(value["curve_interpolation"], "pchip_bezier");
        assert_eq!(value["display_color_space"], "srgb");
        assert_eq!(value["curves"]["mode"], "rgb");
        assert_eq!(decoded, settings);
    }

    #[test]
    fn rejects_legacy_or_incomplete_settings() {
        let settings = serde_json::to_value(identity_settings()).unwrap();
        let mut unknown = settings.clone();
        unknown["interpolation"] = serde_json::json!("linear");
        assert!(Settings::from_json(&unknown.to_string()).is_err());
        for field in [
            "version",
            "curve_interpolation",
            "display_color_space",
            "color_transform",
            "curves",
        ] {
            let mut incomplete = settings.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(Settings::from_json(&incomplete.to_string()).is_err());
        }
    }

    #[test]
    fn monochrome_settings_store_one_curve_and_reject_mixed_modes() {
        let mut settings = identity_settings();
        settings.curves = CurveSet::Monochrome {
            gray: vec![[0.0, 1.0], [1.0, 0.0]],
        };
        let json = settings.to_json().unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["curves"]["mode"], "monochrome");
        assert_eq!(value["curves"].as_object().unwrap().len(), 2);
        assert_eq!(Settings::from_json(&json).unwrap(), settings);
        value["curves"]["red"] = serde_json::json!([[0.0, 0.0], [1.0, 1.0]]);
        assert!(Settings::from_json(&value.to_string()).is_err());

        settings.color_transform.matrix[0][0] += 0.1;
        assert!(settings.to_json().is_err());
    }

    #[test]
    fn rejects_flat_rgb_format() {
        let mut value = serde_json::to_value(identity_settings()).unwrap();
        let curves = value.as_object_mut().unwrap().remove("curves").unwrap();
        for channel in ["red", "green", "blue"] {
            value[channel] = curves[channel].clone();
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
        unknown["curve_interpolation"] = serde_json::json!("linear");
        assert!(Settings::from_json(&unknown.to_string()).is_err());
        unknown["curve_interpolation"] = serde_json::json!("pchip_bezier");
        unknown["display_color_space"] = serde_json::json!("display_p3");
        assert!(Settings::from_json(&unknown.to_string()).is_err());
    }
}

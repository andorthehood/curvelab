//! Self-contained rotation, crop, color transform and editable RGB curves.

use std::{fs, path::Path};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{bezier::PreparedBezier, color::ColorTransform, geometry::validate_geometry};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub rotation: f64,
    pub crop: [f64; 4],
    pub color_transform: ColorTransform,
    pub red: Vec<[f64; 2]>,
    pub green: Vec<[f64; 2]>,
    pub blue: Vec<[f64; 2]>,
}

impl Settings {
    pub fn curves(&self) -> [&[[f64; 2]]; 3] {
        [&self.red, &self.green, &self.blue]
    }

    pub fn validate(&self) -> Result<()> {
        validate_geometry(self.rotation, self.crop)?;
        self.color_transform.prepare()?;
        for (name, points) in ["red", "green", "blue"].into_iter().zip(self.curves()) {
            PreparedBezier::new(points).with_context(|| format!("Invalid {name} curve"))?;
        }
        Ok(())
    }

    pub fn read(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = fs::read_to_string(path)
            .with_context(|| format!("Could not read curve file {}", path.display()))?;
        let settings: Self = serde_json::from_str(&text)
            .with_context(|| format!("Invalid curve file {}", path.display()))?;
        settings.validate()?;
        Ok(settings)
    }

    pub fn write(&self, path: impl AsRef<Path>) -> Result<()> {
        self.validate()?;
        let mut text = compact_coordinate_arrays(&serde_json::to_string_pretty(self)?);
        text.push('\n');
        let path = path.as_ref();
        fs::write(path, text)
            .with_context(|| format!("Could not write curve file {}", path.display()))
    }
}

/// Keep individual anchors and matrix rows on one line. The serialized
/// settings consist of fixed field names, numbers and numeric arrays only.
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
        Settings {
            rotation: 0.0,
            crop: [0.0, 0.0, 1.0, 1.0],
            color_transform: ColorTransform::prophoto(),
            red: points.clone(),
            green: points.clone(),
            blue: points,
        }
    }

    #[test]
    fn round_trip_preserves_full_precision_coordinates() {
        let mut settings = identity_settings();
        settings
            .red
            .insert(1, [0.12345678901234567, 0.9876543210987654]);
        let json = compact_coordinate_arrays(&serde_json::to_string_pretty(&settings).unwrap());
        assert!(
            json.lines()
                .any(|line| line.trim_start().starts_with("[0.1234567890")
                    && line.contains(", 0.9876543210")
                    && line.ends_with("],"))
        );
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        decoded.validate().unwrap();
        assert_eq!(decoded, settings);
    }

    #[test]
    fn rejects_legacy_or_incomplete_settings() {
        let mut value = serde_json::to_value(identity_settings()).unwrap();
        value["interpolation"] = serde_json::json!("linear");
        assert!(serde_json::from_value::<Settings>(value.clone()).is_err());
        let object = value.as_object_mut().unwrap();
        object.remove("interpolation");
        object.remove("color_transform");
        assert!(serde_json::from_value::<Settings>(value).is_err());
    }
}

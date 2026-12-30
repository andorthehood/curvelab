//! Import Lightroom exposure corrections defined by a linear or radial gradient.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use roxmltree::Node;

use crate::{
    embedded::update_settings_from_xmp,
    settings::{Gradient, GradientMask},
};

use super::{
    CRS, document_property, number, property, required, required_number, resource, sequence_items,
    structured_property,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GradientMigration {
    pub imported_linear: usize,
    pub imported_radial: usize,
    pub skipped_other: usize,
    pub updated: bool,
}

/// Import active Lightroom linear and radial exposure gradients in source order.
/// Empty and identical imports leave the existing settings intact.
pub fn migrate_lightroom_gradients(path: &Path, force: bool) -> Result<GradientMigration> {
    let mut result = GradientMigration::default();
    let updated = update_settings_from_xmp(path, |_, rdf, settings| {
        let parsed = parse_gradients(rdf)?;
        for gradient in &parsed.gradients {
            match gradient.mask {
                GradientMask::Linear { .. } => result.imported_linear += 1,
                GradientMask::Radial { .. } => result.imported_radial += 1,
            }
        }
        result.skipped_other = parsed.skipped_other;
        if parsed.gradients.is_empty() || parsed.gradients == settings.gradients {
            return Ok(false);
        }
        ensure!(
            force || settings.gradients.is_empty(),
            "CurveLab settings already contain different gradients; use --force to replace them"
        );
        settings.gradients = parsed.gradients;
        Ok(true)
    })?;
    result.updated = updated;
    Ok(result)
}

#[derive(Default)]
struct ParsedGradients {
    gradients: Vec<Gradient>,
    skipped_other: usize,
}

fn parse_gradients(rdf: Node<'_, '_>) -> Result<ParsedGradients> {
    let mut result = ParsedGradients::default();
    let Some(corrections) = document_property(rdf, "MaskGroupBasedCorrections")? else {
        return Ok(result);
    };
    for (index, item) in sequence_items(corrections, "MaskGroupBasedCorrections")?
        .into_iter()
        .enumerate()
    {
        let correction = resource(item)?;
        match parse_correction(correction)
            .with_context(|| format!("Invalid Lightroom gradient correction {}", index + 1))?
        {
            Some(gradient) => result.gradients.push(gradient),
            None => result.skipped_other += 1,
        }
    }
    Ok(result)
}

fn optional_number(node: Node<'_, '_>, name: &str, default: f64) -> Result<f64> {
    property(node, name)?.map_or(Ok(default), |value| number(value, name))
}

fn boolean(node: Node<'_, '_>, name: &str, default: bool) -> Result<bool> {
    let Some(value) = property(node, name)? else {
        return Ok(default);
    };
    if value.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if value.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        anyhow::bail!("Invalid Lightroom gradient property {name}")
    }
}

fn is_gradient(kind: &str) -> bool {
    matches!(kind, "Mask/Gradient" | "Mask/CircularGradient")
}

fn parse_correction(correction: Node<'_, '_>) -> Result<Option<Gradient>> {
    if !boolean(correction, "CorrectionActive", true)?
        || required(correction, "What")? != "Correction"
    {
        return Ok(None);
    }
    let masks = structured_property(correction, "CorrectionMasks")?
        .context("Missing Lightroom correction masks")?;
    let mut active = Vec::new();
    for item in sequence_items(masks, "CorrectionMasks")? {
        let mask = resource(item)?;
        if boolean(mask, "MaskActive", true)? {
            active.push((mask, required(mask, "What")?));
        }
    }
    if !active.iter().any(|(_, kind)| is_gradient(kind)) {
        return Ok(None);
    }
    ensure!(
        active.len() == 1,
        "Unsupported Lightroom gradient correction with multiple active masks"
    );
    let (mask, kind) = active[0];
    ensure!(
        optional_number(mask, "MaskBlendMode", 0.0)? == 0.0,
        "Unsupported Lightroom gradient mask blend mode"
    );
    let mask_value = optional_number(mask, "MaskValue", 1.0)?;
    ensure!(
        (0.0..=1.0).contains(&mask_value),
        "Invalid Lightroom gradient mask value"
    );
    let amount = required_number(correction, "CorrectionAmount")?;
    ensure!(amount >= 0.0, "Invalid Lightroom correction amount");
    require_exposure_only(correction)?;
    // Both scanner references match Lightroom's LocalExposure2012 values at
    // four scanner exposure stops per unit. Store the converted value in EV.
    let exposure_stops =
        4.0 * required_number(correction, "LocalExposure2012")? * amount * mask_value;
    let inverted = boolean(mask, "MaskInverted", false)?;
    let mask = match kind {
        "Mask/Gradient" => parse_linear(mask, inverted)?,
        "Mask/CircularGradient" => parse_radial(mask, inverted)?,
        _ => unreachable!("Supported gradient mask checked above"),
    };
    let gradient = Gradient {
        mask,
        exposure_stops,
    };
    gradient.validate()?;
    Ok(Some(gradient))
}

fn require_exposure_only(correction: Node<'_, '_>) -> Result<()> {
    let attribute_names = correction
        .attributes()
        .filter(|attribute| attribute.namespace() == Some(CRS))
        .map(|attribute| attribute.name());
    let element_names = correction
        .children()
        .filter(|child| child.is_element() && child.tag_name().namespace() == Some(CRS))
        .map(|child| child.tag_name().name());
    for name in attribute_names.chain(element_names) {
        if !name.starts_with("Local") || name == "LocalExposure2012" {
            continue;
        }
        let neutral = if name == "LocalCurveRefineSaturation" {
            100.0
        } else {
            0.0
        };
        ensure!(
            required_number(correction, name)? == neutral,
            "Unsupported Lightroom gradient adjustment {name}"
        );
    }
    Ok(())
}

fn parse_linear(mask: Node<'_, '_>, inverted: bool) -> Result<GradientMask> {
    let zero = [
        required_number(mask, "ZeroX")?,
        required_number(mask, "ZeroY")?,
    ];
    let full = [
        required_number(mask, "FullX")?,
        required_number(mask, "FullY")?,
    ];
    let (zero, full) = if inverted { (full, zero) } else { (zero, full) };
    Ok(GradientMask::Linear { zero, full })
}

fn parse_radial(mask: Node<'_, '_>, inverted: bool) -> Result<GradientMask> {
    ensure!(
        required_number(mask, "Roundness")? == 0.0 && required_number(mask, "Midpoint")? == 50.0,
        "Unsupported Lightroom radial gradient roundness or midpoint"
    );
    ensure!(
        required_number(mask, "Version")? == 2.0,
        "Unsupported Lightroom radial gradient version"
    );
    Ok(GradientMask::Radial {
        bounds: [
            required_number(mask, "Left")?,
            required_number(mask, "Top")?,
            required_number(mask, "Right")?,
            required_number(mask, "Bottom")?,
        ],
        rotation: required_number(mask, "Angle")?,
        feather: required_number(mask, "Feather")? / 100.0,
        inside: boolean(mask, "Flipped", false)? != inverted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lightroom::RDF;
    use roxmltree::Document;

    const LINEAR: &str = r#"<r:li c:What="Mask/Gradient" c:MaskActive="true" c:MaskBlendMode="0" c:MaskInverted="false" c:MaskValue="1" c:ZeroX="0.344717" c:ZeroY="0.540372" c:FullX="-0.077359" c:FullY="0.537388"/>"#;
    const RADIAL: &str = r#"<r:li c:What="Mask/CircularGradient" c:MaskActive="true" c:MaskBlendMode="0" c:MaskInverted="false" c:MaskValue="1" c:Top="0.681103" c:Left="0.698722" c:Bottom="1.079152" c:Right="0.961131" c:Angle="0" c:Midpoint="50" c:Roundness="0" c:Feather="50" c:Flipped="true" c:Version="2"/>"#;

    fn correction(masks: &str, amount: &str, exposure_stops: &str) -> String {
        format!(
            r#"<r:li><r:Description c:What="Correction" c:CorrectionActive="true" c:CorrectionAmount="{amount}" c:LocalExposure="0" c:LocalExposure2012="{exposure_stops}" c:LocalContrast2012="0" c:LocalCurveRefineSaturation="100"><c:CorrectionMasks><r:Seq>{masks}</r:Seq></c:CorrectionMasks></r:Description></r:li>"#
        )
    }

    fn parse(items: &str) -> Result<ParsedGradients> {
        let xml = format!(
            r#"<r:RDF xmlns:r="{RDF}" xmlns:c="{CRS}"><r:Description><c:MaskGroupBasedCorrections><r:Seq>{items}</r:Seq></c:MaskGroupBasedCorrections></r:Description></r:RDF>"#
        );
        let doc = Document::parse(&xml)?;
        parse_gradients(doc.root_element())
    }

    #[test]
    fn imports_radial_and_linear_gradients_in_source_order_with_effective_exposure() {
        let items = correction(RADIAL, "0.386792", "0.34") + &correction(LINEAR, "1", "0.13");
        let parsed = parse(&items).unwrap();
        assert_eq!(parsed.skipped_other, 0);
        assert_eq!(
            parsed.gradients,
            vec![
                Gradient {
                    mask: GradientMask::Radial {
                        bounds: [0.698722, 0.681103, 0.961131, 1.079152],
                        rotation: 0.0,
                        feather: 0.5,
                        inside: true,
                    },
                    exposure_stops: 4.0 * 0.34 * 0.386792,
                },
                Gradient {
                    mask: GradientMask::Linear {
                        zero: [0.344717, 0.540372],
                        full: [-0.077359, 0.537388],
                    },
                    exposure_stops: 0.52,
                },
            ]
        );
    }

    #[test]
    fn applies_mask_inversion_and_value() {
        let inverted_linear = LINEAR
            .replace("MaskInverted=\"false\"", "MaskInverted=\"true\"")
            .replace("MaskValue=\"1\"", "MaskValue=\"0.5\"");
        let inverted_radial = RADIAL.replace("MaskInverted=\"false\"", "MaskInverted=\"true\"");
        let items =
            correction(&inverted_linear, "2", "-0.5") + &correction(&inverted_radial, "1", "0.5");
        let parsed = parse(&items).unwrap();
        assert_eq!(
            parsed.gradients[0],
            Gradient {
                mask: GradientMask::Linear {
                    zero: [-0.077359, 0.537388],
                    full: [0.344717, 0.540372],
                },
                exposure_stops: -2.0
            }
        );
        assert!(matches!(
            parsed.gradients[1].mask,
            GradientMask::Radial { inside: false, .. }
        ));
    }

    #[test]
    fn skips_inactive_or_unsupported_masks_and_ignores_inactive_masks_in_active_groups() {
        let unsupported = r#"<r:li c:What="Mask/Paint"/>"#;
        let inactive_mask = RADIAL.replace("MaskActive=\"true\"", "MaskActive=\"false\"");
        let inactive_correction = correction(LINEAR, "1", "0.2")
            .replace("CorrectionActive=\"true\"", "CorrectionActive=\"false\"");
        let items = correction(unsupported, "1", "0.2")
            + &inactive_correction
            + &correction(&inactive_mask, "1", "0.2")
            + &correction(&(LINEAR.to_owned() + &inactive_mask), "1", "0.2");
        let parsed = parse(&items).unwrap();
        assert_eq!(parsed.skipped_other, 3);
        assert_eq!(parsed.gradients.len(), 1);
    }

    #[test]
    fn rejects_partial_or_unsupported_corrections() {
        let multiple = correction(&(LINEAR.to_owned() + RADIAL), "1", "0.2");
        assert!(parse(&multiple).is_err());
        let contrast = correction(LINEAR, "1", "0.2")
            .replace("LocalContrast2012=\"0\"", "LocalContrast2012=\"1\"");
        assert!(parse(&contrast).is_err());
        let round = RADIAL.replace("Roundness=\"0\"", "Roundness=\"25\"");
        assert!(parse(&correction(&round, "1", "0.2")).is_err());
        let midpoint = RADIAL.replace("Midpoint=\"50\"", "Midpoint=\"60\"");
        assert!(parse(&correction(&midpoint, "1", "0.2")).is_err());
        let blend = LINEAR.replace("MaskBlendMode=\"0\"", "MaskBlendMode=\"1\"");
        assert!(parse(&correction(&blend, "1", "0.2")).is_err());
    }
}

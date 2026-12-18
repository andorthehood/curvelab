//! Import Lightroom's stored classical retouch operations into CurveLab's embedded settings.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use roxmltree::Node;

use crate::{
    embedded::update_settings_from_xmp,
    settings::{RetouchMask, RetouchMode, RetouchSpot},
};

const CRS: &str = "http://ns.adobe.com/camera-raw-settings/1.0/";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RetouchMigration {
    pub imported_clones: usize,
    pub imported_heals: usize,
    pub skipped_other: usize,
    pub updated: bool,
}

/// Import classical clone and healing spots from the existing Lightroom XMP.
/// The source order is preserved across operation types. Empty or identical
/// imports leave the existing list intact.
pub fn migrate_lightroom_retouching(path: &Path, force: bool) -> Result<RetouchMigration> {
    let mut result = RetouchMigration::default();
    let updated = update_settings_from_xmp(path, |rdf, settings| {
        let parsed = parse_retouch(rdf)?;
        result.imported_clones = parsed
            .spots
            .iter()
            .filter(|spot| spot.mode == RetouchMode::Clone)
            .count();
        result.imported_heals = parsed.spots.len() - result.imported_clones;
        result.skipped_other = parsed.skipped_other;
        if parsed.spots.is_empty() || parsed.spots == settings.retouches {
            return Ok(false);
        }
        ensure!(
            force || settings.retouches.is_empty(),
            "CurveLab settings already contain different retouch spots; use --force to replace them"
        );
        settings.retouches = parsed.spots;
        Ok(true)
    })?;
    result.updated = updated;
    Ok(result)
}

#[derive(Default)]
struct ParsedRetouch {
    spots: Vec<RetouchSpot>,
    skipped_other: usize,
}

fn parse_mode(kind: &str) -> Option<RetouchMode> {
    if kind.eq_ignore_ascii_case("clone") {
        Some(RetouchMode::Clone)
    } else if kind.eq_ignore_ascii_case("heal") {
        Some(RetouchMode::Heal)
    } else {
        None
    }
}

fn parse_retouch(rdf: Node<'_, '_>) -> Result<ParsedRetouch> {
    // Modern XMP can also include RetouchInfo as a copy of the elliptical
    // spots. Use the complete RetouchAreas list when present to preserve
    // their original order and avoid importing duplicates.
    if let Some(areas) = document_property(rdf, "RetouchAreas")? {
        parse_retouch_areas(areas)
    } else if let Some(info) = document_property(rdf, "RetouchInfo")? {
        parse_retouch_info(info)
    } else {
        Ok(ParsedRetouch::default())
    }
}

fn document_property<'a, 'input>(
    rdf: Node<'a, 'input>,
    name: &str,
) -> Result<Option<Node<'a, 'input>>> {
    let mut property = None;
    for description in rdf
        .children()
        .filter(|node| node.has_tag_name((RDF, "Description")))
    {
        if let Some(node) = structured_property(description, name)? {
            ensure!(property.is_none(), "Duplicate Lightroom {name} property");
            property = Some(node);
        }
    }
    Ok(property)
}

fn structured_property<'a, 'input>(
    parent: Node<'a, 'input>,
    name: &str,
) -> Result<Option<Node<'a, 'input>>> {
    ensure!(
        parent.attribute((CRS, name)).is_none(),
        "Expected Lightroom {name} to contain an RDF sequence"
    );
    let mut nodes = parent
        .children()
        .filter(|node| node.has_tag_name((CRS, name)));
    let result = nodes.next();
    ensure!(
        nodes.next().is_none(),
        "Duplicate Lightroom {name} property"
    );
    Ok(result)
}

fn sequence_items<'a, 'input>(
    property: Node<'a, 'input>,
    name: &str,
) -> Result<Vec<Node<'a, 'input>>> {
    let mut nodes = property.children().filter(|node| node.is_element());
    let sequence = nodes
        .next()
        .with_context(|| format!("Missing RDF sequence in Lightroom {name}"))?;
    ensure!(
        sequence.has_tag_name((RDF, "Seq")) && nodes.next().is_none(),
        "Expected an RDF sequence in Lightroom {name}"
    );
    sequence
        .children()
        .filter(|node| node.is_element())
        .map(|node| {
            ensure!(
                node.has_tag_name((RDF, "li")),
                "Invalid RDF sequence item in Lightroom {name}"
            );
            Ok(node)
        })
        .collect()
}

/// XMP resources can be written either directly on rdf:li or using a nested
/// rdf:Description. Both describe the same list item.
fn resource<'a, 'input>(item: Node<'a, 'input>) -> Result<Node<'a, 'input>> {
    let mut descriptions = item
        .children()
        .filter(|node| node.has_tag_name((RDF, "Description")));
    let Some(description) = descriptions.next() else {
        return Ok(item);
    };
    ensure!(
        item.children().filter(|node| node.is_element()).count() == 1
            && !item.attributes().any(|attr| attr.namespace() == Some(CRS)),
        "Ambiguous Lightroom RDF resource"
    );
    Ok(description)
}

fn property<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Result<Option<&'a str>> {
    let mut values = node
        .children()
        .filter(|child| child.has_tag_name((CRS, name)));
    let element = values.next();
    let attribute = node.attribute((CRS, name));
    ensure!(
        values.next().is_none() && !(element.is_some() && attribute.is_some()),
        "Duplicate Lightroom {name} property"
    );
    if let Some(element) = element {
        ensure!(
            !element.children().any(|child| child.is_element()),
            "Expected Lightroom {name} to contain a simple value"
        );
        return Ok(Some(element.text().unwrap_or("").trim()));
    }
    Ok(attribute.map(str::trim))
}

fn required<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Result<&'a str> {
    property(node, name)?
        .filter(|value| !value.is_empty())
        .with_context(|| format!("Missing Lightroom retouch {name}"))
}

fn number(value: &str, name: &str) -> Result<f64> {
    let parsed = value
        .parse::<f64>()
        .with_context(|| format!("Invalid Lightroom retouch {name}"))?;
    ensure!(parsed.is_finite(), "Invalid Lightroom retouch {name}");
    Ok(parsed)
}

fn required_number(node: Node<'_, '_>, name: &str) -> Result<f64> {
    number(required(node, name)?, name)
}

fn require_mask_number(node: Node<'_, '_>, name: &str, expected: f64) -> Result<()> {
    if let Some(value) = property(node, name)? {
        ensure!(
            number(value, name)? == expected,
            "Unsupported Lightroom retouch mask {name}"
        );
    }
    Ok(())
}

fn require_mask_bool(node: Node<'_, '_>, name: &str, expected: bool) -> Result<()> {
    if let Some(value) = property(node, name)? {
        let expected = if expected { "true" } else { "false" };
        ensure!(
            value.eq_ignore_ascii_case(expected),
            "Unsupported Lightroom retouch mask {name}"
        );
    }
    Ok(())
}

fn parse_retouch_areas(areas: Node<'_, '_>) -> Result<ParsedRetouch> {
    let mut result = ParsedRetouch::default();
    for (index, item) in sequence_items(areas, "RetouchAreas")?
        .into_iter()
        .enumerate()
    {
        let area = resource(item)?;
        let Some(mode) = parse_mode(required(area, "SpotType")?) else {
            result.skipped_other += 1;
            continue;
        };
        let spot = parse_retouch_area(area, mode).with_context(|| {
            format!(
                "Invalid Lightroom retouch in RetouchAreas item {}",
                index + 1
            )
        })?;
        result.spots.push(spot);
    }
    Ok(result)
}

fn parse_retouch_area(area: Node<'_, '_>, mode: RetouchMode) -> Result<RetouchSpot> {
    let masks = structured_property(area, "Masks")?.context("Missing Lightroom retouch mask")?;
    let masks = sequence_items(masks, "Masks")?;
    ensure!(
        masks.len() == 1,
        "Unsupported Lightroom retouch with multiple or missing masks"
    );
    let mask = resource(masks[0])?;
    require_mask_bool(mask, "MaskActive", true)?;
    require_mask_bool(mask, "MaskInverted", false)?;
    require_mask_number(mask, "MaskBlendMode", 0.0)?;
    require_mask_number(mask, "MaskValue", 1.0)?;
    let feather = required_number(area, "Feather")?;
    let mask = match required(mask, "What")? {
        "Mask/Ellipse" => parse_ellipse(mask, mode)?,
        "Mask/Paint" => parse_brush(mask, feather)?,
        what => anyhow::bail!("Unsupported Lightroom retouch mask {what}"),
    };
    // Lightroom stores these positions on the uncropped, unrotated scanner
    // canvas, even when EXIF orientation is set. A brush's source anchor
    // corresponds to its first dab.
    let spot = RetouchSpot {
        mode,
        source: [
            required_number(area, "SourceX")?,
            required_number(area, "OffsetY")?,
        ],
        mask,
        feather,
        opacity: required_number(area, "Opacity")?,
    };
    spot.validate()?;
    Ok(spot)
}

fn parse_ellipse(mask: Node<'_, '_>, mode: RetouchMode) -> Result<RetouchMask> {
    require_mask_number(mask, "Alpha", 0.0)?;
    require_mask_number(mask, "CenterValue", 1.0)?;
    if let Some(value) = property(mask, "PerimeterValue")? {
        let value = number(value, "PerimeterValue")?;
        ensure!(
            value == 0.0 || (mode == RetouchMode::Heal && value == 1.0),
            "Unsupported Lightroom retouch mask PerimeterValue"
        );
    }
    // SizeX and SizeY are radii relative to the longest image edge.
    Ok(RetouchMask::Ellipse {
        destination: [required_number(mask, "X")?, required_number(mask, "Y")?],
        radius: [
            required_number(mask, "SizeX")?,
            required_number(mask, "SizeY")?,
        ],
    })
}

fn parse_brush(mask: Node<'_, '_>, feather: f64) -> Result<RetouchMask> {
    require_mask_number(mask, "Flow", 1.0)?;
    if let Some(center_weight) = property(mask, "CenterWeight")? {
        let center_weight = number(center_weight, "CenterWeight")?;
        ensure!(
            (0.0..=1.0).contains(&center_weight),
            "Invalid Lightroom retouch mask CenterWeight"
        );
    }
    let points =
        structured_property(mask, "Dabs")?.context("Missing Lightroom retouch brush dabs")?;
    let mut dabs = Vec::new();
    let mut header_seen = false;
    for item in sequence_items(points, "Dabs")? {
        ensure!(
            !item.children().any(|child| child.is_element()),
            "Expected Lightroom brush dab to contain text"
        );
        let fields: Vec<_> = item.text().unwrap_or("").split_whitespace().collect();
        match fields.as_slice() {
            ["d", x, y] => dabs.push([number(x, "dab x")?, number(y, "dab y")?]),
            ["h", value] if dabs.is_empty() && !header_seen => {
                let rounded = number(value, "dab hardness")?;
                ensure!(
                    (rounded - feather).abs() <= 0.0001,
                    "Unsupported Lightroom retouch brush with a different hardness"
                );
                header_seen = true;
            }
            _ => anyhow::bail!(
                "Unsupported Lightroom retouch brush dab command {}",
                item.text().unwrap_or("")
            ),
        }
    }
    Ok(RetouchMask::Brush {
        dabs,
        radius: required_number(mask, "Radius")?,
    })
}

fn parse_retouch_info(info: Node<'_, '_>) -> Result<ParsedRetouch> {
    let mut result = ParsedRetouch::default();
    for (index, item) in sequence_items(info, "RetouchInfo")?.into_iter().enumerate() {
        ensure!(
            !item.children().any(|child| child.is_element()),
            "Expected Lightroom RetouchInfo item to contain text"
        );
        let spot = parse_legacy_retouch(item.text().unwrap_or(""))
            .with_context(|| format!("Invalid Lightroom RetouchInfo item {}", index + 1))?;
        if let Some(spot) = spot {
            result.spots.push(spot);
        } else {
            result.skipped_other += 1;
        }
    }
    Ok(result)
}

fn parse_legacy_retouch(text: &str) -> Result<Option<RetouchSpot>> {
    let mut fields = BTreeMap::new();
    for field in text.split(',') {
        let (key, value) = field
            .split_once('=')
            .context("Invalid Lightroom RetouchInfo field")?;
        ensure!(
            fields.insert(key.trim(), value.trim()).is_none(),
            "Duplicate Lightroom RetouchInfo field {}",
            key.trim()
        );
    }
    let kind = fields
        .get("spotType")
        .context("Missing Lightroom RetouchInfo spotType")?;
    let Some(mode) = parse_mode(kind) else {
        return Ok(None);
    };
    let read = |key| -> Result<f64> {
        number(
            fields
                .get(key)
                .with_context(|| format!("Missing Lightroom retouch {key}"))?,
            key,
        )
    };
    let radius = read("radius")?;
    let spot = RetouchSpot {
        mode,
        source: [read("sourceX")?, read("sourceY")?],
        mask: RetouchMask::Ellipse {
            destination: [read("centerX")?, read("centerY")?],
            radius: [radius; 2],
        },
        feather: fields
            .get("feather")
            .map(|value| number(value, "feather"))
            .transpose()?
            .unwrap_or(0.0),
        opacity: fields
            .get("opacity")
            .map(|value| number(value, "opacity"))
            .transpose()?
            .unwrap_or(1.0),
    };
    spot.validate()?;
    Ok(Some(spot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use roxmltree::Document;

    fn parse(body: &str) -> Result<ParsedRetouch> {
        let xml = format!(
            "<r:RDF xmlns:r=\"{RDF}\" xmlns:lr=\"{CRS}\"><r:Description>{body}</r:Description></r:RDF>"
        );
        let doc = Document::parse(&xml)?;
        parse_retouch(doc.root_element())
    }

    const MODERN_CLONE: &str = r#"
        <r:li>
          <r:Description lr:SpotType="clone" lr:SourceX="0.75" lr:OffsetY="0.6"
              lr:Opacity="0.9" lr:Feather="0.1">
            <lr:Masks><r:Seq>
              <r:li lr:What="Mask/Ellipse" lr:X="0.2" lr:Y="0.4"
                  lr:SizeX="0.05" lr:SizeY="0.06" lr:MaskActive="true"
                  lr:MaskInverted="false" lr:Alpha="0"/>
            </r:Seq></lr:Masks>
          </r:Description>
        </r:li>"#;

    const LEGACY_CLONE: &str = "centerX = 0.2, centerY = 0.4, radius = 0.05, sourceState = sourceSetExplicitly, sourceX = 0.75, sourceY = 0.6, spotType = clone";

    const MODERN_HEAL_BRUSH: &str = r#"
        <r:li>
          <r:Description lr:SpotType="heal" lr:SourceX="0.75" lr:OffsetY="0.6"
              lr:Opacity="1" lr:Feather="0.766091">
            <lr:Masks><r:Seq>
              <r:li><r:Description lr:What="Mask/Paint" lr:Radius="0.005508"
                    lr:MaskActive="true" lr:MaskInverted="false" lr:CenterWeight="0.766091"
                    lr:Flow="1">
                <lr:Dabs><r:Seq>
                    <r:li>h 0.7661</r:li>
                    <r:li>d 0.457493 0.364092</r:li>
                    <r:li>d 0.456942 0.364983</r:li>
                </r:Seq></lr:Dabs>
              </r:Description></r:li>
            </r:Seq></lr:Masks>
          </r:Description>
        </r:li>"#;

    #[test]
    fn clone_import_ignores_duplicate_legacy_and_generated_retouches() {
        let parsed = parse(&format!(
            r#"<lr:RetouchAreas><r:Seq>
                {MODERN_CLONE}
                <r:li><lr:SpotType>heal_patchmatch</lr:SpotType></r:li>
            </r:Seq></lr:RetouchAreas>
            <lr:RetouchInfo><r:Seq><r:li>{LEGACY_CLONE}</r:li></r:Seq></lr:RetouchInfo>"#,
        ))
        .unwrap();
        assert_eq!(parsed.skipped_other, 1);
        assert_eq!(
            parsed.spots,
            vec![RetouchSpot {
                mode: RetouchMode::Clone,
                source: [0.75, 0.6],
                mask: RetouchMask::Ellipse {
                    destination: [0.2, 0.4],
                    radius: [0.05, 0.06],
                },
                feather: 0.1,
                opacity: 0.9,
            }]
        );
    }

    #[test]
    fn preserves_cross_type_order_and_skips_generated_operations() {
        let heal_ellipse = MODERN_CLONE
            .replace("lr:SpotType=\"clone\"", "lr:SpotType=\"heal\"")
            .replace("lr:Alpha=\"0\"", "lr:Alpha=\"0\" lr:PerimeterValue=\"1\"");
        let clone_brush =
            MODERN_HEAL_BRUSH.replace("lr:SpotType=\"heal\"", "lr:SpotType=\"clone\"");
        let parsed = parse(&format!(
            r#"<lr:RetouchAreas><r:Seq>
                {MODERN_HEAL_BRUSH}
                <r:li lr:SpotType="heal_patchmatch"/>
                {MODERN_CLONE}
                {heal_ellipse}
                {clone_brush}
            </r:Seq></lr:RetouchAreas>
            <lr:RetouchInfo><r:Seq><r:li>{LEGACY_CLONE}</r:li></r:Seq></lr:RetouchInfo>"#,
        ))
        .unwrap();
        assert_eq!(parsed.skipped_other, 1);
        assert_eq!(
            parsed
                .spots
                .iter()
                .map(|spot| spot.mode)
                .collect::<Vec<_>>(),
            vec![
                RetouchMode::Heal,
                RetouchMode::Clone,
                RetouchMode::Heal,
                RetouchMode::Clone
            ]
        );
        assert_eq!(
            parsed.spots[0],
            RetouchSpot {
                mode: RetouchMode::Heal,
                source: [0.75, 0.6],
                mask: RetouchMask::Brush {
                    dabs: vec![[0.457493, 0.364092], [0.456942, 0.364983]],
                    radius: 0.005508,
                },
                feather: 0.766091,
                opacity: 1.0,
            }
        );
        assert_eq!(parsed.spots[3].mask, parsed.spots[0].mask);
        assert!(matches!(&parsed.spots[1].mask, RetouchMask::Ellipse { .. }));
        assert!(matches!(&parsed.spots[2].mask, RetouchMask::Ellipse { .. }));
    }

    #[test]
    fn accepts_child_properties_with_alternate_namespace_prefixes() {
        let parsed = parse(
            r#"<lr:RetouchAreas><r:Seq><r:li r:parseType="Resource">
                <lr:SpotType>clone</lr:SpotType>
                <lr:SourceX>0.75</lr:SourceX><lr:OffsetY>0.6</lr:OffsetY>
                <lr:Opacity>0.9</lr:Opacity><lr:Feather>0.1</lr:Feather>
                <lr:Masks><r:Seq><r:li><r:Description>
                    <lr:What>Mask/Ellipse</lr:What>
                    <lr:X>0.2</lr:X><lr:Y>0.4</lr:Y>
                    <lr:SizeX>0.05</lr:SizeX><lr:SizeY>0.06</lr:SizeY>
                </r:Description></r:li></r:Seq></lr:Masks>
            </r:li></r:Seq></lr:RetouchAreas>"#,
        )
        .unwrap();
        assert_eq!(
            parsed.spots,
            parse(&format!(
                "<lr:RetouchAreas><r:Seq>{MODERN_CLONE}</r:Seq></lr:RetouchAreas>"
            ))
            .unwrap()
            .spots
        );
    }

    #[test]
    fn legacy_defaults_are_only_used_when_legacy_fields_are_absent() {
        let parsed = parse(&format!(
            "<lr:RetouchInfo><r:Seq><r:li>{LEGACY_CLONE}</r:li>
              <r:li>{LEGACY_CLONE}, opacity = 0.5, feather = 0.2</r:li>
              <r:li>spotType = heal_patchmatch</r:li></r:Seq></lr:RetouchInfo>"
        ))
        .unwrap();
        assert_eq!(parsed.skipped_other, 1);
        assert_eq!(parsed.spots.len(), 2);
        assert_eq!(
            parsed.spots[0].mask,
            RetouchMask::Ellipse {
                destination: [0.2, 0.4],
                radius: [0.05; 2]
            }
        );
        assert_eq!(parsed.spots[0].feather, 0.0);
        assert_eq!(parsed.spots[0].opacity, 1.0);
        assert_eq!(parsed.spots[1].feather, 0.2);
        assert_eq!(parsed.spots[1].opacity, 0.5);
        assert!(
            parse(&format!(
                "<lr:RetouchAreas><r:Seq>{}</r:Seq></lr:RetouchAreas>",
                MODERN_CLONE.replace("lr:Opacity=\"0.9\"", "")
            ))
            .is_err()
        );
    }

    #[test]
    fn imports_legacy_ellipse_heal_and_preserves_cross_type_order() {
        let heal = LEGACY_CLONE.replace("spotType = clone", "spotType = heal");
        let parsed = parse(&format!(
            "<lr:RetouchInfo><r:Seq><r:li>{heal}, opacity = 0.8, feather = 0.4</r:li><r:li>{LEGACY_CLONE}</r:li><r:li>{heal}</r:li></r:Seq></lr:RetouchInfo>",
        )).unwrap();
        assert_eq!(
            parsed
                .spots
                .iter()
                .map(|spot| spot.mode)
                .collect::<Vec<_>>(),
            vec![RetouchMode::Heal, RetouchMode::Clone, RetouchMode::Heal]
        );
        assert_eq!(
            parsed.spots[0],
            RetouchSpot {
                mode: RetouchMode::Heal,
                source: [0.75, 0.6],
                mask: RetouchMask::Ellipse {
                    destination: [0.2, 0.4],
                    radius: [0.05; 2],
                },
                opacity: 0.8,
                feather: 0.4,
            }
        );
    }

    #[test]
    fn rejects_unsupported_or_malformed_modern_clone_masks() {
        for item in [
            MODERN_CLONE.replace("Mask/Ellipse", "Mask/Unsupported"),
            MODERN_CLONE.replace("lr:Alpha=\"0\"", "lr:Alpha=\"1\""),
            MODERN_CLONE.replace("lr:MaskInverted=\"false\"", "lr:MaskInverted=\"true\""),
            MODERN_CLONE.replace("lr:SizeY=\"0.06\"", "lr:SizeY=\"0\""),
            MODERN_CLONE.replace("lr:OffsetY=\"0.6\"", "lr:OffsetY=\"1.1\""),
            MODERN_CLONE.replace("</r:Seq>", "<r:li/></r:Seq>"),
        ] {
            assert!(
                parse(&format!(
                    "<lr:RetouchAreas><r:Seq>{item}</r:Seq></lr:RetouchAreas>"
                ))
                .is_err(),
                "Unexpectedly accepted {item}"
            );
        }
    }

    #[test]
    fn rejects_malformed_or_dynamic_brush_dabs() {
        for item in [
            MODERN_HEAL_BRUSH.replace("h 0.7661", "h 0.5"),
            MODERN_HEAL_BRUSH.replace("d 0.457493 0.364092", "h 0.7661"),
            MODERN_HEAL_BRUSH.replace("d 0.457493 0.364092", "unknown 0.457493 0.364092"),
            MODERN_HEAL_BRUSH.replace("d 0.457493 0.364092", "d 0.457493 1.1"),
            MODERN_HEAL_BRUSH.replace("lr:Flow=\"1\"", "lr:Flow=\"0.5\""),
            MODERN_HEAL_BRUSH.replace("lr:Radius=\"0.005508\"", "lr:Radius=\"0\""),
            MODERN_HEAL_BRUSH
                .replace("<r:li>d 0.457493 0.364092</r:li>", "")
                .replace("<r:li>d 0.456942 0.364983</r:li>", ""),
        ] {
            assert!(
                parse(&format!(
                    "<lr:RetouchAreas><r:Seq>{item}</r:Seq></lr:RetouchAreas>"
                ))
                .is_err(),
                "Unexpectedly accepted {item}"
            );
        }
    }

    #[test]
    fn modern_empty_list_does_not_import_legacy_spots() {
        let parsed = parse(&format!(
            "<lr:RetouchAreas><r:Seq/></lr:RetouchAreas>
             <lr:RetouchInfo><r:Seq><r:li>{LEGACY_CLONE}</r:li></r:Seq></lr:RetouchInfo>"
        ))
        .unwrap();
        assert!(parsed.spots.is_empty());
        assert!(parse("").unwrap().spots.is_empty());
    }
}

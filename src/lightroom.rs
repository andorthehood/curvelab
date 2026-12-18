//! Import Lightroom's stored clone spots into CurveLab's embedded settings.

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use roxmltree::Node;

use crate::{embedded::update_settings_from_xmp, settings::CloneSpot};

const CRS: &str = "http://ns.adobe.com/camera-raw-settings/1.0/";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CloneMigration {
    pub imported: usize,
    pub skipped_non_clone: usize,
    pub updated: bool,
}

/// Import clone spots from the DNG's Lightroom XMP into its existing CurveLab
/// settings. An identical list or a file without clone spots is left intact.
pub fn migrate_clones(path: &Path, force: bool) -> Result<CloneMigration> {
    let mut result = CloneMigration::default();
    let updated = update_settings_from_xmp(path, |rdf, settings| {
        let parsed = parse_clones(rdf)?;
        result.imported = parsed.spots.len();
        result.skipped_non_clone = parsed.skipped_non_clone;
        if parsed.spots.is_empty() || parsed.spots == settings.clones {
            return Ok(false);
        }
        ensure!(
            force || settings.clones.is_empty(),
            "CurveLab settings already contain different clone spots; use --force to replace them"
        );
        settings.clones = parsed.spots;
        Ok(true)
    })?;
    result.updated = updated;
    Ok(result)
}

#[derive(Default)]
struct ParsedClones {
    spots: Vec<CloneSpot>,
    skipped_non_clone: usize,
}

fn parse_clones(rdf: Node<'_, '_>) -> Result<ParsedClones> {
    // Modern XMP can also include RetouchInfo as a copy of the elliptical
    // spots. Use the complete RetouchAreas list when present to preserve order
    // and avoid importing duplicates.
    if let Some(areas) = document_property(rdf, "RetouchAreas")? {
        parse_retouch_areas(areas)
    } else if let Some(info) = document_property(rdf, "RetouchInfo")? {
        parse_retouch_info(info)
    } else {
        Ok(ParsedClones::default())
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
        .with_context(|| format!("Missing Lightroom clone {name}"))
}

fn number(value: &str, name: &str) -> Result<f64> {
    let parsed = value
        .parse::<f64>()
        .with_context(|| format!("Invalid Lightroom clone {name}"))?;
    ensure!(parsed.is_finite(), "Invalid Lightroom clone {name}");
    Ok(parsed)
}

fn required_number(node: Node<'_, '_>, name: &str) -> Result<f64> {
    number(required(node, name)?, name)
}

fn require_mask_number(node: Node<'_, '_>, name: &str, expected: f64) -> Result<()> {
    if let Some(value) = property(node, name)? {
        ensure!(
            number(value, name)? == expected,
            "Unsupported Lightroom clone mask {name}"
        );
    }
    Ok(())
}

fn require_mask_bool(node: Node<'_, '_>, name: &str, expected: bool) -> Result<()> {
    if let Some(value) = property(node, name)? {
        let expected = if expected { "true" } else { "false" };
        ensure!(
            value.eq_ignore_ascii_case(expected),
            "Unsupported Lightroom clone mask {name}"
        );
    }
    Ok(())
}

fn parse_retouch_areas(areas: Node<'_, '_>) -> Result<ParsedClones> {
    let mut result = ParsedClones::default();
    for (index, item) in sequence_items(areas, "RetouchAreas")?
        .into_iter()
        .enumerate()
    {
        let area = resource(item)?;
        if !required(area, "SpotType")?.eq_ignore_ascii_case("clone") {
            result.skipped_non_clone += 1;
            continue;
        }
        result.spots.push(parse_clone_area(area).with_context(|| {
            format!("Invalid Lightroom clone in RetouchAreas item {}", index + 1)
        })?);
    }
    Ok(result)
}

fn parse_clone_area(area: Node<'_, '_>) -> Result<CloneSpot> {
    let masks = structured_property(area, "Masks")?.context("Missing Lightroom clone mask")?;
    let masks = sequence_items(masks, "Masks")?;
    ensure!(
        masks.len() == 1,
        "Unsupported Lightroom clone with multiple or missing masks"
    );
    let mask = resource(masks[0])?;
    let what = required(mask, "What")?;
    ensure!(
        what == "Mask/Ellipse",
        "Unsupported Lightroom clone mask {what}; expected Mask/Ellipse"
    );
    require_mask_bool(mask, "MaskActive", true)?;
    require_mask_bool(mask, "MaskInverted", false)?;
    for (name, value) in [
        ("MaskBlendMode", 0.0),
        ("MaskValue", 1.0),
        ("Alpha", 0.0),
        ("CenterValue", 1.0),
        ("PerimeterValue", 0.0),
    ] {
        require_mask_number(mask, name, value)?;
    }
    // Lightroom stores these positions on the uncropped, unrotated scanner
    // canvas, even when EXIF orientation is set. SizeX and SizeY are radii
    // expressed relative to the longest image edge.
    let spot = CloneSpot {
        source: [
            required_number(area, "SourceX")?,
            required_number(area, "OffsetY")?,
        ],
        destination: [required_number(mask, "X")?, required_number(mask, "Y")?],
        radius: [
            required_number(mask, "SizeX")?,
            required_number(mask, "SizeY")?,
        ],
        feather: required_number(area, "Feather")?,
        opacity: required_number(area, "Opacity")?,
    };
    spot.validate()?;
    Ok(spot)
}

fn parse_retouch_info(info: Node<'_, '_>) -> Result<ParsedClones> {
    let mut result = ParsedClones::default();
    for (index, item) in sequence_items(info, "RetouchInfo")?.into_iter().enumerate() {
        ensure!(
            !item.children().any(|child| child.is_element()),
            "Expected Lightroom RetouchInfo item to contain text"
        );
        let spot = parse_legacy_clone(item.text().unwrap_or(""))
            .with_context(|| format!("Invalid Lightroom RetouchInfo item {}", index + 1))?;
        if let Some(spot) = spot {
            result.spots.push(spot);
        } else {
            result.skipped_non_clone += 1;
        }
    }
    Ok(result)
}

fn parse_legacy_clone(text: &str) -> Result<Option<CloneSpot>> {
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
    if !kind.eq_ignore_ascii_case("clone") {
        return Ok(None);
    }
    let read = |key| -> Result<f64> {
        number(
            fields
                .get(key)
                .with_context(|| format!("Missing Lightroom clone {key}"))?,
            key,
        )
    };
    let radius = read("radius")?;
    let spot = CloneSpot {
        source: [read("sourceX")?, read("sourceY")?],
        destination: [read("centerX")?, read("centerY")?],
        radius: [radius; 2],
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

    fn parse(body: &str) -> Result<ParsedClones> {
        let xml = format!(
            "<r:RDF xmlns:r=\"{RDF}\" xmlns:lr=\"{CRS}\"><r:Description>{body}</r:Description></r:RDF>"
        );
        let doc = Document::parse(&xml)?;
        parse_clones(doc.root_element())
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

    #[test]
    fn imports_modern_ellipse_and_ignores_duplicate_legacy_and_heals() {
        let parsed = parse(&format!(
            r#"<lr:RetouchAreas><r:Seq>
                <r:li lr:SpotType="heal"/>
                {MODERN_CLONE}
                <r:li><lr:SpotType>heal_patchmatch</lr:SpotType></r:li>
            </r:Seq></lr:RetouchAreas>
            <lr:RetouchInfo><r:Seq><r:li>{LEGACY_CLONE}</r:li></r:Seq></lr:RetouchInfo>"#,
        ))
        .unwrap();
        assert_eq!(parsed.skipped_non_clone, 2);
        assert_eq!(
            parsed.spots,
            vec![CloneSpot {
                source: [0.75, 0.6],
                destination: [0.2, 0.4],
                radius: [0.05, 0.06],
                feather: 0.1,
                opacity: 0.9,
            }]
        );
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
              <r:li>spotType = heal</r:li></r:Seq></lr:RetouchInfo>"
        ))
        .unwrap();
        assert_eq!(parsed.skipped_non_clone, 1);
        assert_eq!(parsed.spots.len(), 2);
        assert_eq!(parsed.spots[0].radius, [0.05; 2]);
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
    fn rejects_unsupported_or_malformed_modern_clone_masks() {
        for item in [
            MODERN_CLONE.replace("Mask/Ellipse", "Mask/Paint"),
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

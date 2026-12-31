use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use roxmltree::Node;

use crate::{
    embedded::update_settings_from_xmp,
    saved_patch::validate_saved_patch,
    scan::decoded_dimensions_from,
    settings::{
        PatchMask, PatchTransferFunction, RetouchMask, RetouchMode, RetouchOperation, RetouchSpot,
        SavedPatch,
    },
    tiff_xmp::BigTableReader,
};

use super::{
    should_replace,
    xmp::{
        document_property, number, optional_bool, optional_number, property, required,
        required_number, resource, sequence_items, structured_property,
    },
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RetouchMigration {
    pub imported_clones: usize,
    pub imported_heals: usize,
    pub imported_patches: usize,
    pub skipped_other: usize,
    pub updated: bool,
}

/// Import clones, heals and saved removal patches from the existing Lightroom XMP.
/// The source order is preserved across operation types. Empty or identical
/// imports leave the existing list intact.
pub fn migrate_lightroom_retouching(path: &Path, force: bool) -> Result<RetouchMigration> {
    let mut result = RetouchMigration::default();
    let updated = update_settings_from_xmp(path, |snapshot, rdf, settings| {
        let parsed = parse_retouch(rdf)?;
        for operation in &parsed.operations {
            match operation {
                RetouchOperation::Clone(_) => result.imported_clones += 1,
                RetouchOperation::Heal(_) => result.imported_heals += 1,
                RetouchOperation::Patch(_) => result.imported_patches += 1,
            }
        }
        result.skipped_other = parsed.skipped_other;
        let replace = should_replace(
            &settings.retouches,
            &parsed.operations,
            force,
            "retouch operations",
        )?;
        if let Some(canvas) = parsed.patch_canvas {
            ensure!(
                decoded_dimensions_from(snapshot)? == canvas,
                "Lightroom patch canvas does not match the decoded image dimensions"
            );
        }
        // Validate the existing binary tables before committing a reference to
        // them. No image bytes are rewritten by migration.
        let mut reader = None;
        for (index, operation) in parsed.operations.iter().enumerate() {
            if let RetouchOperation::Patch(patch) = operation {
                let context = || format!("Cannot import retouch patch {}", index + 1);
                let reader = match &mut reader {
                    Some(reader) => reader,
                    None => reader.insert(
                        BigTableReader::from_file(snapshot.try_clone()?).with_context(context)?,
                    ),
                };
                validate_saved_patch(reader, patch).with_context(context)?;
            }
        }
        if !replace {
            return Ok(false);
        }
        settings.retouches = parsed.operations;
        Ok(true)
    })?;
    result.updated = updated;
    Ok(result)
}

#[derive(Default)]
struct ParsedRetouch {
    operations: Vec<RetouchOperation>,
    skipped_other: usize,
    patch_canvas: Option<[u32; 2]>,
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

fn require_mask_number(node: Node<'_, '_>, name: &str, expected: f64) -> Result<()> {
    ensure!(
        optional_number(node, name, expected)? == expected,
        "Unsupported Lightroom retouch mask {name}"
    );
    Ok(())
}

fn require_mask_bool(node: Node<'_, '_>, name: &str, expected: bool) -> Result<()> {
    let error = "Unsupported Lightroom retouch mask";
    ensure!(
        optional_bool(node, name, error)?.unwrap_or(expected) == expected,
        "{error} {name}"
    );
    Ok(())
}

fn parse_retouch_areas(areas: Node<'_, '_>) -> Result<ParsedRetouch> {
    let mut result = ParsedRetouch::default();
    for (index, item) in sequence_items(areas, "RetouchAreas")?
        .into_iter()
        .enumerate()
    {
        let area = resource(item)?;
        let kind = required(area, "SpotType")?;
        let operation = if let Some(mode) = parse_mode(kind) {
            parse_retouch_area(area, mode)
        } else if kind.eq_ignore_ascii_case("heal_patchmatch")
            && (property(area, "pm_patch")?.is_some()
                || property(area, "pm_patch_mask")?.is_some()
                || property(area, "pm_mask_remap_info")?.is_some()
                || property(area, "pm_source_type")?.is_some()
                || property(area, "fill_method")? == Some("firefly"))
        {
            parse_saved_patch(area).and_then(|(patch, canvas)| {
                ensure!(
                    result
                        .patch_canvas
                        .is_none_or(|previous| previous == canvas),
                    "Lightroom patches use different source image dimensions"
                );
                result.patch_canvas = Some(canvas);
                Ok(RetouchOperation::Patch(patch))
            })
        } else {
            result.skipped_other += 1;
            continue;
        }
        .with_context(|| {
            format!(
                "Invalid Lightroom retouch in RetouchAreas item {}",
                index + 1
            )
        })?;
        result.operations.push(operation);
    }
    Ok(result)
}

fn retouch_mask_resource<'a, 'input>(area: Node<'a, 'input>) -> Result<Node<'a, 'input>> {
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
    Ok(mask)
}

fn parse_retouch_area(area: Node<'_, '_>, mode: RetouchMode) -> Result<RetouchOperation> {
    let mask = retouch_mask_resource(area)?;
    let feather = required_number(area, "Feather")?;
    let mask = match required(mask, "What")? {
        "Mask/Ellipse" => parse_ellipse(mask, Some(mode))?,
        "Mask/Paint" => parse_brush(mask, Some(feather))?,
        what => anyhow::bail!("Unsupported Lightroom retouch mask {what}"),
    };
    // Lightroom stores these positions on the uncropped, unrotated scanner
    // canvas, even when EXIF orientation is set. A brush's source anchor
    // corresponds to its first dab.
    let spot = RetouchSpot {
        source: [
            required_number(area, "SourceX")?,
            required_number(area, "OffsetY")?,
        ],
        mask,
        feather,
        opacity: required_number(area, "Opacity")?,
    };
    spot.validate()?;
    Ok(donor_operation(mode, spot))
}

fn donor_operation(mode: RetouchMode, spot: RetouchSpot) -> RetouchOperation {
    match mode {
        RetouchMode::Clone => RetouchOperation::Clone(spot),
        RetouchMode::Heal => RetouchOperation::Heal(spot),
    }
}

fn patch_remap(area: Node<'_, '_>, name: &str) -> Result<[f64; 2]> {
    let values = required(area, name)?
        .split(',')
        .map(|value| number(value.trim(), name))
        .collect::<Result<Vec<_>>>()?;
    let [min, max, encoded_min, encoded_max] = values.as_slice() else {
        anyhow::bail!("Invalid Lightroom patch {name}")
    };
    ensure!(
        *encoded_min == 0.0 && *encoded_max == 1.0,
        "Unsupported Lightroom patch output range in {name}"
    );
    Ok([*min, *max])
}

fn patch_coordinate(area: Node<'_, '_>, name: &str) -> Result<u32> {
    required(area, name)?
        .parse()
        .with_context(|| format!("Invalid Lightroom patch {name}"))
}

fn parse_saved_patch(area: Node<'_, '_>) -> Result<(SavedPatch, [u32; 2])> {
    ensure!(
        required(area, "pm_source_type")? == "full"
            && patch_coordinate(area, "pm_whole_image_left")? == 0
            && patch_coordinate(area, "pm_whole_image_top")? == 0,
        "Unsupported Lightroom patch coordinate space"
    );
    ensure!(
        required_number(area, "pm_black_level")? == 0.0,
        "Unsupported Lightroom patch black level"
    );
    let transfer_function = match required(area, "pm_gamma_type")? {
        "0" => PatchTransferFunction::Linear,
        "1" => PatchTransferFunction::Srgb,
        value => anyhow::bail!("Unsupported Lightroom patch transfer function {value}"),
    };
    let mask = if property(area, "pm_patch_mask")?.is_some()
        || property(area, "pm_mask_remap_info")?.is_some()
        || property(area, "fill_method")? == Some("firefly")
    {
        ensure!(
            patch_remap(area, "pm_mask_remap_info")? == [0.0, 1.0],
            "Unsupported Lightroom embedded patch mask remap"
        );
        PatchMask::Embedded {
            digest: required(area, "pm_patch_mask")?.to_ascii_uppercase(),
        }
    } else {
        parse_patch_geometry(area)?
    };
    let patch = SavedPatch {
        patch_digest: required(area, "pm_patch")?.to_ascii_uppercase(),
        mask,
        target: [
            patch_coordinate(area, "pm_target_left")?,
            patch_coordinate(area, "pm_target_top")?,
            patch_coordinate(area, "pm_target_right")?,
            patch_coordinate(area, "pm_target_bottom")?,
        ],
        linear_rgb_ranges: [
            patch_remap(area, "pm_remap_info_0")?,
            patch_remap(area, "pm_remap_info_1")?,
            patch_remap(area, "pm_remap_info_2")?,
        ],
        transfer_function,
        opacity: required_number(area, "Opacity")?,
    };
    // Bounds are in the uncropped scanner pixel space. The binary loader
    // also checks these bounds against the decoded scan and table dimensions.
    let canvas = [
        patch_coordinate(area, "pm_whole_image_right")?,
        patch_coordinate(area, "pm_whole_image_bottom")?,
    ];
    ensure!(
        patch.target[2] <= canvas[0] && patch.target[3] <= canvas[1],
        "Lightroom patch extends past its source image"
    );
    patch.validate()?;
    Ok((patch, canvas))
}

fn parse_patch_geometry(area: Node<'_, '_>) -> Result<PatchMask> {
    let mask = retouch_mask_resource(area)?;
    // The local Remove tool bakes feathering into the saved RGB patch. Keep
    // its original geometry for clipping the patch without a second blend.
    let geometry = match required(mask, "What")? {
        "Mask/Ellipse" => parse_ellipse(mask, None)?,
        "Mask/Paint" => parse_brush(mask, None)?,
        what => anyhow::bail!("Unsupported Lightroom patch mask {what}"),
    };
    Ok(PatchMask::Geometry { geometry })
}

fn parse_ellipse(mask: Node<'_, '_>, mode: Option<RetouchMode>) -> Result<RetouchMask> {
    require_mask_number(mask, "Alpha", 0.0)?;
    if mode.is_some() {
        require_mask_number(mask, "CenterValue", 1.0)?;
    } else if let Some(value) = property(mask, "CenterValue")? {
        ensure!(
            (0.0..=1.0).contains(&number(value, "CenterValue")?),
            "Invalid Lightroom retouch mask CenterValue"
        );
    }
    if let Some(value) = property(mask, "PerimeterValue")? {
        let value = number(value, "PerimeterValue")?;
        ensure!(
            match mode {
                Some(mode) => value == 0.0 || (mode == RetouchMode::Heal && value == 1.0),
                None => (0.0..=1.0).contains(&value),
            },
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

fn parse_brush(mask: Node<'_, '_>, feather: Option<f64>) -> Result<RetouchMask> {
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
                    (0.0..=1.0).contains(&rounded)
                        && feather.is_none_or(|feather| (rounded - feather).abs() <= 0.0001),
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
        let operation = parse_legacy_retouch(item.text().unwrap_or(""))
            .with_context(|| format!("Invalid Lightroom RetouchInfo item {}", index + 1))?;
        if let Some(operation) = operation {
            result.operations.push(operation);
        } else {
            result.skipped_other += 1;
        }
    }
    Ok(result)
}

fn parse_legacy_retouch(text: &str) -> Result<Option<RetouchOperation>> {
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
    Ok(Some(donor_operation(mode, spot)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lightroom::xmp::{CRS, RDF};
    use roxmltree::Document;

    fn parse(body: &str) -> Result<ParsedRetouch> {
        let xml = format!(
            "<r:RDF xmlns:r=\"{RDF}\" xmlns:lr=\"{CRS}\"><r:Description>{body}</r:Description></r:RDF>"
        );
        let doc = Document::parse(&xml)?;
        parse_retouch(doc.root_element())
    }

    fn donor(operation: &RetouchOperation) -> (&RetouchSpot, RetouchMode) {
        match operation {
            RetouchOperation::Clone(spot) => (spot, RetouchMode::Clone),
            RetouchOperation::Heal(spot) => (spot, RetouchMode::Heal),
            RetouchOperation::Patch(_) => panic!("Expected donor operation"),
        }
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

    const GENERATED: &str = r#"
        <r:li><r:Description lr:SpotType="heal_patchmatch" lr:fill_method="firefly"
            lr:Opacity="0.8" lr:pm_patch="BD49DCE7621F13CA0F983E5CCE5716C7"
            lr:pm_patch_mask="0F79552DC0A33B31E7DCDFA99A0153C8"
            lr:pm_remap_info_0="0.028946364,0.313939124,0.000000000,1.000000000"
            lr:pm_remap_info_1="0.008789197,0.115907528,0.000000000,1.000000000"
            lr:pm_remap_info_2="0.004791333,0.053604946,0.000000000,1.000000000"
            lr:pm_mask_remap_info="0.000000000,1.000000000,0.000000000,1.000000000"
            lr:pm_gamma_type="1" lr:pm_black_level="0" lr:pm_source_type="full"
            lr:pm_whole_image_top="0" lr:pm_whole_image_left="0"
            lr:pm_whole_image_bottom="3600" lr:pm_whole_image_right="5184"
            lr:pm_target_top="43" lr:pm_target_left="40"
            lr:pm_target_bottom="1684" lr:pm_target_right="1360">
            <lr:pm_patch_variations><r:Seq><r:li>AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA</r:li>
            </r:Seq></lr:pm_patch_variations>
        </r:Description></r:li>"#;

    const LOCAL_BRUSH: &str = r#"<r:li><r:Description lr:What="Mask/Paint"
        lr:MaskActive="true" lr:MaskInverted="false" lr:MaskValue="1"
        lr:MaskBlendMode="0" lr:Radius="0.00281" lr:Flow="1" lr:CenterWeight="0.5">
        <lr:Dabs><r:Seq><r:li>d 0.369 0.661</r:li><r:li>d 0.370 0.660</r:li></r:Seq></lr:Dabs>
        </r:Description></r:li>"#;

    const LOCAL_ELLIPSE: &str = r#"<r:li lr:What="Mask/Ellipse" lr:MaskActive="true"
        lr:MaskInverted="false" lr:MaskValue="1" lr:MaskBlendMode="0"
        lr:X="0.372" lr:Y="0.665" lr:SizeX="0.001873" lr:SizeY="0.001873"
        lr:Alpha="0" lr:CenterValue="1" lr:PerimeterValue="0"/>"#;

    fn local_patch(mask: &str) -> String {
        format!(
            r#"<r:li><r:Description lr:SpotType="heal_patchmatch"
            lr:Opacity="1" lr:pm_patch="f683a5c93b4c9f359a85dd150afa4d67"
            lr:pm_remap_info_0="0.127656981,0.201800570,0,1"
            lr:pm_remap_info_1="0.056473639,0.096116580,0,1"
            lr:pm_remap_info_2="0.029312581,0.057694361,0,1"
            lr:pm_gamma_type="1" lr:pm_black_level="0" lr:pm_source_type="full"
            lr:pm_whole_image_top="0" lr:pm_whole_image_left="0"
            lr:pm_whole_image_bottom="3600" lr:pm_whole_image_right="5184"
            lr:pm_target_top="2345" lr:pm_target_left="1900"
            lr:pm_target_bottom="2432" lr:pm_target_right="1954">
            <lr:Masks><r:Seq>{mask}</r:Seq></lr:Masks>
        </r:Description></r:li>"#
        )
    }

    #[test]
    fn saved_patches_preserve_selected_digest_remap_and_mixed_operation_order() {
        let brush = local_patch(LOCAL_BRUSH);
        let ellipse = local_patch(LOCAL_ELLIPSE);
        let parsed = parse(&format!(
            r#"<lr:RetouchAreas><r:Seq>
                {MODERN_HEAL_BRUSH}
                {GENERATED}
                <r:li lr:SpotType="heal_patchmatch"/>
                {brush}
                {MODERN_CLONE}
                {ellipse}
                {MODERN_HEAL_BRUSH}
            </r:Seq></lr:RetouchAreas>"#,
        ))
        .unwrap();
        assert_eq!(parsed.skipped_other, 1);
        assert_eq!(parsed.operations.len(), 6);
        assert!(matches!(parsed.operations[0], RetouchOperation::Heal(_)));
        assert_eq!(
            parsed.operations[1],
            RetouchOperation::Patch(SavedPatch {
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
                opacity: 0.8,
            })
        );
        let local = SavedPatch {
            patch_digest: "F683A5C93B4C9F359A85DD150AFA4D67".to_owned(),
            mask: PatchMask::Geometry {
                geometry: RetouchMask::Brush {
                    dabs: vec![[0.369, 0.661], [0.370, 0.660]],
                    radius: 0.00281,
                },
            },
            target: [1900, 2345, 1954, 2432],
            linear_rgb_ranges: [
                [0.127656981, 0.201800570],
                [0.056473639, 0.096116580],
                [0.029312581, 0.057694361],
            ],
            transfer_function: PatchTransferFunction::Srgb,
            opacity: 1.0,
        };
        assert_eq!(parsed.operations[2], RetouchOperation::Patch(local.clone()));
        assert!(matches!(parsed.operations[3], RetouchOperation::Clone(_)));
        assert_eq!(
            parsed.operations[4],
            RetouchOperation::Patch(SavedPatch {
                mask: PatchMask::Geometry {
                    geometry: RetouchMask::Ellipse {
                        destination: [0.372, 0.665],
                        radius: [0.001873; 2],
                    },
                },
                ..local
            })
        );
        assert!(matches!(parsed.operations[5], RetouchOperation::Heal(_)));
    }

    #[test]
    fn generated_patch_accepts_text_properties_and_linear_gamma() {
        let item = GENERATED.replace("lr:pm_gamma_type=\"1\"", "").replace(
            "<lr:pm_patch_variations>",
            "<lr:pm_gamma_type>0</lr:pm_gamma_type><lr:pm_patch_variations>",
        );
        let parsed = parse(&format!(
            "<lr:RetouchAreas><r:Seq>{item}</r:Seq></lr:RetouchAreas>"
        ))
        .unwrap();
        let RetouchOperation::Patch(patch) = &parsed.operations[0] else {
            panic!("Expected generated patch")
        };
        assert_eq!(patch.transfer_function, PatchTransferFunction::Linear);
    }

    #[test]
    fn local_patch_rejects_missing_or_unsupported_metadata() {
        let brush = local_patch(LOCAL_BRUSH);
        for item in [
            brush.replace("lr:pm_patch=\"f683a5c93b4c9f359a85dd150afa4d67\"", ""),
            brush.replace("lr:What=\"Mask/Paint\"", "lr:What=\"Mask/Unknown\""),
            brush.replace("lr:MaskInverted=\"false\"", "lr:MaskInverted=\"true\""),
            brush.replace("lr:Radius=\"0.00281\"", "lr:Radius=\"0\""),
            brush.replace("d 0.369 0.661", "invalid 0.369 0.661"),
            local_patch(""),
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
    fn generated_patch_rejects_missing_or_unsupported_metadata() {
        for item in [
            GENERATED.replace("lr:pm_patch_mask=\"0F79552DC0A33B31E7DCDFA99A0153C8\"", ""),
            GENERATED.replace("BD49DCE7621F13CA0F983E5CCE5716C7", "missing"),
            GENERATED.replace("lr:pm_gamma_type=\"1\"", "lr:pm_gamma_type=\"2\""),
            GENERATED.replace("lr:pm_black_level=\"0\"", "lr:pm_black_level=\"0.1\""),
            GENERATED.replace(
                "lr:pm_source_type=\"full\"",
                "lr:pm_source_type=\"preview\"",
            ),
            GENERATED.replace("lr:pm_target_right=\"1360\"", "lr:pm_target_right=\"6000\""),
            GENERATED.replace("lr:pm_target_right=\"1360\"", "lr:pm_target_right=\"20\""),
            GENERATED.replace("0.313939124,0.000000000", "0.313939124,0.300000000"),
            GENERATED.replace("0.028946364,0.313939124", "0.5,0.3"),
            GENERATED.replace(
                "0.000000000,1.000000000,0.000000000,1.000000000",
                "0.100000000,1.000000000,0.000000000,1.000000000",
            ),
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
    fn clone_import_ignores_duplicate_legacy_and_removals_without_saved_patches() {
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
            parsed.operations,
            vec![RetouchOperation::Clone(RetouchSpot {
                source: [0.75, 0.6],
                mask: RetouchMask::Ellipse {
                    destination: [0.2, 0.4],
                    radius: [0.05, 0.06],
                },
                feather: 0.1,
                opacity: 0.9,
            })]
        );
    }

    #[test]
    fn preserves_cross_type_order_and_skips_removals_without_saved_patches() {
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
                .operations
                .iter()
                .map(|operation| donor(operation).1)
                .collect::<Vec<_>>(),
            vec![
                RetouchMode::Heal,
                RetouchMode::Clone,
                RetouchMode::Heal,
                RetouchMode::Clone
            ]
        );
        assert_eq!(
            parsed.operations[0],
            RetouchOperation::Heal(RetouchSpot {
                source: [0.75, 0.6],
                mask: RetouchMask::Brush {
                    dabs: vec![[0.457493, 0.364092], [0.456942, 0.364983]],
                    radius: 0.005508,
                },
                feather: 0.766091,
                opacity: 1.0,
            })
        );
        assert_eq!(
            donor(&parsed.operations[3]).0.mask,
            donor(&parsed.operations[0]).0.mask
        );
        assert!(matches!(
            &donor(&parsed.operations[1]).0.mask,
            RetouchMask::Ellipse { .. }
        ));
        assert!(matches!(
            &donor(&parsed.operations[2]).0.mask,
            RetouchMask::Ellipse { .. }
        ));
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
            parsed.operations,
            parse(&format!(
                "<lr:RetouchAreas><r:Seq>{MODERN_CLONE}</r:Seq></lr:RetouchAreas>"
            ))
            .unwrap()
            .operations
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
        assert_eq!(parsed.operations.len(), 2);
        assert_eq!(
            donor(&parsed.operations[0]).0.mask,
            RetouchMask::Ellipse {
                destination: [0.2, 0.4],
                radius: [0.05; 2]
            }
        );
        assert_eq!(donor(&parsed.operations[0]).0.feather, 0.0);
        assert_eq!(donor(&parsed.operations[0]).0.opacity, 1.0);
        assert_eq!(donor(&parsed.operations[1]).0.feather, 0.2);
        assert_eq!(donor(&parsed.operations[1]).0.opacity, 0.5);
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
                .operations
                .iter()
                .map(|operation| donor(operation).1)
                .collect::<Vec<_>>(),
            vec![RetouchMode::Heal, RetouchMode::Clone, RetouchMode::Heal]
        );
        assert_eq!(
            parsed.operations[0],
            RetouchOperation::Heal(RetouchSpot {
                source: [0.75, 0.6],
                mask: RetouchMask::Ellipse {
                    destination: [0.2, 0.4],
                    radius: [0.05; 2],
                },
                opacity: 0.8,
                feather: 0.4,
            })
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
        assert!(parsed.operations.is_empty());
        assert!(parse("").unwrap().operations.is_empty());
    }
}

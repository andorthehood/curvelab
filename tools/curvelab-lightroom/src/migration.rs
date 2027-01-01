//! Import Lightroom's stored edits into CurveLab's embedded settings.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use dng_tiff::BigTableReader;
use lightroom::{parse_gradients, parse_retouch};

use crate::{
    dng::decoded_dimensions_from, embedded::update_settings_from_xmp,
    saved_patch::validate_saved_patch,
};
use model::settings::{GradientMask, RetouchOperation};

fn should_replace<T: PartialEq>(
    existing: &[T],
    imported: &[T],
    force: bool,
    edits: &str,
) -> Result<bool> {
    if imported.is_empty() || imported == existing {
        return Ok(false);
    }
    ensure!(
        force || existing.is_empty(),
        "CurveLab settings already contain different {edits}; use --force to replace them"
    );
    Ok(true)
}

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
        if !should_replace(&settings.gradients, &parsed.gradients, force, "gradients")? {
            return Ok(false);
        }
        settings.gradients = parsed.gradients;
        Ok(true)
    })?;
    result.updated = updated;
    Ok(result)
}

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

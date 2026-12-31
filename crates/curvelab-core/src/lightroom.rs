//! Import Lightroom's stored edits into CurveLab's embedded settings.

mod gradients;
mod retouching;
mod xmp;

pub use gradients::{GradientMigration, migrate_lightroom_gradients};
pub use retouching::{RetouchMigration, migrate_lightroom_retouching};

use anyhow::{Result, ensure};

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

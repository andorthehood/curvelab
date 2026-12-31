use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use curvelab_core::lightroom::migrate_lightroom_gradients;

#[derive(Args)]
pub(super) struct MigrateLightroomGradientsArgs {
    /// DNG containing Lightroom gradient metadata and CurveLab settings.
    dng: PathBuf,
    /// Replace the existing gradient list if it differs.
    #[arg(long)]
    force: bool,
}

pub(super) fn run(args: MigrateLightroomGradientsArgs) -> Result<()> {
    let result = migrate_lightroom_gradients(&args.dng, args.force)?;
    println!("Lightroom linear gradients: {}", result.imported_linear);
    println!("Lightroom radial gradients: {}", result.imported_radial);
    if result.updated {
        println!("Gradient settings embedded in: {}", args.dng.display());
    } else if result.imported_linear > 0 || result.imported_radial > 0 {
        println!("Gradient settings are already up to date.");
    } else {
        println!("No supported Lightroom exposure gradients found.");
    }
    if result.skipped_other > 0 {
        println!(
            "Skipped unsupported or inactive Lightroom mask groups: {}",
            result.skipped_other
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Cli, Command};
    use super::*;
    use clap::Parser;

    #[test]
    fn migration_accepts_a_dng_and_optional_force() {
        let cli =
            Cli::try_parse_from(["curvelab", "migrate-lightroom-gradients", "scan.dng"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::MigrateLightroomGradients(MigrateLightroomGradientsArgs { force: false, .. })
        ));
        let cli = Cli::try_parse_from([
            "curvelab",
            "migrate-lightroom-gradients",
            "scan.dng",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::MigrateLightroomGradients(MigrateLightroomGradientsArgs { force: true, .. })
        ));
        assert!(
            Cli::try_parse_from([
                "curvelab",
                "migrate-lightroom-gradients",
                "scan.dng",
                "scan.json",
            ])
            .is_err()
        );
    }
}

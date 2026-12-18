use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use curvelab::lightroom::migrate_lightroom_retouching;

#[derive(Args)]
pub(super) struct MigrateLightroomRetouchingArgs {
    /// DNG containing Lightroom retouch metadata and CurveLab settings.
    dng: PathBuf,
    /// Replace the existing retouch list if it differs.
    #[arg(long)]
    force: bool,
}

pub(super) fn run(args: MigrateLightroomRetouchingArgs) -> Result<()> {
    let result = migrate_lightroom_retouching(&args.dng, args.force)?;
    println!("Lightroom clone spots: {}", result.imported_clones);
    println!("Lightroom heal spots: {}", result.imported_heals);
    println!(
        "Lightroom generated removals: {}",
        result.imported_generated
    );
    if result.updated {
        println!("Retouch settings embedded in: {}", args.dng.display());
    } else if result.imported_clones > 0
        || result.imported_heals > 0
        || result.imported_generated > 0
    {
        println!("Retouch settings are already up to date.");
    } else {
        println!("No supported Lightroom retouching found.");
    }
    if result.skipped_other > 0 {
        println!(
            "Skipped other Lightroom retouch operations: {}",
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
            Cli::try_parse_from(["curvelab", "migrate-lightroom-retouching", "scan.dng"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::MigrateLightroomRetouching(MigrateLightroomRetouchingArgs {
                force: false,
                ..
            })
        ));
        let cli = Cli::try_parse_from([
            "curvelab",
            "migrate-lightroom-retouching",
            "scan.dng",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::MigrateLightroomRetouching(MigrateLightroomRetouchingArgs { force: true, .. })
        ));
        assert!(
            Cli::try_parse_from([
                "curvelab",
                "migrate-lightroom-retouching",
                "scan.dng",
                "scan.json"
            ])
            .is_err()
        );
    }
}

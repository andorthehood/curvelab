use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use curvelab::lightroom::migrate_clones;

#[derive(Args)]
pub(super) struct MigrateClonesArgs {
    /// DNG containing Lightroom retouch metadata and CurveLab settings.
    dng: PathBuf,
    /// Replace existing CurveLab clone spots if they differ.
    #[arg(long)]
    force: bool,
}

pub(super) fn run(args: MigrateClonesArgs) -> Result<()> {
    let result = migrate_clones(&args.dng, args.force)?;
    if result.imported == 0 {
        println!("No Lightroom clone spots found.");
    } else {
        println!("Lightroom clone spots: {}", result.imported);
        if result.updated {
            println!("Clone settings embedded in: {}", args.dng.display());
        } else {
            println!("Clone settings are already up to date.");
        }
    }
    if result.skipped_non_clone > 0 {
        println!(
            "Skipped other Lightroom retouch operations: {}",
            result.skipped_non_clone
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
    fn migrate_clones_accepts_a_dng_and_optional_force() {
        let cli = Cli::try_parse_from(["curvelab", "migrate-clones", "scan.dng"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::MigrateClones(MigrateClonesArgs { force: false, .. })
        ));
        let cli =
            Cli::try_parse_from(["curvelab", "migrate-clones", "scan.dng", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::MigrateClones(MigrateClonesArgs { force: true, .. })
        ));
        assert!(
            Cli::try_parse_from(["curvelab", "migrate-clones", "scan.dng", "scan.json"]).is_err()
        );
    }
}

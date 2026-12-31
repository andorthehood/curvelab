use std::{
    io::{self, Read},
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use curvelab_core::{
    embedded::{has_settings, write_settings},
    settings::Settings,
};

#[derive(Args)]
pub(super) struct SetArgs {
    /// Linear DNG to receive the settings.
    dng: PathBuf,
    /// Replace existing embedded CurveLab settings.
    #[arg(long)]
    force: bool,
}

pub(super) fn run(args: SetArgs) -> Result<()> {
    ensure!(
        args.force || !has_settings(&args.dng)?,
        "{} already contains CurveLab settings; use --force to replace them",
        args.dng.display()
    );
    let mut json = String::new();
    io::stdin()
        .read_to_string(&mut json)
        .context("Could not read CurveLab settings from standard input")?;
    let settings = Settings::from_json(&json)?;
    write_settings(&args.dng, &settings, args.force)?;
    println!("Settings embedded in: {}", args.dng.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Cli, Command};
    use super::*;
    use clap::Parser;

    #[test]
    fn inspect_and_set_work_with_a_dng_path() {
        assert!(Cli::try_parse_from(["curvelab", "inspect", "scan.dng"]).is_ok());
        let cli = Cli::try_parse_from(["curvelab", "set", "scan.dng", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Set(SetArgs { force: true, .. })
        ));
        assert!(Cli::try_parse_from(["curvelab", "set", "scan.dng", "scan.json"]).is_err());
    }
}

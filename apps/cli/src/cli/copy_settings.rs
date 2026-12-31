use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use curvelab_core::embedded::copy_settings;

#[derive(Args)]
pub(super) struct CopySettingsArgs {
    /// DNG containing the settings to copy.
    source: PathBuf,
    /// DNG to receive the selected settings.
    destination: PathBuf,
    /// Comma-separated settings keys or dot-separated object paths (repeatable).
    #[arg(long, value_delimiter = ',', default_value = "color")]
    keys: Vec<String>,
    /// Replace different existing values in the selected destination settings.
    #[arg(long)]
    force: bool,
}

pub(super) fn run(args: CopySettingsArgs) -> Result<()> {
    if copy_settings(&args.source, &args.destination, &args.keys, args.force)? {
        println!("Settings copied to: {}", args.destination.display());
    } else {
        println!(
            "Selected settings are already up to date in: {}",
            args.destination.display()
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
    fn copy_settings_defaults_to_color() {
        let cli = Cli::try_parse_from(["curvelab", "copy-settings", "from.dng", "to.dng"]).unwrap();
        let Command::CopySettings(args) = cli.command else {
            panic!("Expected copy-settings command");
        };
        assert_eq!(args.source, PathBuf::from("from.dng"));
        assert_eq!(args.destination, PathBuf::from("to.dng"));
        assert_eq!(args.keys, ["color"]);
        assert!(!args.force);
    }

    #[test]
    fn copy_settings_accepts_repeated_and_comma_separated_keys() {
        let cli = Cli::try_parse_from([
            "curvelab",
            "copy-settings",
            "from.dng",
            "to.dng",
            "--keys",
            "color.curves,geometry.crop",
            "--keys",
            "color.transform.input_adjustment_matrix",
            "--force",
        ])
        .unwrap();
        let Command::CopySettings(args) = cli.command else {
            panic!("Expected copy-settings command");
        };
        assert_eq!(
            args.keys,
            [
                "color.curves",
                "geometry.crop",
                "color.transform.input_adjustment_matrix"
            ]
        );
        assert!(args.force);
        assert!(Cli::try_parse_from(["curvelab", "copy-settings", "from.dng"]).is_err());
        assert!(
            Cli::try_parse_from(["curvelab", "copy-settings", "from.dng", "to.dng", "--keys"])
                .is_err()
        );
    }
}

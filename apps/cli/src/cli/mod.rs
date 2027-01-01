mod copy_settings;
mod fit;
mod inspect;
mod output;
mod render;
mod set;

use anyhow::Result;
use clap::{Parser, Subcommand};
use copy_settings::CopySettingsArgs;
use fit::FitArgs;
use inspect::InspectArgs;
use render::RenderArgs;
use set::SetArgs;

#[derive(Parser)]
#[command(
    version,
    about = "Fit editable tone curves from linear DNGs and reference JPEGs"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Align the images, fit curves, embed the settings in the DNG and render a new JPEG.
    Fit(FitArgs),
    /// Render a DNG using its embedded settings.
    Render(RenderArgs),
    /// Print a DNG's embedded settings as JSON.
    Inspect(InspectArgs),
    /// Write settings from JSON on standard input into a DNG.
    Set(SetArgs),
    /// Copy selected embedded settings from one DNG to another.
    CopySettings(CopySettingsArgs),
}

pub(crate) fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Fit(args) => fit::run(args),
        Command::Render(args) => render::run(args),
        Command::Inspect(args) => inspect::run(args),
        Command::Set(args) => set::run(args),
        Command::CopySettings(args) => copy_settings::run(args),
    }
}

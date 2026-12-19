mod copy_settings;
mod fit;
mod inspect;
mod migrate_lightroom_gradients;
mod migrate_lightroom_retouching;
mod output;
mod render;
mod set;

use anyhow::Result;
use clap::{Parser, Subcommand};
use copy_settings::CopySettingsArgs;
use fit::FitArgs;
use inspect::InspectArgs;
use migrate_lightroom_gradients::MigrateLightroomGradientsArgs;
use migrate_lightroom_retouching::MigrateLightroomRetouchingArgs;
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
    /// Render a scan using its embedded settings.
    Render(RenderArgs),
    /// Print a DNG's embedded settings as JSON.
    Inspect(InspectArgs),
    /// Write settings from JSON on standard input into a DNG.
    Set(SetArgs),
    /// Copy selected embedded settings from one DNG to another.
    CopySettings(CopySettingsArgs),
    /// Import Lightroom clones, heals and removal patches into the embedded CurveLab settings.
    MigrateLightroomRetouching(MigrateLightroomRetouchingArgs),
    /// Import Lightroom linear and radial exposure gradients into the embedded settings.
    MigrateLightroomGradients(MigrateLightroomGradientsArgs),
}

pub(crate) fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Fit(args) => fit::run(args),
        Command::Render(args) => render::run(args),
        Command::Inspect(args) => inspect::run(args),
        Command::Set(args) => set::run(args),
        Command::CopySettings(args) => copy_settings::run(args),
        Command::MigrateLightroomRetouching(args) => migrate_lightroom_retouching::run(args),
        Command::MigrateLightroomGradients(args) => migrate_lightroom_gradients::run(args),
    }
}

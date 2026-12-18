mod fit;
mod inspect;
mod migrate_lightroom_retouching;
mod output;
mod render;
mod set;

use anyhow::Result;
use clap::{Parser, Subcommand};
use fit::FitArgs;
use inspect::InspectArgs;
use migrate_lightroom_retouching::MigrateLightroomRetouchingArgs;
use render::RenderArgs;
use set::SetArgs;

#[derive(Parser)]
#[command(
    version,
    about = "Fit editable RGB curves from film scanner DNGs and reference JPEGs"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Fit curves, embed the settings in the DNG and render a new JPEG.
    Fit(FitArgs),
    /// Render a scan using its embedded settings.
    Render(RenderArgs),
    /// Print a DNG's embedded settings as JSON.
    Inspect(InspectArgs),
    /// Write settings from JSON on standard input into a DNG.
    Set(SetArgs),
    /// Import Lightroom clones, heals and generated removals into the embedded CurveLab settings.
    MigrateLightroomRetouching(MigrateLightroomRetouchingArgs),
}

pub(crate) fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Fit(args) => fit::run(args),
        Command::Render(args) => render::run(args),
        Command::Inspect(args) => inspect::run(args),
        Command::Set(args) => set::run(args),
        Command::MigrateLightroomRetouching(args) => migrate_lightroom_retouching::run(args),
    }
}

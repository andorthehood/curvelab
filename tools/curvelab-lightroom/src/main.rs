mod gradients;
mod retouching;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Import Lightroom clones, heals and removal patches.
    Retouching(retouching::RetouchingArgs),
    /// Import Lightroom linear and radial exposure gradients.
    Gradients(gradients::GradientsArgs),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Retouching(args) => retouching::run(args),
        Command::Gradients(args) => gradients::run(args),
    }
}

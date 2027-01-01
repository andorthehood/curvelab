use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Args;
use curvelab_core::{dng::load_dng, embedded::read_settings, renderer::render};

use super::output::{OutputArgs, check_output, publish_jpeg, stage_jpeg};

#[derive(Args)]
pub(super) struct RenderArgs {
    /// Original linear DNG (RGB or monochrome).
    dng: PathBuf,
    #[command(flatten)]
    options: OutputArgs,
}

pub(super) fn run(args: RenderArgs) -> Result<()> {
    let output_path = args
        .options
        .output
        .unwrap_or_else(|| args.dng.with_extension("matched.jpg"));
    let destination = check_output(&[&args.dng], &output_path, args.options.force)?;
    let settings = read_settings(&args.dng)?;
    let source = load_dng(&args.dng).context("Cannot load the linear DNG")?;
    let image = render(source, &settings, Some(&args.dng))?;
    let staged = stage_jpeg(&destination, &image, args.options.quality)?;
    publish_jpeg(staged, &destination, args.options.force)?;
    println!(
        "JPEG: {} ({} × {})",
        output_path.display(),
        image.width(),
        image.height()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::Cli;
    use clap::Parser;

    #[test]
    fn render_only_accepts_a_dng_path() {
        assert!(Cli::try_parse_from(["curvelab", "render", "input.dng"]).is_ok());
        assert!(Cli::try_parse_from(["curvelab", "render", "input.dng", "input.json"]).is_err());
    }
}

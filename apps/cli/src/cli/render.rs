use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use curvelab_core::{embedded::read_settings, renderer::prepare_image_with_report};

use super::output::{
    OutputArgs, check_output, decode_input, publish_jpeg, stage_render, with_diagnostics,
};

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
    with_diagnostics(
        args.options.debug_dir.as_deref(),
        &destination,
        |mut report| {
            let settings = read_settings(&args.dng)?;
            let source = decode_input(&args.dng, report.as_deref_mut())?;
            let source = prepare_image_with_report(
                source,
                &settings,
                Some(&args.dng),
                report.as_deref_mut(),
            )?;
            let (staged, (width, height)) = stage_render(
                &source,
                &settings,
                &destination,
                args.options.quality,
                report,
            )?;
            publish_jpeg(staged, &destination, args.options.force)?;
            println!("JPEG: {} ({width} × {height})", output_path.display());
            Ok(())
        },
    )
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

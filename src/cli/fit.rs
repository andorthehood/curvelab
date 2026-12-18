use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::Args;
use curvelab::{
    color::ColorTransform,
    embedded::{has_settings, read_settings, write_settings},
    fitting::{DEFAULT_CONTROL_POINT_TOLERANCE, FitMethod, fit_curves_with_tolerance},
    geometry::{apply_geometry, validate_geometry},
    jpeg::load_reference,
    registration::estimate_geometry,
    renderer::{prepare_scan, render_curves},
    scan::load_dng,
    settings::{CurveSet, Settings},
};

use super::output::{OutputArgs, check_output, publish_jpeg, stage_jpeg};

#[derive(Args)]
pub(super) struct FitArgs {
    /// Original linear DNG (RGB or monochrome).
    dng: PathBuf,
    /// Reference JPEG.
    reference: PathBuf,
    /// Number of initial fitted samples per curve.
    #[arg(long, default_value_t = 65)]
    points: usize,
    /// Optional maximum saved anchors per channel (0 retains all sampled points).
    #[arg(long)]
    max_control_points: Option<usize>,
    /// Maximum absolute RGB channel difference in the fitting preview (0–255).
    #[arg(long, default_value_t = DEFAULT_CONTROL_POINT_TOLERANCE)]
    control_point_tolerance: u8,
    /// Fraction to exclude from scan edges during fitting.
    #[arg(long, default_value_t = 0.0)]
    trim: f64,
    /// Skip registration for already-aligned full-frame images.
    #[arg(long, conflicts_with_all = ["rotation", "crop"])]
    already_aligned: bool,
    /// Fitting algorithm.
    #[arg(long, value_enum, default_value = "paired")]
    method: FitMethod,
    /// Manual rotation in degrees counterclockwise.
    #[arg(long, allow_hyphen_values = true)]
    rotation: Option<f64>,
    /// Manual crop in normalized coordinates of the rotated scan.
    #[arg(long, num_args = 4, value_names = ["LEFT", "TOP", "RIGHT", "BOTTOM"])]
    crop: Option<Vec<f64>>,
    /// Refit curves with the embedded retouch operations and gradients, keeping them in the DNG.
    #[arg(long, requires = "force")]
    preserve_edits: bool,
    #[command(flatten)]
    options: OutputArgs,
}

pub(super) fn run(args: FitArgs) -> Result<()> {
    ensure!(
        (2..=1024).contains(&args.points),
        "--points must be between 2 and 1024"
    );
    ensure!(
        args.max_control_points != Some(1),
        "--max-control-points must be 0 or at least 2"
    );
    ensure!(
        (0.0..0.5).contains(&args.trim),
        "--trim must be at least 0 and less than 0.5"
    );
    let output_path = args
        .options
        .output
        .unwrap_or_else(|| args.dng.with_extension("matched.jpg"));
    let destination = check_output(
        &[&args.dng, &args.reference],
        &output_path,
        args.options.force,
    )?;
    ensure!(
        args.options.force || !has_settings(&args.dng)?,
        "{} already contains CurveLab settings; use --force to replace them",
        args.dng.display()
    );
    let mut existing = if args.preserve_edits {
        Some(read_settings(&args.dng).context("Cannot refit without current CurveLab settings")?)
    } else {
        None
    };
    let manual = if args.already_aligned || args.rotation.is_some() || args.crop.is_some() {
        let rotation = args.rotation.unwrap_or(0.0);
        let crop = args
            .crop
            .map(|bounds| bounds.try_into().expect("Four crop values from CLI"))
            .unwrap_or([0.0, 0.0, 1.0, 1.0]);
        validate_geometry(rotation, crop)?;
        Some((rotation, crop))
    } else {
        None
    };
    let scan = load_dng(&args.dng).context("Cannot load the linear DNG")?;
    let reference = load_reference(&args.reference).context("Cannot load the reference JPEG")?;
    let (rotation, crop) = match (manual, existing.as_ref()) {
        (Some(geometry), _) => geometry,
        (None, Some(settings)) => (settings.rotation, settings.crop),
        (None, None) => estimate_geometry(&scan, &reference)?,
    };
    let scan = if let Some(settings) = existing.as_mut() {
        settings.rotation = rotation;
        settings.crop = crop;
        prepare_scan(&scan, settings, Some(&args.dng))?
    } else {
        apply_geometry(&scan, rotation, crop)?
    };
    let method = args.method;
    let curves = fit_curves_with_tolerance(
        &scan,
        &reference,
        args.points,
        args.trim,
        args.max_control_points,
        method,
        args.control_point_tolerance,
    )?;
    let mut settings = Settings::new(rotation, crop, ColorTransform::prophoto(), curves);
    if let Some(existing) = existing {
        settings.retouches = existing.retouches;
        settings.gradients = existing.gradients;
    }
    let image = render_curves(&scan, &settings)?;
    let staged = stage_jpeg(&destination, &image, args.options.quality)?;
    write_settings(&args.dng, &settings, args.options.force)?;
    publish_jpeg(staged, &destination, args.options.force)
        .context("Settings were embedded successfully; JPEG export failed. Use render to retry.")?;
    println!("Rotation: {rotation:.3}°, crop: {crop:?}");
    println!(
        "Curve fit: {}",
        match method {
            FitMethod::Paired => "paired",
            FitMethod::Optimize => "optimize",
        }
    );
    println!("Working space: ProPhoto RGB");
    match &settings.curves {
        CurveSet::Rgb { red, green, blue } => println!(
            "Control points: red {}, green {}, blue {}",
            red.len(),
            green.len(),
            blue.len()
        ),
        CurveSet::Monochrome { gray } => println!("Control points: gray {}", gray.len()),
    }
    println!("Settings embedded in: {}", args.dng.display());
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
    use super::super::{Cli, Command};
    use super::*;
    use clap::Parser;

    #[test]
    fn fit_has_no_settings_output_argument() {
        assert!(Cli::try_parse_from(["curvelab", "fit", "scan.dng", "reference.jpg"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "curvelab",
                "fit",
                "scan.dng",
                "reference.jpg",
                "--curves",
                "scan.json"
            ])
            .is_err()
        );
    }

    #[test]
    fn fitting_requires_alignment_and_defaults_to_paired() {
        let cli = Cli::try_parse_from(["curvelab", "fit", "scan.dng", "reference.jpg"]).unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(args.method, FitMethod::Paired);
        assert!(!args.already_aligned);

        let cli = Cli::try_parse_from([
            "curvelab",
            "fit",
            "scan.dng",
            "reference.jpg",
            "--already-aligned",
        ])
        .unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(args.method, FitMethod::Paired);
        assert!(args.already_aligned);

        for invalid in [
            vec!["--no-align"],
            vec!["--method", "histogram"],
            vec!["--already-aligned", "--rotation", "90"],
            vec!["--already-aligned", "--crop", "0", "0", "1", "1"],
        ] {
            let mut command = vec!["curvelab", "fit", "scan.dng", "reference.jpg"];
            command.extend(invalid);
            assert!(Cli::try_parse_from(command).is_err());
        }
    }

    #[test]
    fn preserve_edits_requires_force_and_is_explicit() {
        assert!(
            Cli::try_parse_from([
                "curvelab",
                "fit",
                "scan.dng",
                "reference.jpg",
                "--preserve-edits"
            ])
            .is_err()
        );
        let cli = Cli::try_parse_from([
            "curvelab",
            "fit",
            "scan.dng",
            "reference.jpg",
            "--force",
            "--preserve-edits",
        ])
        .unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command")
        };
        assert!(args.preserve_edits);
        let cli = Cli::try_parse_from(["curvelab", "fit", "scan.dng", "reference.jpg", "--force"])
            .unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command")
        };
        assert!(!args.preserve_edits);
    }

    #[test]
    fn fit_uses_adaptive_points_without_a_fixed_ceiling_by_default() {
        let cli = Cli::try_parse_from(["curvelab", "fit", "scan.dng", "reference.jpg"]).unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(args.max_control_points, None);
        assert_eq!(
            args.control_point_tolerance,
            DEFAULT_CONTROL_POINT_TOLERANCE
        );

        let cli = Cli::try_parse_from([
            "curvelab",
            "fit",
            "scan.dng",
            "reference.jpg",
            "--max-control-points",
            "12",
            "--control-point-tolerance",
            "8",
        ])
        .unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(args.max_control_points, Some(12));
        assert_eq!(args.control_point_tolerance, 8);
    }
}

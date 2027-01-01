use std::{path::PathBuf, time::Instant};

use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use curvelab_core::{
    embedded::{has_settings, read_settings, write_settings},
    fitting::{DEFAULT_CONTROL_POINT_TOLERANCE, DEFAULT_DOWNSAMPLE, FitOptions, fit},
    geometry::apply_geometry,
    jpeg::load_reference,
    registration::estimate_geometry,
    renderer::{prepare_image, render_curves},
};
use model::{
    color::{ColorTransform, WorkingColorSpace},
    settings::{CurveSet, Settings},
};

use super::output::{
    OutputArgs, check_output, decode_input, publish_jpeg, stage_jpeg, with_diagnostics,
};

#[derive(Clone, Copy, ValueEnum)]
enum ColorSpaceArg {
    #[value(name = "prophoto-rgb")]
    ProPhotoRgb,
    AdobeRgb,
    DisplayP3,
    Rec2020,
    LinearSrgb,
}

impl From<ColorSpaceArg> for WorkingColorSpace {
    fn from(space: ColorSpaceArg) -> Self {
        match space {
            ColorSpaceArg::ProPhotoRgb => Self::ProPhotoRgb,
            ColorSpaceArg::AdobeRgb => Self::AdobeRgb,
            ColorSpaceArg::DisplayP3 => Self::DisplayP3,
            ColorSpaceArg::Rec2020 => Self::Rec2020,
            ColorSpaceArg::LinearSrgb => Self::LinearSrgb,
        }
    }
}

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
    /// Fraction to exclude from both aligned images' edges during fitting.
    #[arg(long, default_value_t = 0.0)]
    trim: f64,
    /// Working color space for the fitted curves.
    #[arg(long, value_enum, default_value = "prophoto-rgb")]
    working_color_space: ColorSpaceArg,
    /// Optimizer sampling downsampling factor (1 uses native resolution, 2 halves both dimensions).
    #[arg(long, default_value_t = DEFAULT_DOWNSAMPLE)]
    downsample: f64,
    /// Refit curves with the embedded retouch operations and gradients, keeping them in the DNG.
    #[arg(long, requires = "force")]
    preserve_edits: bool,
    #[command(flatten)]
    options: OutputArgs,
}

pub(super) fn run(args: FitArgs) -> Result<()> {
    let fit_options = FitOptions {
        points: args.points,
        trim: args.trim,
        max_control_points: args.max_control_points,
        tolerance: args.control_point_tolerance,
        downsample: args.downsample,
        color_transform: ColorTransform::new(args.working_color_space.into()),
    };
    fit_options.validate()?;
    let output_path = args
        .options
        .output
        .unwrap_or_else(|| args.dng.with_extension("matched.jpg"));
    let destination = check_output(
        &[&args.dng, &args.reference],
        &output_path,
        args.options.force,
    )?;
    with_diagnostics(
        args.options.debug_dir.as_deref(),
        &destination,
        |mut report| {
            ensure!(
                args.options.force || !has_settings(&args.dng)?,
                "{} already contains CurveLab settings; use --force to replace them",
                args.dng.display()
            );
            let mut existing = if args.preserve_edits {
                Some(
                    read_settings(&args.dng)
                        .context("Cannot refit without current CurveLab settings")?,
                )
            } else {
                None
            };
            let source = decode_input(&args.dng, report.as_deref_mut())?;
            let start = Instant::now();
            let reference =
                load_reference(&args.reference).context("Cannot load the reference JPEG")?;
            if let Some(report) = report.as_deref_mut() {
                report.timing("reference_decoding", start);
            }
            let start = Instant::now();
            let (rotation, crop) = estimate_geometry(&source, &reference, report.as_deref_mut())?;
            if let Some(report) = report.as_deref_mut() {
                report.timing("alignment", start);
            }
            let source = if let Some(settings) = existing.as_mut() {
                settings.geometry.rotation = rotation;
                settings.geometry.crop = crop;
                prepare_image(source, settings, Some(&args.dng), report.as_deref_mut())?
            } else {
                let start = Instant::now();
                let aligned = apply_geometry(source, rotation, crop)?;
                if let Some(report) = report.as_deref_mut() {
                    report.timing("geometry", start);
                }
                aligned
            };
            let start = Instant::now();
            let (curves, color_transform) =
                fit(&source, &reference, &fit_options, report.as_deref_mut())?;
            if let Some(report) = report.as_deref_mut() {
                report.timing("fitting", start);
            }
            let mut settings = Settings::new(rotation, crop, color_transform, curves);
            if let Some(existing) = existing {
                settings.retouches = existing.retouches;
                settings.gradients = existing.gradients;
            }
            let image = render_curves(&source, &settings, report.as_deref_mut())?;
            let (width, height) = image.dimensions();
            let staged = stage_jpeg(
                &destination,
                &image,
                args.options.quality,
                report.as_deref_mut(),
            )?;
            let start = Instant::now();
            write_settings(&args.dng, &settings, args.options.force)?;
            if let Some(report) = report {
                report.timing("embedding", start);
            }
            publish_jpeg(staged, &destination, args.options.force).context(
                "Settings were embedded successfully; JPEG export failed. Use render to retry.",
            )?;
            println!("Rotation: {rotation:.3}°, crop: {crop:?}");
            println!("Optimizer downsampling factor: {}", args.downsample);
            let matrix_status = if settings.color.transform.input_adjustment_matrix
                == fit_options.color_transform.input_adjustment_matrix
            {
                "identity retained"
            } else {
                "adjustment accepted"
            };
            println!("Matrix fit: perceptual ({matrix_status})");
            println!(
                "Working space: {}",
                settings.color.transform.working_color_space.label()
            );
            match &settings.color.curves {
                CurveSet::Rgb {
                    red, green, blue, ..
                } => println!(
                    "Control points: red {}, green {}, blue {}",
                    red.len(),
                    green.len(),
                    blue.len()
                ),
                CurveSet::Monochrome { gray, .. } => {
                    println!("Control points: gray {}", gray.len())
                }
            }
            println!("Settings embedded in: {}", args.dng.display());
            println!("JPEG: {} ({width} × {height})", output_path.display());
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::super::{Cli, Command};
    use super::*;
    use clap::Parser;

    #[test]
    fn fit_has_no_settings_output_argument() {
        assert!(Cli::try_parse_from(["curvelab", "fit", "input.dng", "reference.jpg"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "curvelab",
                "fit",
                "input.dng",
                "reference.jpg",
                "--curves",
                "input.json"
            ])
            .is_err()
        );
    }

    #[test]
    fn fitting_uses_automatic_alignment_and_one_optimization_method() {
        assert!(Cli::try_parse_from(["curvelab", "fit", "input.dng", "reference.jpg"]).is_ok());
        for invalid in [
            vec!["--no-align"],
            vec!["--method", "histogram"],
            vec!["--method", "paired"],
            vec!["--method", "optimize"],
            vec!["--matrix-fit", "off"],
            vec!["--matrix-fit", "rgb"],
            vec!["--matrix-fit", "perceptual"],
            vec!["--already-aligned"],
            vec!["--rotation", "90"],
            vec!["--crop", "0", "0", "1", "1"],
        ] {
            let mut command = vec!["curvelab", "fit", "input.dng", "reference.jpg"];
            command.extend(invalid);
            assert!(Cli::try_parse_from(command).is_err());
        }
    }

    #[test]
    fn working_color_space_defaults_to_prophoto_and_accepts_named_profiles() {
        let cli = Cli::try_parse_from(["curvelab", "fit", "input.dng", "reference.jpg"]).unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(
            WorkingColorSpace::from(args.working_color_space),
            WorkingColorSpace::ProPhotoRgb
        );

        for (name, space) in [
            ("prophoto-rgb", WorkingColorSpace::ProPhotoRgb),
            ("adobe-rgb", WorkingColorSpace::AdobeRgb),
            ("display-p3", WorkingColorSpace::DisplayP3),
            ("rec2020", WorkingColorSpace::Rec2020),
            ("linear-srgb", WorkingColorSpace::LinearSrgb),
        ] {
            let cli = Cli::try_parse_from([
                "curvelab",
                "fit",
                "input.dng",
                "reference.jpg",
                "--working-color-space",
                name,
            ])
            .unwrap();
            let Command::Fit(args) = cli.command else {
                panic!("Expected fit command");
            };
            assert_eq!(WorkingColorSpace::from(args.working_color_space), space);
        }

        assert!(
            Cli::try_parse_from([
                "curvelab",
                "fit",
                "input.dng",
                "reference.jpg",
                "--working-color-space",
                "unknown",
            ])
            .is_err()
        );
    }

    #[test]
    fn preserve_edits_requires_force_and_is_explicit() {
        assert!(
            Cli::try_parse_from([
                "curvelab",
                "fit",
                "input.dng",
                "reference.jpg",
                "--preserve-edits"
            ])
            .is_err()
        );
        let cli = Cli::try_parse_from([
            "curvelab",
            "fit",
            "input.dng",
            "reference.jpg",
            "--force",
            "--preserve-edits",
        ])
        .unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command")
        };
        assert!(args.preserve_edits);
        let cli = Cli::try_parse_from(["curvelab", "fit", "input.dng", "reference.jpg", "--force"])
            .unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command")
        };
        assert!(!args.preserve_edits);
    }

    #[test]
    fn fit_uses_adaptive_points_without_a_fixed_ceiling_by_default() {
        let cli = Cli::try_parse_from(["curvelab", "fit", "input.dng", "reference.jpg"]).unwrap();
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
            "input.dng",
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

    #[test]
    fn optimizer_downsampling_defaults_to_half_resolution() {
        let cli = Cli::try_parse_from(["curvelab", "fit", "input.dng", "reference.jpg"]).unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(args.downsample, DEFAULT_DOWNSAMPLE);
        assert_eq!(args.downsample, 2.0);

        for (value, expected) in [("1", 1.0), ("1.5", 1.5)] {
            let cli = Cli::try_parse_from([
                "curvelab",
                "fit",
                "input.dng",
                "reference.jpg",
                "--downsample",
                value,
            ])
            .unwrap();
            let Command::Fit(args) = cli.command else {
                panic!("Expected fit command");
            };
            assert_eq!(args.downsample, expected);
        }
    }

    #[test]
    fn numeric_options_are_checked_before_loading_images() {
        for (flag, value, valid) in [
            ("points", "1", false),
            ("points", "2", true),
            ("points", "1024", true),
            ("points", "1025", false),
            ("trim", "-0.01", false),
            ("trim", "0", true),
            ("trim", "0.499", true),
            ("trim", "0.5", false),
            ("trim", "NaN", false),
            ("max-control-points", "0", true),
            ("max-control-points", "1", false),
            ("max-control-points", "2", true),
            ("downsample", "1", true),
        ] {
            let option = format!("--{flag}={value}");
            let cli =
                Cli::try_parse_from(["curvelab", "fit", "missing.dng", "missing.jpg", &option])
                    .unwrap();
            let Command::Fit(args) = cli.command else {
                panic!("Expected fit command")
            };
            let error = run(args).unwrap_err().to_string();
            assert_eq!(
                error.starts_with(&format!("--{flag} ")),
                !valid,
                "{option}: {error}"
            );
        }
    }

    #[test]
    fn invalid_downsampling_is_rejected_before_loading_images() {
        for value in ["0", "0.5", "-1", "NaN", "inf"] {
            let option = format!("--downsample={value}");
            let cli =
                Cli::try_parse_from(["curvelab", "fit", "input.dng", "reference.jpg", &option])
                    .unwrap();
            let Command::Fit(args) = cli.command else {
                panic!("Expected fit command");
            };
            let error = run(args).unwrap_err();
            assert_eq!(
                error.to_string(),
                "--downsample must be finite and at least 1"
            );
        }
    }
}

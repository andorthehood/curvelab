use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::Args;
use curvelab::{
    color::{ColorTransform, WorkingColorSpace},
    embedded::{has_settings, read_settings, write_settings},
    fitting::{
        DEFAULT_CONTROL_POINT_TOLERANCE, DEFAULT_DOWNSAMPLE, FitMethod, FitOptions, MatrixFit, fit,
    },
    geometry::apply_geometry,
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
    /// Fraction to exclude from both aligned images' edges during fitting.
    #[arg(long, default_value_t = 0.0)]
    trim: f64,
    /// Fitting algorithm.
    #[arg(long, value_enum, default_value = "paired")]
    method: FitMethod,
    /// Input matrix fitting for --method optimize. Defaults to perceptual for optimize and off for paired.
    #[arg(long, value_enum)]
    matrix_fit: Option<MatrixFit>,
    /// Working color space for the fitted curves.
    #[arg(long, value_enum, default_value = "prophoto-rgb")]
    working_color_space: WorkingColorSpace,
    /// Optimizer sampling downsampling factor (1 uses native resolution, 2 halves both dimensions).
    #[arg(long, default_value_t = DEFAULT_DOWNSAMPLE)]
    downsample: f64,
    /// Refit curves with the embedded retouch operations and gradients, keeping them in the DNG.
    #[arg(long, requires = "force")]
    preserve_edits: bool,
    #[command(flatten)]
    options: OutputArgs,
}

impl FitArgs {
    fn matrix_fit(&self) -> Result<MatrixFit> {
        let mode = self.matrix_fit.unwrap_or(match self.method {
            FitMethod::Paired => MatrixFit::Off,
            FitMethod::Optimize => MatrixFit::Perceptual,
        });
        ensure!(
            mode == MatrixFit::Off || self.method == FitMethod::Optimize,
            "Matrix fitting requires --method optimize"
        );
        Ok(mode)
    }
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
    ensure!(
        args.downsample.is_finite() && args.downsample >= 1.0,
        "--downsample must be finite and at least 1"
    );
    let matrix_fit = args.matrix_fit()?;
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
    let scan = load_dng(&args.dng).context("Cannot load the linear DNG")?;
    let reference = load_reference(&args.reference).context("Cannot load the reference JPEG")?;
    let (rotation, crop) = estimate_geometry(&scan, &reference)?;
    let scan = if let Some(settings) = existing.as_mut() {
        settings.rotation = rotation;
        settings.crop = crop;
        prepare_scan(&scan, settings, Some(&args.dng))?
    } else if rotation == 0.0 && crop == [0.0, 0.0, 1.0, 1.0] {
        scan
    } else {
        apply_geometry(&scan, rotation, crop)?
    };
    let method = args.method;
    let fit_options = FitOptions {
        points: args.points,
        trim: args.trim,
        max_control_points: args.max_control_points,
        method,
        tolerance: args.control_point_tolerance,
        downsample: args.downsample,
        color_transform: ColorTransform::new(args.working_color_space),
        matrix_fit,
    };
    let (curves, color_transform) = fit(&scan, &reference, &fit_options)?;
    let mut settings = Settings::new(rotation, crop, color_transform, curves);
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
    if method == FitMethod::Optimize {
        println!("Optimizer downsampling factor: {}", args.downsample);
    }
    let matrix_status = if settings.color.color_transform.input_adjustment_matrix
        == fit_options.color_transform.input_adjustment_matrix
    {
        "identity retained"
    } else {
        "adjustment accepted"
    };
    println!(
        "Matrix fit: {} ({matrix_status})",
        match matrix_fit {
            MatrixFit::Off => "off",
            MatrixFit::Perceptual => "perceptual",
            MatrixFit::Rgb => "rgb",
        }
    );
    println!(
        "Working space: {}",
        settings.color.color_transform.working_color_space.label()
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
        CurveSet::Monochrome { gray, .. } => println!("Control points: gray {}", gray.len()),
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
    fn fitting_aligns_automatically_and_defaults_to_paired() {
        let cli = Cli::try_parse_from(["curvelab", "fit", "scan.dng", "reference.jpg"]).unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(args.method, FitMethod::Paired);
        for invalid in [
            vec!["--no-align"],
            vec!["--method", "histogram"],
            vec!["--already-aligned"],
            vec!["--rotation", "90"],
            vec!["--crop", "0", "0", "1", "1"],
        ] {
            let mut command = vec!["curvelab", "fit", "scan.dng", "reference.jpg"];
            command.extend(invalid);
            assert!(Cli::try_parse_from(command).is_err());
        }
    }

    #[test]
    fn matrix_fit_defaults_depend_on_the_fitting_method() {
        for (extra, expected) in [
            (vec![], MatrixFit::Off),
            (vec!["--method", "optimize"], MatrixFit::Perceptual),
            (vec!["--matrix-fit", "off"], MatrixFit::Off),
            (
                vec!["--method", "optimize", "--matrix-fit", "off"],
                MatrixFit::Off,
            ),
            (
                vec!["--method", "optimize", "--matrix-fit", "rgb"],
                MatrixFit::Rgb,
            ),
            (
                vec!["--method", "optimize", "--matrix-fit", "perceptual"],
                MatrixFit::Perceptual,
            ),
        ] {
            let mut command = vec!["curvelab", "fit", "scan.dng", "reference.jpg"];
            command.extend(extra);
            let cli = Cli::try_parse_from(command).unwrap();
            let Command::Fit(args) = cli.command else {
                panic!("Expected fit command");
            };
            assert_eq!(args.matrix_fit().unwrap(), expected);
        }
    }

    #[test]
    fn matrix_fit_rejects_unsupported_modes_and_requires_optimize() {
        assert!(
            Cli::try_parse_from([
                "curvelab",
                "fit",
                "scan.dng",
                "reference.jpg",
                "--matrix-fit",
                "unknown",
            ])
            .is_err()
        );
        for mode in ["perceptual", "rgb"] {
            let cli = Cli::try_parse_from([
                "curvelab",
                "fit",
                "scan.dng",
                "reference.jpg",
                "--matrix-fit",
                mode,
            ])
            .unwrap();
            let Command::Fit(args) = cli.command else {
                panic!("Expected fit command");
            };
            assert_eq!(
                run(args).unwrap_err().to_string(),
                "Matrix fitting requires --method optimize"
            );
        }
    }

    #[test]
    fn working_color_space_defaults_to_prophoto_and_accepts_named_profiles() {
        let cli = Cli::try_parse_from(["curvelab", "fit", "scan.dng", "reference.jpg"]).unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(args.working_color_space, WorkingColorSpace::ProPhotoRgb);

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
                "scan.dng",
                "reference.jpg",
                "--working-color-space",
                name,
            ])
            .unwrap();
            let Command::Fit(args) = cli.command else {
                panic!("Expected fit command");
            };
            assert_eq!(args.working_color_space, space);
        }

        assert!(
            Cli::try_parse_from([
                "curvelab",
                "fit",
                "scan.dng",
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

    #[test]
    fn optimizer_downsampling_defaults_to_half_resolution() {
        let cli = Cli::try_parse_from(["curvelab", "fit", "scan.dng", "reference.jpg"]).unwrap();
        let Command::Fit(args) = cli.command else {
            panic!("Expected fit command");
        };
        assert_eq!(args.downsample, DEFAULT_DOWNSAMPLE);
        assert_eq!(args.downsample, 2.0);

        for (value, expected) in [("1", 1.0), ("1.5", 1.5)] {
            let cli = Cli::try_parse_from([
                "curvelab",
                "fit",
                "scan.dng",
                "reference.jpg",
                "--method",
                "optimize",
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
    fn invalid_downsampling_is_rejected_before_loading_images() {
        for value in ["0", "0.5", "-1", "NaN", "inf"] {
            let option = format!("--downsample={value}");
            let cli =
                Cli::try_parse_from(["curvelab", "fit", "scan.dng", "reference.jpg", &option])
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

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use curvelab::{
    color::ColorTransform,
    embedded::{has_settings, read_settings, write_settings},
    fitting::{DEFAULT_CONTROL_POINT_TOLERANCE, FitMethod, fit_curves_with_tolerance},
    geometry::{apply_geometry, validate_geometry},
    jpeg::{load_reference, save_jpeg},
    registration::estimate_geometry,
    renderer::{render, render_curves},
    scan::load_dng,
    settings::{CurveSet, Settings},
};
use image::RgbImage;
use tempfile::NamedTempFile;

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
    Inspect { dng: PathBuf },
    /// Write settings from JSON on standard input into a DNG.
    Set(SetArgs),
}

#[derive(Args)]
struct FitArgs {
    /// Original scanner DNG (RGB or monochrome).
    dng: PathBuf,
    /// Positive reference JPEG.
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
    /// Skip registration and use the entire scan.
    #[arg(long, conflicts_with_all = ["rotation", "crop"])]
    no_align: bool,
    /// Fitting algorithm (paired by default, histogram with --no-align).
    #[arg(long, value_enum)]
    method: Option<FitMethod>,
    /// Manual rotation in degrees counterclockwise.
    #[arg(long, allow_hyphen_values = true)]
    rotation: Option<f64>,
    /// Manual crop in normalized coordinates of the rotated scan.
    #[arg(long, num_args = 4, value_names = ["LEFT", "TOP", "RIGHT", "BOTTOM"])]
    crop: Option<Vec<f64>>,
    #[command(flatten)]
    options: OutputArgs,
}

#[derive(Args)]
struct RenderArgs {
    /// Original scanner DNG (RGB or monochrome).
    dng: PathBuf,
    #[command(flatten)]
    options: OutputArgs,
}

#[derive(Args)]
struct SetArgs {
    /// Scanner DNG to receive the settings.
    dng: PathBuf,
    /// Replace existing embedded CurveLab settings.
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
struct OutputArgs {
    /// JPEG output path (defaults to <scan>.matched.jpg).
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// JPEG quality, 1–100.
    #[arg(long, default_value_t = 95, value_parser = clap::value_parser!(u8).range(1..=100))]
    quality: u8,
    /// Overwrite existing JPEGs and, when fitting, existing embedded settings.
    #[arg(long)]
    force: bool,
}

fn path_identity(path: &Path) -> Result<PathBuf> {
    if path.symlink_metadata().is_ok() {
        return Ok(path.canonicalize()?);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent
        .canonicalize()
        .with_context(|| format!("Output directory does not exist: {}", parent.display()))?;
    ensure!(parent.is_dir(), "Output parent must be a directory");
    Ok(parent.join(path.file_name().context("Invalid output filename")?))
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(left), Ok(right)) = (fs::metadata(left), fs::metadata(right)) {
            return left.dev() == right.dev() && left.ino() == right.ino();
        }
    }
    false
}

fn check_output(inputs: &[&Path], output: &Path, force: bool) -> Result<PathBuf> {
    let identities = inputs
        .iter()
        .map(|path| path.canonicalize())
        .collect::<std::io::Result<Vec<_>>>()?;
    let identity = path_identity(output)?;
    ensure!(
        !identities.iter().any(|other| same_path(&identity, other)),
        "Input and output files must be different"
    );
    ensure!(
        !identity.exists() || identity.is_file(),
        "Output path is not a regular file: {}",
        output.display()
    );
    ensure!(
        !identity.exists() || force,
        "{} already exists; choose another path or use --force",
        output.display()
    );
    Ok(identity)
}

fn stage_jpeg(destination: &Path, image: &RgbImage, quality: u8) -> Result<NamedTempFile> {
    let directory = destination.parent().context("Invalid JPEG output path")?;
    let temp = NamedTempFile::new_in(directory)
        .with_context(|| format!("Cannot create a JPEG in {}", directory.display()))?;
    save_jpeg(temp.path(), image, quality)?;
    temp.as_file()
        .sync_all()
        .context("Could not finish writing JPEG")?;
    Ok(temp)
}

fn publish_jpeg(temp: NamedTempFile, destination: &Path, force: bool) -> Result<()> {
    if force {
        temp.persist(destination)
    } else {
        temp.persist_noclobber(destination)
    }
    .with_context(|| format!("Could not publish JPEG {}", destination.display()))?;
    Ok(())
}

fn fit_image(args: FitArgs) -> Result<()> {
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
    let manual = if args.no_align || args.rotation.is_some() || args.crop.is_some() {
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
    let scan = load_dng(&args.dng).context("Cannot load the negative scan")?;
    let reference = load_reference(&args.reference).context("Cannot load the reference JPEG")?;
    let (rotation, crop) = match manual {
        Some(geometry) => geometry,
        None => estimate_geometry(&scan, &reference)?,
    };
    let scan = apply_geometry(&scan, rotation, crop)?;
    let method = args.method.unwrap_or(if args.no_align {
        FitMethod::Histogram
    } else {
        FitMethod::Paired
    });
    let curves = fit_curves_with_tolerance(
        &scan,
        &reference,
        args.points,
        args.trim,
        args.max_control_points,
        method,
        args.control_point_tolerance,
    )?;
    let settings = Settings::new(rotation, crop, ColorTransform::prophoto(), curves);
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
            FitMethod::Histogram => "histogram",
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

fn render_image(args: RenderArgs) -> Result<()> {
    let output_path = args
        .options
        .output
        .unwrap_or_else(|| args.dng.with_extension("matched.jpg"));
    let destination = check_output(&[&args.dng], &output_path, args.options.force)?;
    let settings = read_settings(&args.dng)?;
    let scan = load_dng(&args.dng).context("Cannot load the negative scan")?;
    let image = render(&scan, &settings)?;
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

fn set_settings(args: SetArgs) -> Result<()> {
    ensure!(
        args.force || !has_settings(&args.dng)?,
        "{} already contains CurveLab settings; use --force to replace them",
        args.dng.display()
    );
    let mut json = String::new();
    io::stdin()
        .read_to_string(&mut json)
        .context("Could not read CurveLab settings from standard input")?;
    let settings = Settings::from_json(&json)?;
    write_settings(&args.dng, &settings, args.force)?;
    println!("Settings embedded in: {}", args.dng.display());
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Fit(args) => fit_image(args),
        Command::Render(args) => render_image(args),
        Command::Inspect { dng } => {
            println!("{}", read_settings(&dng)?.to_json()?);
            Ok(())
        }
        Command::Set(args) => set_settings(args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_only_accepts_a_dng_path() {
        assert!(Cli::try_parse_from(["curvelab", "render", "scan.dng"]).is_ok());
        assert!(Cli::try_parse_from(["curvelab", "render", "scan.dng", "scan.json"]).is_err());
    }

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
    fn inspect_and_set_work_with_a_dng_path() {
        assert!(Cli::try_parse_from(["curvelab", "inspect", "scan.dng"]).is_ok());
        let cli = Cli::try_parse_from(["curvelab", "set", "scan.dng", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Set(SetArgs { force: true, .. })
        ));
        assert!(Cli::try_parse_from(["curvelab", "set", "scan.dng", "scan.json"]).is_err());
    }

    #[test]
    fn output_cannot_overwrite_input_or_directory() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("scan.dng");
        fs::write(&input, b"input").unwrap();
        assert!(check_output(&[&input], &input, true).is_err());
        assert!(check_output(&[&input], directory.path(), true).is_err());
        let output = directory.path().join("rendered.jpg");
        assert!(check_output(&[&input], &output, false).is_ok());
        fs::write(&output, b"existing").unwrap();
        assert!(check_output(&[&input], &output, false).is_err());
        assert!(check_output(&[&input], &output, true).is_ok());
    }

    #[test]
    fn staged_jpeg_does_not_change_destination_before_publish() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("rendered.jpg");
        fs::write(&output, b"existing").unwrap();
        let image = RgbImage::new(2, 2);
        let staged = stage_jpeg(&output, &image, 95).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"existing");
        assert!(publish_jpeg(staged, &output, false).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"existing");
        let staged = stage_jpeg(&output, &image, 95).unwrap();
        publish_jpeg(staged, &output, true).unwrap();
        assert_eq!(&fs::read(&output).unwrap()[..2], &[0xff, 0xd8]);
    }
}

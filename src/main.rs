use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use curvelab::{
    color::ColorTransform,
    fitting::{FitMethod, fit_curves},
    geometry::{apply_geometry, validate_geometry},
    jpeg::{load_reference, save_jpeg},
    registration::estimate_geometry,
    renderer::{render, render_curves},
    scan::load_dng,
    settings::Settings,
};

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
    /// Fit curves and render a new JPEG.
    Fit(FitArgs),
    /// Render a scan using saved curve JSON.
    Render(RenderArgs),
}

#[derive(Args)]
struct FitArgs {
    /// Original RGB scanner DNG.
    dng: PathBuf,
    /// Positive reference JPEG.
    reference: PathBuf,
    /// JSON output path (defaults to <scan>.curves.json).
    #[arg(long)]
    curves: Option<PathBuf>,
    /// Number of initial fitted samples per curve.
    #[arg(long, default_value_t = 65)]
    points: usize,
    /// Maximum saved anchors per channel (0 retains all points).
    #[arg(long, default_value_t = 6)]
    max_control_points: usize,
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
    /// Original RGB scanner DNG.
    dng: PathBuf,
    /// Saved geometry, ProPhoto conversion and RGB curves.
    curves: PathBuf,
    #[command(flatten)]
    options: OutputArgs,
}

#[derive(Args)]
struct OutputArgs {
    /// JPEG output path (defaults to <scan>.matched.jpg).
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// JPEG quality, 1–100.
    #[arg(long, default_value_t = 95, value_parser = clap::value_parser!(u8).range(1..=100))]
    quality: u8,
    /// Overwrite existing output files.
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

fn check_outputs(inputs: &[&Path], outputs: &[&Path], force: bool) -> Result<()> {
    let mut identities = inputs
        .iter()
        .map(|path| path.canonicalize())
        .collect::<std::io::Result<Vec<_>>>()?;
    for path in outputs {
        let identity = path_identity(path)?;
        ensure!(
            !identities.iter().any(|other| same_path(&identity, other)),
            "Input and output files must be different"
        );
        ensure!(
            !path.exists() || force,
            "{} already exists; choose another path or use --force",
            path.display()
        );
        identities.push(identity);
    }
    Ok(())
}

fn fit_image(args: FitArgs) -> Result<()> {
    ensure!(
        (2..=1024).contains(&args.points),
        "--points must be between 2 and 1024"
    );
    ensure!(
        args.max_control_points != 1,
        "--max-control-points must be 0 or at least 2"
    );
    ensure!(
        (0.0..0.5).contains(&args.trim),
        "--trim must be at least 0 and less than 0.5"
    );
    let curves_path = args
        .curves
        .unwrap_or_else(|| args.dng.with_extension("curves.json"));
    let output_path = args
        .options
        .output
        .unwrap_or_else(|| args.dng.with_extension("matched.jpg"));
    check_outputs(
        &[&args.dng, &args.reference],
        &[&curves_path, &output_path],
        args.options.force,
    )?;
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
    let [red, green, blue] = fit_curves(
        &scan,
        &reference,
        args.points,
        args.trim,
        args.max_control_points,
        method,
    )?;
    let settings = Settings {
        rotation,
        crop,
        color_transform: ColorTransform::prophoto(),
        red,
        green,
        blue,
    };
    let image = render_curves(&scan, &settings)?;
    settings.write(&curves_path)?;
    save_jpeg(&output_path, &image, args.options.quality)?;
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
    println!("Curves: {}", curves_path.display());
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
    check_outputs(
        &[&args.dng, &args.curves],
        &[&output_path],
        args.options.force,
    )?;
    let settings = Settings::read(&args.curves)?;
    let scan = load_dng(&args.dng).context("Cannot load the negative scan")?;
    let image = render(&scan, &settings)?;
    save_jpeg(&output_path, &image, args.options.quality)?;
    println!(
        "JPEG: {} ({} × {})",
        output_path.display(),
        image.width(),
        image.height()
    );
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Fit(args) => fit_image(args),
        Command::Render(args) => render_image(args),
    }
}

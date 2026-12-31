use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use curvelab_core::{
    diagnostics::Diagnostics, dng::load_dng, jpeg::save_jpeg, renderer::render_curves,
    settings::Settings,
};
use image::{Rgb32FImage, RgbImage};
use tempfile::NamedTempFile;

#[derive(Args)]
pub(super) struct OutputArgs {
    /// JPEG output path (defaults to <dng-stem>.matched.jpg).
    #[arg(short, long)]
    pub(super) output: Option<PathBuf>,
    /// Save a report and previews in a new directory. Existing directories are never overwritten.
    #[arg(long, value_name = "DIR")]
    pub(super) debug_dir: Option<PathBuf>,
    /// JPEG quality, 1–100.
    #[arg(long, default_value_t = 95, value_parser = clap::value_parser!(u8).range(1..=100))]
    pub(super) quality: u8,
    /// Overwrite existing JPEGs and, when fitting, existing embedded settings.
    #[arg(long)]
    pub(super) force: bool,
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

pub(super) fn check_output(inputs: &[&Path], output: &Path, force: bool) -> Result<PathBuf> {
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

pub(super) fn with_diagnostics(
    debug_dir: Option<&Path>,
    destination: &Path,
    run: impl FnOnce(Option<&mut Diagnostics>) -> Result<()>,
) -> Result<()> {
    let Some(directory) = debug_dir else {
        return run(None);
    };
    let start = Instant::now();
    if let Some(parent) = directory
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        // Avoid creating the requested JPEG path as a parent of the report.
        for ancestor in parent
            .ancestors()
            .take_while(|path| !path.as_os_str().is_empty())
        {
            if !ancestor.exists()
                && ancestor
                    .parent()
                    .is_some_and(|p| p.as_os_str().is_empty() || p.is_dir())
            {
                ensure!(
                    path_identity(ancestor)? != destination,
                    "Debug directory cannot be inside the JPEG output path"
                );
            }
        }
        fs::create_dir_all(parent)?;
        ensure!(!destination.is_dir(), "JPEG output path is a directory");
    }
    let identity = path_identity(directory)?;
    ensure!(
        !same_path(&identity, destination),
        "Debug directory and JPEG output must be different"
    );
    // Reserve the final directory exclusively, even when --force was supplied.
    fs::create_dir(directory)
        .with_context(|| format!("Cannot create new debug directory {}", directory.display()))?;
    let mut report = Diagnostics::default();
    let result = run(Some(&mut report));
    report.timing("total", start);
    match result {
        Ok(()) => report.save(directory),
        Err(error) => {
            if let Err(failure) = report.failure(directory, &error) {
                return Err(error.context(format!("Could not write debug report: {failure:#}")));
            }
            Err(error)
        }
    }
}

pub(super) fn decode_input(path: &Path, report: Option<&mut Diagnostics>) -> Result<Rgb32FImage> {
    let start = Instant::now();
    let source = load_dng(path).context("Cannot load the linear DNG")?;
    if let Some(report) = report {
        report.input_dimensions = [source.width(), source.height()];
        report.timing("decoding", start);
    }
    Ok(source)
}

pub(super) fn stage_render(
    source: &Rgb32FImage,
    settings: &Settings,
    destination: &Path,
    quality: u8,
    mut report: Option<&mut Diagnostics>,
) -> Result<(NamedTempFile, (u32, u32))> {
    let start = Instant::now();
    let image = render_curves(source, settings)?;
    if let Some(report) = report.as_deref_mut() {
        report.timing("curves_and_color_conversion", start);
        report.finish(settings, &image)?;
    }
    let start = Instant::now();
    let staged = stage_jpeg(destination, &image, quality)?;
    if let Some(report) = report {
        report.timing("encoding", start);
    }
    Ok((staged, image.dimensions()))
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

pub(super) fn publish_jpeg(temp: NamedTempFile, destination: &Path, force: bool) -> Result<()> {
    if force {
        temp.persist(destination)
    } else {
        temp.persist_noclobber(destination)
    }
    .with_context(|| format!("Could not publish JPEG {}", destination.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_cannot_overwrite_input_or_directory() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("input.dng");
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

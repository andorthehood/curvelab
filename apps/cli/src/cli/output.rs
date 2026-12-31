use std::path::{Path, PathBuf};

#[cfg(any(unix, test))]
use std::fs;

use anyhow::{Context, Result, ensure};
use clap::Args;
use curvelab_core::jpeg::save_jpeg;
use image::RgbImage;
use tempfile::NamedTempFile;

#[derive(Args)]
pub(super) struct OutputArgs {
    /// JPEG output path (defaults to <dng-stem>.matched.jpg).
    #[arg(short, long)]
    pub(super) output: Option<PathBuf>,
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

pub(super) fn stage_jpeg(
    destination: &Path,
    image: &RgbImage,
    quality: u8,
) -> Result<NamedTempFile> {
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

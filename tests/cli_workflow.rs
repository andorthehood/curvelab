use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use curvelab::{
    color::{ColorTransform, WorkingColorSpace},
    embedded::write_settings,
    jpeg::save_jpeg,
    scan::load_dng,
    settings::{
        CurveSet, Gradient, GradientMask, RetouchMask, RetouchOperation, RetouchSpot,
        SETTINGS_VERSION, Settings,
    },
};
use image::{Rgb, RgbImage};
use tempfile::TempDir;

fn fixture_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn with_fixtures(files: &[&str]) -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    for file in files {
        fs::copy(fixture_directory().join(file), temp.path().join(file)).unwrap();
    }
    temp
}

fn run(directory: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_curvelab"))
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "curvelab {args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn inspect(directory: &Path, dng: &str) -> Settings {
    Settings::from_json(&run(directory, &["inspect", dng])).unwrap()
}

fn decoded_jpeg(path: &Path) -> RgbImage {
    image::open(path).unwrap().to_rgb8()
}

fn mean_channel_error(actual: &RgbImage, reference: &RgbImage) -> f64 {
    assert_eq!(actual.dimensions(), reference.dimensions());
    actual
        .as_raw()
        .iter()
        .zip(reference.as_raw())
        .map(|(&actual, &reference)| f64::from(actual.abs_diff(reference)))
        .sum::<f64>()
        / actual.as_raw().len() as f64
}

fn assert_reference_match(actual: &RgbImage, reference: &RgbImage, tolerance: f64) -> f64 {
    let mean_error = mean_channel_error(actual, reference);
    assert!(
        mean_error <= tolerance,
        "mean absolute RGB channel error {mean_error:.3} exceeds {tolerance} levels"
    );
    mean_error
}

#[test]
fn color_negative_fit_migrate_refit_and_render() {
    let temp = with_fixtures(&["color-negative.dng", "color-reference.jpg"]);
    let directory = temp.path();
    let dng = directory.join("color-negative.dng");
    let original = load_dng(&dng).unwrap();
    assert_eq!(original.dimensions(), (384, 256));

    run(
        directory,
        &[
            "fit",
            "color-negative.dng",
            "color-reference.jpg",
            "--method",
            "paired",
            "--output",
            "initial.jpg",
        ],
    );
    let fitted = inspect(directory, "color-negative.dng");
    assert_eq!(fitted.version, SETTINGS_VERSION);
    assert_eq!(
        fitted.color_transform,
        ColorTransform::new(WorkingColorSpace::ProPhotoRgb)
    );
    assert_eq!(fitted.rotation, 0.0);
    assert_eq!(fitted.crop, [0.0, 0.0, 1.0, 1.0]);
    assert!(matches!(fitted.curves, CurveSet::Rgb { .. }));
    assert!(fitted.retouches.is_empty());
    assert!(fitted.gradients.is_empty());

    run(
        directory,
        &["migrate-lightroom-retouching", "color-negative.dng"],
    );
    run(
        directory,
        &["migrate-lightroom-gradients", "color-negative.dng"],
    );
    let migrated = inspect(directory, "color-negative.dng");
    let expected_retouches = vec![RetouchOperation::Clone(RetouchSpot {
        source: [0.25, 0.1875],
        mask: RetouchMask::Ellipse {
            destination: [0.75, 0.1875],
            radius: [0.0625, 0.046875],
        },
        feather: 0.25,
        opacity: 1.0,
    })];
    let expected_gradients = vec![Gradient {
        mask: GradientMask::Linear {
            zero: [0.55, 0.5],
            full: [0.95, 0.5],
        },
        exposure_stops: 0.25,
    }];
    assert_eq!(migrated.retouches, expected_retouches);
    assert_eq!(migrated.gradients, expected_gradients);
    assert_eq!(migrated.curves, fitted.curves);
    assert_eq!(migrated.crop, fitted.crop);
    assert_eq!(migrated.rotation, fitted.rotation);

    // Refitting must calculate geometry from the current image pair, even
    // when it preserves the previously embedded retouches and gradients.
    let mut stale_geometry = migrated;
    stale_geometry.rotation = 180.0;
    stale_geometry.crop = [0.1, 0.1, 0.9, 0.9];
    write_settings(&dng, &stale_geometry, true).unwrap();

    run(
        directory,
        &[
            "fit",
            "color-negative.dng",
            "color-reference.jpg",
            "--force",
            "--preserve-edits",
            "--method",
            "paired",
            "--output",
            "refit.jpg",
        ],
    );
    let refitted = inspect(directory, "color-negative.dng");
    assert_eq!(refitted.retouches, expected_retouches);
    assert_eq!(refitted.gradients, expected_gradients);
    assert_eq!(refitted.crop, fitted.crop);
    assert_eq!(refitted.rotation, fitted.rotation);
    assert!(matches!(refitted.curves, CurveSet::Rgb { .. }));

    let embedded_bytes = fs::read(&dng).unwrap();
    run(
        directory,
        &["migrate-lightroom-retouching", "color-negative.dng"],
    );
    run(
        directory,
        &["migrate-lightroom-gradients", "color-negative.dng"],
    );
    assert_eq!(fs::read(&dng).unwrap(), embedded_bytes);
    assert_eq!(load_dng(&dng).unwrap(), original);

    run(
        directory,
        &["render", "color-negative.dng", "--output", "rendered.jpg"],
    );
    let rendered = decoded_jpeg(&directory.join("rendered.jpg"));
    let reference = decoded_jpeg(&directory.join("color-reference.jpg"));
    assert_eq!(rendered, decoded_jpeg(&directory.join("refit.jpg")));
    let refitted_error = assert_reference_match(&rendered, &reference, 4.0);
    let initial_error =
        mean_channel_error(&decoded_jpeg(&directory.join("initial.jpg")), &reference);
    assert!(
        refitted_error < initial_error,
        "refitting did not improve reference error: {initial_error:.3} → {refitted_error:.3}"
    );
}

#[test]
fn fits_and_renders_in_each_named_working_space() {
    let temp = with_fixtures(&["color-negative.dng", "color-reference.jpg"]);
    let directory = temp.path();
    let source = directory.join("color-negative.dng");
    for (name, space) in [
        ("prophoto-rgb", WorkingColorSpace::ProPhotoRgb),
        ("adobe-rgb", WorkingColorSpace::AdobeRgb),
        ("display-p3", WorkingColorSpace::DisplayP3),
        ("rec2020", WorkingColorSpace::Rec2020),
        ("linear-srgb", WorkingColorSpace::LinearSrgb),
    ] {
        let dng = format!("{name}.dng");
        fs::copy(&source, directory.join(&dng)).unwrap();
        let fitted_output = run(
            directory,
            &[
                "fit",
                &dng,
                "color-reference.jpg",
                "--method",
                "optimize",
                "--matrix-fit",
                "off",
                "--working-color-space",
                name,
                "--max-control-points",
                "4",
                "--output",
                "fitted.jpg",
                "--force",
            ],
        );
        assert!(fitted_output.contains("Matrix fit: off (identity retained)"));
        let mut settings = inspect(directory, &dng);
        assert_eq!(settings.color_transform, ColorTransform::new(space));
        run(
            directory,
            &["render", &dng, "--output", "rendered.jpg", "--force"],
        );
        let fitted = decoded_jpeg(&directory.join("fitted.jpg"));
        assert_eq!(fitted, decoded_jpeg(&directory.join("rendered.jpg")));
        assert_eq!(fitted.dimensions(), (384, 256));

        if space == WorkingColorSpace::DisplayP3 {
            settings.color_transform.input_adjustment_matrix[0] = [0.98, 0.02, 0.0];
            write_settings(&directory.join(&dng), &settings, true).unwrap();
            assert_eq!(inspect(directory, &dng), settings);
            run(
                directory,
                &["render", &dng, "--output", "rendered.jpg", "--force"],
            );
            let adjusted = decoded_jpeg(&directory.join("rendered.jpg"));
            assert_eq!(adjusted.dimensions(), fitted.dimensions());
            assert_ne!(adjusted, fitted);
        }
    }
}

#[test]
fn optimized_matrix_fits_round_trip_through_embedded_settings() {
    let temp = with_fixtures(&["color-negative.dng", "color-reference.jpg"]);
    let directory = temp.path();
    let source = directory.join("color-negative.dng");
    let original = load_dng(&source).unwrap();
    let identity = ColorTransform::new(WorkingColorSpace::ProPhotoRgb);

    for (mode, extra) in [("perceptual", vec![]), ("rgb", vec!["--matrix-fit", "rgb"])] {
        let dng = format!("{mode}.dng");
        fs::copy(&source, directory.join(&dng)).unwrap();
        let mut args = vec![
            "fit",
            &dng,
            "color-reference.jpg",
            "--method",
            "optimize",
            "--max-control-points",
            "4",
            "--output",
            "fitted.jpg",
            "--force",
        ];
        args.extend(extra);
        let fitted_output = run(directory, &args);
        let settings = inspect(directory, &dng);
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert_eq!(
            settings.color_transform.working_color_space,
            WorkingColorSpace::ProPhotoRgb
        );
        assert!(matches!(settings.curves, CurveSet::Rgb { .. }));
        let expected_status = if settings.color_transform == identity {
            "identity retained"
        } else {
            "adjustment accepted"
        };
        assert!(fitted_output.contains(&format!("Matrix fit: {mode} ({expected_status})")));

        run(
            directory,
            &["render", &dng, "--output", "rendered.jpg", "--force"],
        );
        let fitted = decoded_jpeg(&directory.join("fitted.jpg"));
        assert_eq!(fitted, decoded_jpeg(&directory.join("rendered.jpg")));
        assert_eq!(fitted.dimensions(), original.dimensions());
        assert_eq!(inspect(directory, &dng), settings);
        assert_eq!(load_dng(&directory.join(&dng)).unwrap(), original);
    }
}

#[test]
fn monochrome_negative_fits_and_renders_neutral_pixels() {
    let temp = with_fixtures(&["monochrome-negative.dng", "monochrome-reference.jpg"]);
    let directory = temp.path();
    let dng = directory.join("monochrome-negative.dng");
    let original = load_dng(&dng).unwrap();
    assert_eq!(original.dimensions(), (320, 216));

    run(
        directory,
        &[
            "fit",
            "monochrome-negative.dng",
            "monochrome-reference.jpg",
            "--method",
            "paired",
            "--output",
            "fitted.jpg",
        ],
    );
    let settings = inspect(directory, "monochrome-negative.dng");
    assert_eq!(settings.version, SETTINGS_VERSION);
    assert_eq!(settings.rotation, 0.0);
    assert_eq!(settings.crop, [0.0, 0.0, 1.0, 1.0]);
    let CurveSet::Monochrome { gray } = &settings.curves else {
        panic!("Expected a monochrome curve");
    };
    assert!(gray.first().unwrap()[1] > gray.last().unwrap()[1]);
    assert!(gray.windows(2).all(|pair| pair[0][1] >= pair[1][1]));
    assert!(settings.retouches.is_empty());
    assert!(settings.gradients.is_empty());
    assert_eq!(load_dng(&dng).unwrap(), original);

    run(
        directory,
        &[
            "render",
            "monochrome-negative.dng",
            "--output",
            "rendered.jpg",
        ],
    );
    let rendered = decoded_jpeg(&directory.join("rendered.jpg"));
    let reference = decoded_jpeg(&directory.join("monochrome-reference.jpg"));
    assert_eq!(rendered, decoded_jpeg(&directory.join("fitted.jpg")));
    assert!(
        rendered
            .pixels()
            .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2])
    );
    // The default adaptive tolerance gives about 4.3 levels of mean error on
    // this fixture. Leave room for fitting and JPEG rounding across platforms.
    assert_reference_match(&rendered, &reference, 6.0);
}

#[test]
fn optimizer_downsampling_changes_the_fit_at_native_render_resolution() {
    let temp = with_fixtures(&["monochrome-negative.dng", "monochrome-reference.jpg"]);
    let directory = temp.path();
    let dng = directory.join("monochrome-negative.dng");
    let original = load_dng(&dng).unwrap();

    let half_resolution = run(
        directory,
        &[
            "fit",
            "monochrome-negative.dng",
            "monochrome-reference.jpg",
            "--method",
            "optimize",
            "--max-control-points",
            "6",
            "--output",
            "half.jpg",
        ],
    );
    assert!(half_resolution.contains("Optimizer downsampling factor: 2"));
    assert!(half_resolution.contains("Matrix fit: perceptual (identity retained)"));
    let half_settings = inspect(directory, "monochrome-negative.dng");
    assert_eq!(half_settings.color_transform, ColorTransform::prophoto());

    let native_resolution = run(
        directory,
        &[
            "fit",
            "monochrome-negative.dng",
            "monochrome-reference.jpg",
            "--method",
            "optimize",
            "--max-control-points",
            "6",
            "--downsample",
            "1",
            "--force",
            "--output",
            "native.jpg",
        ],
    );
    assert!(native_resolution.contains("Optimizer downsampling factor: 1"));
    assert!(native_resolution.contains("Matrix fit: perceptual (identity retained)"));
    let native_settings = inspect(directory, "monochrome-negative.dng");
    assert_eq!(native_settings.color_transform, ColorTransform::prophoto());
    assert_ne!(half_settings.curves, native_settings.curves);
    assert_eq!(half_settings.rotation, native_settings.rotation);
    assert_eq!(half_settings.crop, native_settings.crop);
    assert_eq!(
        decoded_jpeg(&directory.join("half.jpg")).dimensions(),
        original.dimensions()
    );
    assert_eq!(
        decoded_jpeg(&directory.join("native.jpg")).dimensions(),
        original.dimensions()
    );
    assert_eq!(load_dng(&dng).unwrap(), original);
}

#[test]
fn monochrome_positive_fits_ascending_curve_and_renders() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path();
    let dng = directory.join("positive.dng");
    fs::copy(fixture_directory().join("monochrome-negative.dng"), &dng).unwrap();
    let original = load_dng(&dng).unwrap();

    // Encode the stored linear intensities into a positive sRGB reference.
    let reference = RgbImage::from_fn(original.width(), original.height(), |x, y| {
        let linear = f64::from(original.get_pixel(x, y)[0]).clamp(0.0, 1.0);
        let encoded = if linear <= 0.0031308 {
            12.92 * linear
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        Rgb([(encoded * 255.0).round() as u8; 3])
    });
    let reference_path = directory.join("positive-reference.jpg");
    save_jpeg(&reference_path, &reference, 95).unwrap();

    run(
        directory,
        &[
            "fit",
            "positive.dng",
            "positive-reference.jpg",
            "--output",
            "fitted.jpg",
        ],
    );
    let settings = inspect(directory, "positive.dng");
    let CurveSet::Monochrome { gray } = &settings.curves else {
        panic!("Expected a monochrome curve");
    };
    assert!(gray.first().unwrap()[1] < gray.last().unwrap()[1]);
    assert!(gray.windows(2).all(|pair| pair[0][1] <= pair[1][1]));
    assert_eq!(settings.rotation, 0.0);
    assert_eq!(settings.crop, [0.0, 0.0, 1.0, 1.0]);
    assert_eq!(load_dng(&dng).unwrap(), original);

    run(
        directory,
        &["render", "positive.dng", "--output", "rendered.jpg"],
    );
    let rendered = decoded_jpeg(&directory.join("rendered.jpg"));
    assert_eq!(rendered, decoded_jpeg(&directory.join("fitted.jpg")));
    assert_reference_match(&rendered, &decoded_jpeg(&reference_path), 6.0);
}

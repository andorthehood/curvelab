use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use curvelab_core::{
    color::{ColorTransform, WorkingColorSpace},
    dng::load_dng,
    embedded::write_settings,
    jpeg::save_jpeg,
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

fn run_failure(directory: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_curvelab"))
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "curvelab {args:?} unexpectedly succeeded"
    );
    String::from_utf8(output.stderr).unwrap()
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
fn copy_settings_copies_only_selected_keys_and_preserves_images() {
    let temp = with_fixtures(&["color-negative.dng", "monochrome-negative.dng"]);
    let directory = temp.path();
    let source = directory.join("color-negative.dng");
    let destination = directory.join("monochrome-negative.dng");
    let source_image = load_dng(&source).unwrap();
    let destination_image = load_dng(&destination).unwrap();
    let mut source_settings = Settings::new(
        90.0,
        [0.1, 0.2, 0.9, 0.8],
        ColorTransform::new(WorkingColorSpace::DisplayP3),
        CurveSet::rgb(
            vec![[0.0, 1.0], [0.3, 0.7], [1.0, 0.0]],
            vec![[0.0, 1.0], [0.5, 0.8], [1.0, 0.0]],
            vec![[0.0, 1.0], [1.0, 0.0]],
        ),
    );
    source_settings.color.transform.input_adjustment_matrix[0] = [0.9, 0.1, 0.0];
    source_settings
        .retouches
        .push(RetouchOperation::Clone(RetouchSpot {
            source: [0.2, 0.2],
            mask: RetouchMask::Ellipse {
                destination: [0.4, 0.5],
                radius: [0.04, 0.03],
            },
            feather: 0.25,
            opacity: 0.75,
        }));
    source_settings.gradients.push(Gradient {
        mask: GradientMask::Linear {
            zero: [0.2, 0.2],
            full: [0.5, 0.4],
        },
        exposure_stops: 0.4,
    });
    write_settings(&source, &source_settings, false).unwrap();
    let source_bytes = fs::read(&source).unwrap();

    run(
        directory,
        &[
            "copy-settings",
            "color-negative.dng",
            "monochrome-negative.dng",
        ],
    );
    let copied = inspect(directory, "monochrome-negative.dng");
    assert_eq!(copied.color, source_settings.color);
    assert_eq!(copied.version, SETTINGS_VERSION);
    assert_eq!(copied.geometry.rotation, 0.0);
    assert_eq!(copied.geometry.crop, [0.0, 0.0, 1.0, 1.0]);
    assert!(copied.retouches.is_empty());
    assert!(copied.gradients.is_empty());
    assert_eq!(load_dng(&destination).unwrap(), destination_image);
    assert_eq!(fs::read(&source).unwrap(), source_bytes);
    assert!(!directory.join("monochrome-negative.matched.jpg").exists());

    // Both an identical copy and a refused overwrite leave the destination intact.
    let bytes = fs::read(&destination).unwrap();
    let modified = fs::metadata(&destination).unwrap().modified().unwrap();
    let output = run(
        directory,
        &[
            "copy-settings",
            "color-negative.dng",
            "monochrome-negative.dng",
        ],
    );
    assert!(output.contains("already up to date"));
    assert_eq!(fs::read(&destination).unwrap(), bytes);
    assert_eq!(
        fs::metadata(&destination).unwrap().modified().unwrap(),
        modified
    );

    let mut geometry_args = vec![
        "copy-settings",
        "color-negative.dng",
        "monochrome-negative.dng",
        "--keys",
        "color,geometry.crop",
        "--keys",
        "geometry.rotation",
    ];
    assert!(run_failure(directory, &geometry_args).contains("--force"));
    assert_eq!(fs::read(&destination).unwrap(), bytes);
    let mut expected = copied;
    let copy_key = |key: &str| {
        run(
            directory,
            &[
                "copy-settings",
                "color-negative.dng",
                "monochrome-negative.dng",
                "--keys",
                key,
                "--force",
            ],
        );
        inspect(directory, "monochrome-negative.dng")
    };
    expected.geometry.crop = source_settings.geometry.crop;
    assert_eq!(copy_key("geometry.crop"), expected);
    expected.geometry.rotation = source_settings.geometry.rotation;
    assert_eq!(copy_key("geometry.rotation"), expected);
    geometry_args.push("--force");
    run(directory, &geometry_args);
    assert_eq!(inspect(directory, "monochrome-negative.dng"), expected);

    // A nested selector updates the matrix independently of the profile.
    source_settings.color.transform = ColorTransform::new(WorkingColorSpace::AdobeRgb);
    source_settings.color.transform.input_adjustment_matrix[0] = [0.8, 0.1, 0.1];
    source_settings.color.curves = CurveSet::rgb(
        vec![[0.0, 0.0], [1.0, 0.9]],
        vec![[0.0, 0.0], [1.0, 0.8]],
        vec![[0.0, 0.0], [1.0, 0.7]],
    );
    write_settings(&source, &source_settings, true).unwrap();
    let source_bytes = fs::read(&source).unwrap();
    run(
        directory,
        &[
            "copy-settings",
            "color-negative.dng",
            "monochrome-negative.dng",
            "--keys",
            "color.curves,color.transform.input_adjustment_matrix",
            "--force",
        ],
    );
    expected.color.curves = source_settings.color.curves.clone();
    expected.color.transform.input_adjustment_matrix =
        source_settings.color.transform.input_adjustment_matrix;
    assert_eq!(inspect(directory, "monochrome-negative.dng"), expected);
    assert_eq!(
        expected.color.transform.working_color_space,
        WorkingColorSpace::DisplayP3
    );

    expected.color.transform = source_settings.color.transform.clone();
    assert_eq!(copy_key("color.transform"), expected);
    assert!(
        run_failure(
            directory,
            &[
                "copy-settings",
                "color-negative.dng",
                "monochrome-negative.dng",
                "--keys",
                "color.color_transform",
                "--force"
            ]
        )
        .contains("Unknown source settings key")
    );
    let bytes = fs::read(&destination).unwrap();
    let output = run(
        directory,
        &[
            "copy-settings",
            "color-negative.dng",
            "monochrome-negative.dng",
            "--keys",
            "color.curves.interpolation",
        ],
    );
    assert!(output.contains("already up to date"));
    assert!(
        run_failure(
            directory,
            &[
                "copy-settings",
                "color-negative.dng",
                "monochrome-negative.dng",
                "--keys",
                "color.curve_interpolation",
            ],
        )
        .contains("Unknown source settings key")
    );
    run_failure(
        directory,
        &[
            "copy-settings",
            "color-negative.dng",
            "monochrome-negative.dng",
            "--keys",
            "color.curves.red.0",
            "--force",
        ],
    );
    assert_eq!(fs::read(&destination).unwrap(), bytes);
    assert_eq!(fs::read(&source).unwrap(), source_bytes);
    assert_eq!(load_dng(&source).unwrap(), source_image);
    assert_eq!(load_dng(&destination).unwrap(), destination_image);
    run(
        directory,
        &[
            "render",
            "monochrome-negative.dng",
            "--output",
            "copied.jpg",
        ],
    );
    assert!(directory.join("copied.jpg").is_file());

    // A single nested key can initialize an untouched DNG with sensible defaults.
    let fresh = directory.join("fresh.dng");
    fs::copy(fixture_directory().join("color-negative.dng"), &fresh).unwrap();
    let fresh_image = load_dng(&fresh).unwrap();
    run(
        directory,
        &[
            "copy-settings",
            "color-negative.dng",
            "fresh.dng",
            "--keys",
            "color.transform.input_adjustment_matrix",
        ],
    );
    let identity = vec![[0.0, 0.0], [1.0, 1.0]];
    let mut fresh_expected = Settings::new(
        0.0,
        [0.0, 0.0, 1.0, 1.0],
        ColorTransform::prophoto(),
        CurveSet::rgb(identity.clone(), identity.clone(), identity),
    );
    fresh_expected.color.transform.input_adjustment_matrix =
        source_settings.color.transform.input_adjustment_matrix;
    assert_eq!(inspect(directory, "fresh.dng"), fresh_expected);

    run(
        directory,
        &[
            "copy-settings",
            "color-negative.dng",
            "fresh.dng",
            "--keys",
            "retouches,gradients",
            "--force",
        ],
    );
    run(
        directory,
        &[
            "copy-settings",
            "color-negative.dng",
            "fresh.dng",
            "--keys",
            "geometry",
            "--force",
        ],
    );
    fresh_expected.geometry = source_settings.geometry.clone();
    fresh_expected.retouches = source_settings.retouches.clone();
    fresh_expected.gradients = source_settings.gradients.clone();
    assert_eq!(inspect(directory, "fresh.dng"), fresh_expected);
    assert_eq!(load_dng(&fresh).unwrap(), fresh_image);
    assert_eq!(fs::read(&source).unwrap(), source_bytes);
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
            "--output",
            "initial.jpg",
        ],
    );
    let fitted = inspect(directory, "color-negative.dng");
    assert_eq!(fitted.version, SETTINGS_VERSION);
    assert_eq!(
        fitted.color.transform.working_color_space,
        WorkingColorSpace::ProPhotoRgb
    );
    assert_eq!(fitted.geometry.rotation, 0.0);
    assert_eq!(fitted.geometry.crop, [0.0, 0.0, 1.0, 1.0]);
    assert!(matches!(fitted.color.curves, CurveSet::Rgb { .. }));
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
    assert_eq!(migrated.color, fitted.color);
    assert_eq!(migrated.geometry.crop, fitted.geometry.crop);
    assert_eq!(migrated.geometry.rotation, fitted.geometry.rotation);

    // Refitting must calculate geometry from the current image pair, even
    // when it preserves the previously embedded retouches and gradients.
    let mut stale_geometry = migrated;
    stale_geometry.geometry.rotation = 180.0;
    stale_geometry.geometry.crop = [0.1, 0.1, 0.9, 0.9];
    write_settings(&dng, &stale_geometry, true).unwrap();

    run(
        directory,
        &[
            "fit",
            "color-negative.dng",
            "color-reference.jpg",
            "--force",
            "--preserve-edits",
            "--output",
            "refit.jpg",
        ],
    );
    let refitted = inspect(directory, "color-negative.dng");
    assert_eq!(refitted.retouches, expected_retouches);
    assert_eq!(refitted.gradients, expected_gradients);
    assert_eq!(refitted.geometry.crop, fitted.geometry.crop);
    assert_eq!(refitted.geometry.rotation, fitted.geometry.rotation);
    assert!(matches!(refitted.color.curves, CurveSet::Rgb { .. }));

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
                "--working-color-space",
                name,
                "--max-control-points",
                "4",
                "--output",
                "fitted.jpg",
                "--force",
            ],
        );
        let mut settings = inspect(directory, &dng);
        assert_eq!(settings.color.transform.working_color_space, space);
        let expected_status = if settings.color.transform == ColorTransform::new(space) {
            "identity retained"
        } else {
            "adjustment accepted"
        };
        assert!(fitted_output.contains(&format!("Matrix fit: perceptual ({expected_status})")));
        run(
            directory,
            &["render", &dng, "--output", "rendered.jpg", "--force"],
        );
        let fitted = decoded_jpeg(&directory.join("fitted.jpg"));
        assert_eq!(fitted, decoded_jpeg(&directory.join("rendered.jpg")));
        assert_eq!(fitted.dimensions(), (384, 256));

        if space == WorkingColorSpace::DisplayP3 {
            settings.color.transform.input_adjustment_matrix[0] = [0.98, 0.02, 0.0];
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

    let fitted_output = run(
        directory,
        &[
            "fit",
            "color-negative.dng",
            "color-reference.jpg",
            "--max-control-points",
            "4",
            "--output",
            "fitted.jpg",
        ],
    );
    let settings = inspect(directory, "color-negative.dng");
    assert!(matches!(settings.color.curves, CurveSet::Rgb { .. }));
    settings.color.transform.prepare().unwrap();
    let expected_status = if settings.color.transform == identity {
        "identity retained"
    } else {
        "adjustment accepted"
    };
    assert!(fitted_output.contains(&format!("Matrix fit: perceptual ({expected_status})")));

    run(
        directory,
        &["render", "color-negative.dng", "--output", "rendered.jpg"],
    );
    let fitted = decoded_jpeg(&directory.join("fitted.jpg"));
    assert_eq!(fitted, decoded_jpeg(&directory.join("rendered.jpg")));
    assert_eq!(fitted.dimensions(), original.dimensions());
    assert_eq!(inspect(directory, "color-negative.dng"), settings);
    assert_eq!(load_dng(&source).unwrap(), original);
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
            "--output",
            "fitted.jpg",
        ],
    );
    let settings = inspect(directory, "monochrome-negative.dng");
    assert_eq!(settings.version, SETTINGS_VERSION);
    assert_eq!(settings.geometry.rotation, 0.0);
    assert_eq!(settings.geometry.crop, [0.0, 0.0, 1.0, 1.0]);
    let CurveSet::Monochrome { gray, .. } = &settings.color.curves else {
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
            "--max-control-points",
            "6",
            "--output",
            "half.jpg",
        ],
    );
    assert!(half_resolution.contains("Optimizer downsampling factor: 2"));
    assert!(half_resolution.contains("Matrix fit: perceptual (identity retained)"));
    let half_settings = inspect(directory, "monochrome-negative.dng");
    assert_eq!(half_settings.color.transform, ColorTransform::prophoto());

    let native_resolution = run(
        directory,
        &[
            "fit",
            "monochrome-negative.dng",
            "monochrome-reference.jpg",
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
    assert_eq!(native_settings.color.transform, ColorTransform::prophoto());
    assert_ne!(half_settings.color.curves, native_settings.color.curves);
    assert_eq!(
        half_settings.geometry.rotation,
        native_settings.geometry.rotation
    );
    assert_eq!(half_settings.geometry.crop, native_settings.geometry.crop);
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
    let CurveSet::Monochrome { gray, .. } = &settings.color.curves else {
        panic!("Expected a monochrome curve");
    };
    assert!(gray.first().unwrap()[1] < gray.last().unwrap()[1]);
    assert!(gray.windows(2).all(|pair| pair[0][1] <= pair[1][1]));
    assert_eq!(settings.geometry.rotation, 0.0);
    assert_eq!(settings.geometry.crop, [0.0, 0.0, 1.0, 1.0]);
    assert_eq!(load_dng(&dng).unwrap(), original);

    run(
        directory,
        &["render", "positive.dng", "--output", "rendered.jpg"],
    );
    let rendered = decoded_jpeg(&directory.join("rendered.jpg"));
    assert_eq!(rendered, decoded_jpeg(&directory.join("fitted.jpg")));
    assert_reference_match(&rendered, &decoded_jpeg(&reference_path), 6.0);
}

fn debug_report(directory: &Path) -> serde_json::Value {
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(directory.join("report.json")).unwrap()).unwrap();
    assert!(report["input_dimensions"].is_array());
    assert!(report["output_dimensions"].is_array());
    assert!(report["geometry"].is_object());
    assert!(report["endpoints"].is_object() || report["endpoints"].is_array());
    assert!(report["retouches"].is_number());
    assert!(report["gradients"].is_number());
    let timings = report["timings_ms"].as_object().unwrap();
    assert!(timings.len() > 1);
    assert!(timings.values().all(|value| value.as_f64().unwrap() >= 0.0));
    report
}

#[test]
fn diagnostics_preserve_rgb_and_monochrome_settings_and_pixels() {
    for (dng, reference, monochrome) in [
        ("color-negative.dng", "color-reference.jpg", false),
        ("monochrome-negative.dng", "monochrome-reference.jpg", true),
    ] {
        let temp = with_fixtures(&[dng, reference]);
        let directory = temp.path();
        fs::copy(directory.join(dng), directory.join("debug.dng")).unwrap();
        run(directory, &["fit", dng, reference, "--output", "fit.jpg"]);
        run(
            directory,
            &[
                "fit",
                "debug.dng",
                reference,
                "--output",
                "debug-fit.jpg",
                "--debug-dir",
                "fit-report",
            ],
        );
        let fitted = inspect(directory, dng);
        assert_eq!(inspect(directory, "debug.dng"), fitted);
        let normal = decoded_jpeg(&directory.join("fit.jpg"));
        assert_eq!(decoded_jpeg(&directory.join("debug-fit.jpg")), normal);

        let fit_dir = directory.join("fit-report");
        let fit = debug_report(&fit_dir);
        assert_eq!(
            fit["output_dimensions"],
            serde_json::json!([normal.width(), normal.height()])
        );
        assert!(fit["alignment"]["selected_polarity"].is_string());
        let selected = fit["alignment"]["selected_polarity"].as_str().unwrap();
        let alignment = &fit["alignment"][selected];
        assert!(
            alignment["correspondences"].as_u64().unwrap()
                >= alignment["inliers"].as_u64().unwrap()
        );
        assert!(
            alignment["median_residual_reference_pixels"]
                .as_f64()
                .unwrap()
                >= 0.0
        );
        assert_eq!(
            fit["matrix"]["final_matrix"],
            serde_json::json!(fitted.color.transform.input_adjustment_matrix)
        );
        assert!(fit["matrix"]["final_errors"]["mean_absolute_rgb"].is_number());
        assert!(fit["matrix"]["final_errors"]["mean_oklab"].is_number());
        assert!(fit["fitting"]["sample_pairs"].as_u64().unwrap() > 0);
        assert!(!fit["fitting"]["candidates"].as_array().unwrap().is_empty());
        assert_eq!(fit["matrix"]["status"] == "skipped", monochrome);
        let preview = decoded_jpeg(&fit_dir.join("final.jpg"));
        assert!(preview.width() <= 800);
        for name in [
            "aligned-source.jpg",
            "reference.jpg",
            "curve-only.jpg",
            "difference.png",
        ] {
            assert_eq!(
                image::open(fit_dir.join(name))
                    .unwrap()
                    .to_rgb8()
                    .dimensions(),
                preview.dimensions()
            );
        }
        let matrix = fit_dir.join("matrix-candidate.jpg");
        if monochrome {
            assert!(!matrix.exists());
        } else {
            assert_eq!(decoded_jpeg(&matrix).dimensions(), preview.dimensions());
        }

        let embedded = fs::read(directory.join("debug.dng")).unwrap();
        run(
            directory,
            &["render", "debug.dng", "--output", "render.jpg"],
        );
        run(
            directory,
            &[
                "render",
                "debug.dng",
                "--output",
                "debug-render.jpg",
                "--debug-dir",
                "render-report",
            ],
        );
        assert_eq!(fs::read(directory.join("debug.dng")).unwrap(), embedded);
        assert_eq!(decoded_jpeg(&directory.join("render.jpg")), normal);
        assert_eq!(decoded_jpeg(&directory.join("debug-render.jpg")), normal);
        let render_dir = directory.join("render-report");
        let render = debug_report(&render_dir);
        assert_eq!(render["output_dimensions"], fit["output_dimensions"]);
        assert_eq!(render["geometry"], fit["geometry"]);
        for stage in [
            "decoding",
            "retouching",
            "gradients",
            "geometry",
            "curves_and_color_conversion",
            "encoding",
            "total",
        ] {
            assert!(render["timings_ms"][stage].is_number());
        }
        for key in ["alignment", "fitting", "matrix"] {
            assert!(render.get(key).is_none());
        }
        assert!(!render_dir.join("difference.png").exists());
        assert!(!render_dir.join("reference.jpg").exists());
        assert!(decoded_jpeg(&render_dir.join("final.jpg")).width() <= 800);
    }
}

#[test]
fn diagnostics_refuse_existing_directories_even_with_force() {
    let temp = with_fixtures(&["monochrome-negative.dng", "monochrome-reference.jpg"]);
    let directory = temp.path();
    let dng = "monochrome-negative.dng";
    let reference = "monochrome-reference.jpg";
    run(
        directory,
        &["fit", dng, reference, "--output", "original.jpg"],
    );
    let embedded = fs::read(directory.join(dng)).unwrap();
    let debug = directory.join("debug");
    fs::create_dir(&debug).unwrap();
    fs::write(debug.join("report.json"), b"keep this report").unwrap();

    for mut args in [vec!["fit", dng, reference], vec!["render", dng]] {
        args.extend(["--debug-dir", "debug", "--force", "--output", "new.jpg"]);
        run_failure(directory, &args);
        assert_eq!(
            fs::read(debug.join("report.json")).unwrap(),
            b"keep this report"
        );
        assert_eq!(fs::read(directory.join(dng)).unwrap(), embedded);
        assert!(!directory.join("new.jpg").exists());
    }
    run_failure(
        directory,
        &[
            "fit",
            dng,
            reference,
            "--force",
            "--output",
            "new.jpg",
            "--debug-dir",
            "new.jpg/report",
        ],
    );
    assert!(!directory.join("new.jpg").exists());
    assert_eq!(fs::read(directory.join(dng)).unwrap(), embedded);
}

#[test]
fn diagnostics_report_failed_decoding_without_publishing_outputs() {
    let temp = with_fixtures(&["monochrome-reference.jpg"]);
    let directory = temp.path();
    fs::write(directory.join("broken.dng"), b"broken").unwrap();
    run_failure(
        directory,
        &[
            "fit",
            "broken.dng",
            "monochrome-reference.jpg",
            "--force",
            "--debug-dir",
            "reports/failed",
        ],
    );
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(directory.join("reports/failed/report.json")).unwrap())
            .unwrap();
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("Cannot load the linear DNG")
    );
    assert_eq!(fs::read(directory.join("broken.dng")).unwrap(), b"broken");
    assert!(!directory.join("broken.matched.jpg").exists());
}

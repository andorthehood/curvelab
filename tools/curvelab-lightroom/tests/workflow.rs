use std::{fs, path::Path, process::Command};

use curvelab_lightroom::embedded::read_settings;
use model::settings::{Gradient, GradientMask, RetouchMask, RetouchOperation, RetouchSpot};

fn migrate(dng: &Path, command: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_curvelab-lightroom"))
        .arg(command)
        .arg(dng)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{command} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn imports_color_negative_edits_once() {
    let temp = tempfile::tempdir().unwrap();
    let dng = temp.path().join("color-negative.dng");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/color-negative.dng"),
        &dng,
    )
    .unwrap();
    let original = rawler::decode_file(&dng).unwrap();
    let fitted = read_settings(&dng).unwrap();
    assert!(fitted.retouches.is_empty());
    assert!(fitted.gradients.is_empty());

    migrate(&dng, "retouching");
    migrate(&dng, "gradients");
    let migrated = read_settings(&dng).unwrap();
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
    let decoded = rawler::decode_file(&dng).unwrap();
    assert_eq!(decoded.width, original.width);
    assert_eq!(decoded.height, original.height);
    assert_eq!(decoded.data.as_f32(), original.data.as_f32());

    let embedded_bytes = fs::read(&dng).unwrap();
    migrate(&dng, "retouching");
    migrate(&dng, "gradients");
    assert_eq!(fs::read(&dng).unwrap(), embedded_bytes);
}

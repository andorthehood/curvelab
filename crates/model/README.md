# model

Defines CurveLab’s version 1 edit settings and the math for evaluating curves and color transforms on individual samples. The crate has three public modules.

## [settings](src/settings.rs)

- `Settings::new` creates an edit set from rotation, crop, a color transform and curves. `Settings::from_json` and `Settings::to_json` validate the settings when reading and writing JSON.
- `Settings::validate` checks the complete edit set. `validate_format` checks only `SETTINGS_VERSION`, and `validate_geometry` checks rotation and normalized crop bounds.
- `GeometrySettings` and `ColorSettings` group the global edits. `CurveSet::rgb` and `CurveSet::monochrome` construct curves with a `CurveInterpolation` method. `DisplayColorSpace` identifies the output space.
- `RetouchOperation` stores ordered clone, heal and patch edits. `RetouchMode`, `RetouchSpot` and `RetouchMask` describe donor edits. `SavedPatch`, `PatchMask` and `PatchTransferFunction` describe stored replacements. `Gradient` and `GradientMask` describe local exposure edits.

## [bezier](src/bezier.rs)

`PreparedBezier::new` validates anchors and prepares a monotone curve. `evaluate` maps an input coordinate through that curve.

## [color](src/color.rs)

- `WorkingColorSpace` provides the named spaces, each with a `label` and `base_matrix`. `ColorTransform::new` and `ColorTransform::prophoto` construct transforms. `effective_input_matrix` combines the base matrix with the input adjustment.
- `ColorTransform::prepare` validates the transform and returns a `PreparedTransform`. Use `to_working_rgb` or `to_working_gray` for linear inputs and `reference_to_working` or `reference_gray_to_working` for encoded sRGB references.
- `from_working_rgb` and `from_working_gray` return encoded sRGB. `from_working_linear_rgb` returns linear sRGB. To split that conversion into steps, use `decode_working` per channel and then `linear_working_to_srgb` on the RGB triplet.
- `PreparedRgb::new` combines a prepared transform with three curves. `linear_srgb` returns floating-point linear RGB and `srgb8` returns encoded 8-bit RGB.
- `srgb_encode` and `srgb_decode` convert individual channels. `oklab`, `srgb_to_oklab` and `srgb8_to_oklab` convert linear, encoded and 8-bit sRGB respectively to OKLab.

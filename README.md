# CurveLab

A Rust CLI for recovering editable color and monochrome curves from linear DNGs and reference JPEGs. CurveLab infers rotation and crop from the images, fits curves in a selectable RGB working space (ProPhoto RGB by default), stores the edits in the DNG's XMP metadata, and exports at the cropped image's native resolution.

The [`curvelab-cli` application](apps/cli/) uses [`curvelab-core`](crates/curvelab-core/) for image processing and DNG updates. Two private workspace crates handle [settings and color math](crates/model/) and [TIFF metadata and BigTable storage](crates/dng_tiff/). The standalone [Lightroom importer](tools/curvelab-lightroom/) converts Adobe XMP edits into embedded CurveLab settings.

CurveLab currently accepts linear RGB and monochrome DNGs from scanners or cameras. Camera mosaic DNGs require demosaicing first; built-in demosaicing is a future addition.

## Build

Install Rust 1.89 or newer, Git LFS, OpenCV 4 (including `imgproc`, `features2d`, and `calib3d`), Clang/libclang, and pkg-config or CMake. Little CMS is used for reference JPEG color profiles. Run `git lfs install` before cloning to retrieve the synthetic image fixtures. In an existing checkout, run `git lfs pull`.

On macOS with Homebrew:

```sh
brew install opencv pkgconf git-lfs
git lfs install
git lfs pull
cargo build --release --locked
```

On Debian/Ubuntu:

```sh
sudo apt install build-essential clang libclang-dev libopencv-dev pkg-config git-lfs
git lfs install
git lfs pull
cargo build --release --locked
```

The executable is `target/release/curvelab`. You can also install it from the workspace root with `cargo install --path apps/cli --locked`. See the [OpenCV Rust installation instructions](https://github.com/twistedfall/opencv-rust/blob/master/INSTALL.md) for other platforms or custom OpenCV installations.

To import Lightroom edits, build the separate CLI from the repository root.

```sh
cargo build --manifest-path tools/curvelab-lightroom/Cargo.toml --release --locked
```

The executable is `tools/curvelab-lightroom/target/release/curvelab-lightroom`. To install it, run `cargo install --path tools/curvelab-lightroom --locked`.

## Try the synthetic examples

Two entirely synthetic linear DNG/reference JPEG pairs are available in [`apps/cli/tests/fixtures`](apps/cli/tests/fixtures), totaling under 800 KB. They are also used by the CLI integration tests.

![Synthetic color reference](apps/cli/tests/fixtures/color-reference.jpg)

The RGB example contains a clone spot and a linear exposure gradient recorded in Lightroom XMP. Try the entire fitting, migration and rendering workflow from the repository root after building both CLIs. Copy the DNG into a temporary directory because fitting and migration embed settings in the input file.

```sh
demo_dir=$(mktemp -d)
cp apps/cli/tests/fixtures/color-negative.dng "$demo_dir/color-negative.dng"
target/release/curvelab fit "$demo_dir/color-negative.dng" apps/cli/tests/fixtures/color-reference.jpg
tools/curvelab-lightroom/target/release/curvelab-lightroom retouching "$demo_dir/color-negative.dng"
tools/curvelab-lightroom/target/release/curvelab-lightroom gradients "$demo_dir/color-negative.dng"
target/release/curvelab fit "$demo_dir/color-negative.dng" apps/cli/tests/fixtures/color-reference.jpg --force --preserve-edits
target/release/curvelab render "$demo_dir/color-negative.dng" -o "$demo_dir/rendered.jpg"
```

The rendered image is `$demo_dir/rendered.jpg`. For a minimal fitting example using a monochrome DNG without Lightroom metadata, use the [monochrome reference](apps/cli/tests/fixtures/monochrome-reference.jpg) and its paired DNG.

```sh
cp apps/cli/tests/fixtures/monochrome-negative.dng "$demo_dir/monochrome-negative.dng"
target/release/curvelab fit "$demo_dir/monochrome-negative.dng" apps/cli/tests/fixtures/monochrome-reference.jpg
```

## CLI

```sh
curvelab fit input.dng reference.jpg
curvelab render input.dng -o photo.jpg
curvelab inspect input.dng
curvelab copy-settings input.dng next-input.dng
```

The fit command updates `input.dng` with the fitted settings and creates `input.matched.jpg`. The render command reads the embedded settings directly from the DNG. Change the JPEG path with `--output`. Replacing existing embedded settings or output JPEGs requires `--force`.

`inspect` prints the embedded JSON on standard output. To apply manually edited settings, use `curvelab set input.dng --force` and provide valid version 1 JSON on standard input. This updates the DNG metadata; render again to create an updated JPEG.

### Copy settings between DNGs

Use `copy-settings` to reuse an existing color grade on another DNG. It copies selected embedded settings from the source DNG to the destination DNG. The source must contain current CurveLab settings. The default selection is the complete `color` object, including the named working color space, input adjustment matrix and curves. Rendering the destination is a separate command.

```sh
curvelab copy-settings graded.dng next-input.dng
curvelab render next-input.dng -o next-photo.jpg
```

Add `--keys` to select other top-level settings or narrower dot-separated object paths. The flag accepts comma-separated keys and can be repeated. Anchor arrays, matrices and lists of local edits are copied in their entirety. A nested path must exist in both settings objects. Copy `color.curves` as a whole to transfer the interpolation method and anchors together, including when changing between RGB and monochrome.

```sh
curvelab copy-settings graded.dng next-input.dng --keys color,geometry --force
curvelab copy-settings graded.dng next-input.dng --keys color.curves --keys color.transform.input_adjustment_matrix --force
curvelab copy-settings graded.dng next-input.dng --keys retouches,gradients --force
```

If the destination has embedded settings, unselected values are preserved and replacing different selected values requires `--force`. An identical copy leaves the destination intact. A DNG without embedded settings starts with identity RGB curves, standard ProPhoto RGB, an identity input adjustment matrix, zero rotation, the full image crop and empty retouch and gradient lists, with selected values copied over those defaults.

Copied monochrome curves require a neutral destination image when rendering. Use RGB curves for color DNGs.

Selecting `retouches` also transfers any referenced saved-patch image and alpha-mask blocks from the source DNG's BigTable. Saved patches retain their uncropped pixel coordinates, and each patch target rectangle must fit within the destination's uncropped decoded image. Out-of-bounds targets, missing patch blocks or conflicting destination digests cause the copy to fail. The command validates copied settings and referenced patches before atomically updating the destination metadata. Both DNGs retain their original image samples.

### Import Lightroom edits

After fitting a DNG, run `curvelab-lightroom retouching input.dng` to import Lightroom clones, heals and Remove tool patches (including Firefly removals) from the DNG's embedded Adobe Camera Raw XMP. It updates the ordered retouch list in the current CurveLab settings and preserves the original Adobe metadata and image data. Repeating an identical migration or migrating a photo without supported retouching leaves the settings unchanged. Use `--force` to replace a different existing retouch list when Lightroom supplies operations.

The current version 1 settings require `retouches` and `gradients` arrays. Fitting creates empty edit lists by default. Use `fit --force --preserve-edits` to refit with the current embedded edits.

The migration supports elliptical spots and painted brush strokes in Lightroom's structured clone and classical heal metadata, as well as elliptical entries in its older spot list. Remove tool patches reuse the selected replacement image stored in the DNG BigTable. Generated removals reference their stored alpha image, and non-generative removals use the stored brush or ellipse geometry. Unsupported operations are reported and skipped. Invalid retouch masks or missing referenced patch data produce an error.

The `render` command applies retouch operations in their saved sequence on the decoded linear DNG pixels, before rotation, crop and tone curves. A common ordered list preserves dependencies between overlapping clones, heals and removal patches. A later operation sees the result of earlier operations. The importer retains the XMP sequence of all supported retouches. Adobe groups retouching before geometry and global adjustments in its [recommended editing order](https://helpx.adobe.com/camera-raw/desktop/ai-and-generative-features/ai-edit-status.html).

Cloning copies translated donor pixels with bilinear interpolation. Healing transfers the donor texture while matching the destination tone using harmonic color correction with fixed boundary values. Both modes blend using the spot's feather and opacity, and source areas may extend beyond the saved crop.

Run `curvelab-lightroom gradients input.dng` after fitting to import exposure-only linear and radial gradients from Lightroom's mask corrections. The command updates the gradient list, preserving other CurveLab settings, Adobe metadata and image data. Identical imports are a no-op, and replacing a different existing gradient list requires `--force`.

For photos whose reference JPEG includes local edits, refit the global curves using the imported edits. This keeps local exposure changes from influencing the fitted global tone curves.

```sh
curvelab fit input.dng reference.jpg
curvelab-lightroom retouching input.dng
curvelab-lightroom gradients input.dng
curvelab fit input.dng reference.jpg --force --preserve-edits
```

The refit uses the current CurveLab retouches and gradients on the uncropped linear image, then the automatically detected rotation and crop. Subsequent renders apply the same edit pipeline. The Lightroom gradient importer reads the mask geometry and converts `LocalExposure2012`, correction amount and mask strength to exposure stops. It supports individual linear or elliptical radial masks with exposure adjustments. Other local correction parameters and compound supported masks are reported as unsupported.

### Curve fitting

Automatic fitting works with both positives and negatives. It determines the direction of each curve from corresponding pixels in the DNG and reference image.

Fitting initializes monotonic curves from corresponding pixels after alignment, then refines both coordinates of the anchors against perceptual OKLab color differences. It jointly optimizes the selected RGB curve anchors and input adjustment matrix, with additional weight given to uncommon color groups across hue, lightness and chroma.

Select the curve working space with `--working-color-space prophoto-rgb` (the default), `adobe-rgb`, `display-p3`, `rec2020`, or `linear-srgb`. The reference colors and rendered JPEG use sRGB in every case.

Input matrix fitting minimizes perceptual OKLab error. Neutral monochrome DNGs and references use a single gray curve with the identity matrix and skip joint RGB matrix optimization.

Matrix fitting compares the candidate render with the curve-only render, measuring both mean absolute RGB error and mean OKLab error against the reference on an area-resampled preview up to 800 pixels wide. A candidate is accepted when at least one error decreases and neither increases. Otherwise, the curve-only fit is retained. To customize the relative input adjustment matrix, edit the `color.transform.input_adjustment_matrix` field in the settings JSON and apply it with `curvelab set`.

The initial paired fit uses a reduced-resolution version of the images. Optimization uses up to 12,000 corresponding pixel pairs, selected reproducibly from the aligned images. `--downsample` sets the optimizer sampling factor, with a default of 2 that halves each dimension of the smaller aligned image. The factor can be fractional and must be at least 1. Use `--downsample 1` to sample at native resolution. In that case, when the images have different resolutions, optimization samples the smaller pixel grid and selects the nearest corresponding native pixels from the other image.

Rendering uses the cropped image at full resolution. `--points` sets the number of initial fitted samples per channel (65 by default). CurveLab selects the fewest Bézier anchors that meet the control-point tolerance. More than six anchors can be retained when a richer fit improves the reference match.

The default tolerance is 12 out of 255 RGB levels. It limits the largest absolute difference in any RGB channel at any pixel of an 800-pixel-wide sRGB preview, compared with the fitting baseline. The optimizer evaluates richer candidate curves and uses the best fit according to its reference loss. Reductions below six anchors also have to satisfy the tolerance relative to the six-point fit used during calibration.

Set a different tolerance with `--control-point-tolerance` (0 requires identical previews). An optional `--max-control-points` sets an upper limit per curve; 0 retains all fitted points. `--quality` controls JPEG output quality (95 by default).

The tolerance was calibrated with eight digitized film negatives, including monochrome, flash, sunlight, and retouched examples. Each photograph was fitted with two through six anchors per curve, exported at JPEG quality 95, and visually compared against its six-point render at 800 pixels wide. The smallest maximum channel difference among visually rejected fits was 14 RGB levels in the exported previews. Remeasuring every rejected fit with the runtime's uncompressed, area-resampled sRGB previews moved that boundary to 13. The default of 12 is the largest integer below the most sensitive observed boundary. With a six-point baseline, it matches five of the visually preferred counts and conservatively keeps one extra point in the other three. This calibration is independent of the requested export quality.

A neutral monochrome DNG and neutral reference use one fitted gray curve. Its output remains monochrome. Color DNGs and tinted references use three independent RGB curves.

### Crop and rotation

The fitter aligns the images automatically, checking both contrast polarities and detecting the DNG’s rotation and crop. If the images share the same full-frame geometry, fitting uses the entire image. Geometry is relative to the stored image orientation.

`--trim` excludes a fraction from each edge of both aligned images during fitting. The saved geometry determines the actual output crop.

### Fit and render diagnostics

Use `--debug-dir` to save a JSON report and diagnostic images alongside the usual output.

```sh
curvelab fit input.dng reference.jpg --debug-dir debug/input-fit
curvelab render input.dng --debug-dir debug/input-render --output rendered.jpg
```

Choose a new directory for each run. CurveLab creates missing parents and refuses to reuse an existing directory, even with `--force`. If processing fails after the directory is created, `report.json` records the error and the measurements collected so far.

Both reports include input and output dimensions in pixels, rotation in degrees, normalized crop, the working space and input matrix, and counts of retouches and gradients. The `endpoints` arrays count red, green and blue samples at 0 and 255 in the final 8-bit sRGB image before JPEG compression. `timings_ms` gives elapsed milliseconds for the processing stages, including curves and color conversion together and JPEG encoding. The total includes preparing previews and publishing the normal outputs.

For a fit, inspect these sections in `report.json`.

- `alignment` records both contrast polarities, their correspondences and inliers, median inlier residuals in reference pixels, and any rejection messages. Check `selected_polarity` and the estimated geometry first if edges appear misaligned.
- `fitting` records the optimizer dimensions, pair count, trim, downsampling, initial curve directions and anchor candidates. The candidate limit is a ceiling per channel, with zero for dense curves. The actual counts appear under `anchors`. Lower scores indicate a better fit under the robust OKLab loss. The maximum differences from the baseline and six-point previews use 8-bit RGB levels. A null difference indicates that the check did not run.
- `matrix` reports the curve-only baseline, the evaluated matrices and curves, the selection reason and the final metrics. The joint optimizer score uses OKLab coordinates scaled by 100, with color balance and regularization. The preview metrics use mean absolute RGB error in 0–255 levels and mean Euclidean distance in unscaled OKLab. A monochrome fit reports a skipped matrix stage. The zero-based `preview_candidate` identifies the candidate in `matrix-candidate.jpg`.

The fit writes `aligned-source.jpg`, `reference.jpg`, `curve-only.jpg`, `final.jpg` and, when available, `matrix-candidate.jpg`. The source preview applies the sRGB transfer function directly to the aligned linear samples. The other previews show the reference and the rendered results. `difference.png` shows the absolute per-channel difference between the uncompressed final and reference previews, multiplied by four and capped at 255. Black indicates a match. Saved previews have a maximum edge of 800 pixels. Portrait previews may be reduced further from the fitting comparison grid.

The render writes `decoded.jpg`, `geometry.jpg` and `final.jpg`, plus `retouched.jpg` and `gradients.jpg` when those edits are present. The intermediate images use the same direct sRGB display conversion as the aligned source.

## Embedded settings

CurveLab stores the JSON value of the `Settings` property in the XMP namespace `https://github.com/andorthehood/curvelab/ns/1.0/`. DNG metadata updates preserve the original image samples and existing XMP properties. Settings are written to a temporary copy and checked before replacing the DNG.

Version 1 requires a `color` object, a `geometry` object with `rotation` and `crop`, and `retouches` and `gradients` arrays. The `color` object contains the display color space, working-space transform and a `curves` object with an explicit mode, interpolation method and anchor coordinates. Its `transform` requires both `working_color_space` and `input_adjustment_matrix`. The display color space defines the space used for matching the reference and encoding the rendered image. The current schema strictly requires this grouped layout and rejects unknown or missing fields.

```json
{
  "version": 1,
  "geometry": {
    "rotation": 0.35,
    "crop": [0.04, 0.12, 0.90, 0.94]
  },
  "color": {
    "display_color_space": "srgb",
    "transform": {
      "working_color_space": "prophoto_rgb",
      "input_adjustment_matrix": [
        [1, 0, 0],
        [0, 1, 0],
        [0, 0, 1]
      ]
    },
    "curves": {
      "mode": "rgb",
      "interpolation": "pchip_bezier",
      "red": [[0, 1], [0.2, 0.45], [1, 0]],
      "green": [[0, 1], [0.2, 0.6], [1, 0]],
      "blue": [[0, 1], [0.2, 0.7], [1, 0]]
    }
  },
  "retouches": [],
  "gradients": []
}
```

For monochrome settings, the `color.curves` object has this form:

```json
{
  "mode": "monochrome",
  "interpolation": "pchip_bezier",
  "gray": [[0, 1], [0.2, 0.55], [1, 0]]
}
```

The named working space defines the standard color conversion and transfer function. CurveLab interprets normalized linear DNG samples as linear sRGB. Let `P` be the standard matrix from linear sRGB to linear working RGB, and `A` be `input_adjustment_matrix`. The renderer first applies `A × P`, then applies the working-space transfer function to obtain the curve coordinates. After the curves, the renderer reverses the transfer function and applies the standard inverse matrix `P⁻¹` to convert to linear sRGB before encoding sRGB. The identity adjustment uses the standard working space. Input adjustments must be finite, invertible and preserve neutral gray (each row sums to 1). Values outside the supported channel range are clipped.

ProPhoto RGB uses D50 Bradford adaptation and its standard 1.8 gamma with a linear toe. Adobe RGB (1998) uses its 563/256 gamma, Display P3 uses the sRGB transfer function, Rec. 2020 uses the BT.2020-2 transfer function, and linear sRGB uses linear coordinates. See the [standard color conversion formulas](https://www.w3.org/TR/css-color-4/#color-conversion-code) and [BT.2020-2 specification](https://www.itu.int/rec/R-REC-BT.2020-2-201510-I).

Monochrome mode uses the neutral gray axis of the same working-space transfer function. Its matrix must preserve neutral gray, and the renderer applies the single intensity curve to a neutral input image and produces equal sRGB channels.

Each curve contains `[x, y]` Bézier anchors in the range 0–1 with strictly increasing x coordinates. `pchip_bezier` derives shape-preserving cubic Bézier tangents using piecewise cubic Hermite interpolation (PCHIP) and extends the endpoints constantly. Shifting a descending curve's x coordinates to the right brightens that channel. Coordinates and color transforms use double precision. Version 1 requires `color.curves.interpolation` to be `pchip_bezier` and `color.display_color_space` to be `srgb`. Export quality is provided separately through `--quality`.

The retouch array is empty for an unretouched fit. Classical spots specify their mode, `clone` or `heal`, and the donor and mask geometry. An elliptical clone has this structure:

```json
{
  "mode": "clone",
  "source": [0.75, 0.37],
  "mask": {
    "shape": "ellipse",
    "destination": [0.30, 0.38],
    "radius": [0.02, 0.02]
  },
  "feather": 0.0,
  "opacity": 1.0
}
```

The source and destination centers are normalized `[x, y]` coordinates in the uncropped decoded image, independent of EXIF orientation. Both ellipse radii are fractions of the image's longest edge. Feather is the fraction of the radius occupied by the smooth outer edge, and opacity is the maximum blend amount. Both are in the range 0–1.

A brush mask stores its drawn dabs in order as normalized positions and one radius measured against the longest edge:

```json
{
  "mode": "heal",
  "source": [0.26, 0.56],
  "mask": {
    "shape": "brush",
    "dabs": [[0.28, 0.58], [0.27, 0.57], [0.27, 0.56]],
    "radius": 0.002
  },
  "feather": 0.33,
  "opacity": 1.0
}
```

The source coordinate corresponds to the ellipse center or the brush's first dab. The brush mask is the union of its feathered dabs. Healing uses CurveLab's harmonic approximation of classical healing; matching Adobe's proprietary implementation pixel for pixel is outside the stored metadata.

A saved removal stores a reference to the original DNG replacement image and the parameters needed to composite it. For generated removals, the mask also refers to an embedded image.

```json
{
  "mode": "patch",
  "patch_digest": "BD49DCE7621F13CA0F983E5CCE5716C7",
  "mask": {
    "kind": "embedded",
    "digest": "0F79552DC0A33B31E7DCDFA99A0153C8"
  },
  "target": [40, 43, 1360, 1684],
  "linear_rgb_ranges": [[0.028946364, 0.313939124], [0.008789197, 0.115907528], [0.004791333, 0.053604946]],
  "transfer_function": "srgb",
  "opacity": 1.0
}
```

Non-generative removals use the same `patch` mode with a geometric mask. The `geometry` object uses the same normalized ellipse or brush coordinates as clones and heals.

```json
{
  "kind": "geometry",
  "geometry": {
    "shape": "ellipse",
    "destination": [0.55139, 0.413757],
    "radius": [0.001873, 0.001873]
  }
}
```

The non-generative patch pixels already incorporate edge feathering. Tests against saved Lightroom JPEGs showed better results when applying the patch within the original geometric mask and applying opacity once. The geometric mask uses the union of brush dabs or the ellipse, with no additional feathering.

The digests identify the selected RGB patch and any embedded alpha mask in the DNG BigTable. Target bounds use uncropped image pixel coordinates `[left, top, right, bottom]` with an exclusive right and bottom edge. The `transfer_function` is either `linear` or `srgb`. The renderer decodes the stored samples using that transfer function, maps them into the minimum and maximum values in `linear_rgb_ranges` in red, green and blue order, then blends the result using the selected mask and opacity. Rendering is offline and reads the patch bytes directly from the DNG, using only CurveLab's JSON for the operation parameters. Keep the referenced image blocks in the DNG when editing its metadata.

The `gradients` array stores individual exposure adjustments. A linear gradient describes the points at zero and full mask strength. A radial gradient describes the unrotated ellipse bounds, its rotation, feather fraction and whether the effect applies inside the ellipse. The coordinates refer to the uncropped image's width and height and may extend outside the image.

```json
{
  "mask": {
    "shape": "linear",
    "zero": [0.344717, 0.540372],
    "full": [-0.077359, 0.537388]
  },
  "exposure_stops": 0.52
}
```

```json
{
  "mask": {
    "shape": "radial",
    "bounds": [0.754019, 0.707479, 0.975715, 1.07545],
    "rotation": 0.0,
    "feather": 0.5,
    "inside": true
  },
  "exposure_stops": 1.12
}
```

The linear gradient uses a smoothstep transition between its zero and full points. The radial gradient uses a linear ramp across the feathered portion of its radius. For a mask weight `w` between 0 and 1, the renderer multiplies the linear input samples by `2^(exposure_stops × w)` after retouching and before geometry and tone curves. Positive exposure increases linear input values and can darken an inverted negative. This simple exposure model approximates Lightroom's local adjustments without depending on its development engine.

## Limitations

- Designed for 9–16-bit unsigned RGB and monochrome linear DNGs in classic TIFF containers, including single-channel LinearRaw images. Uncompressed Plustek scans are verified. Other encodings depend on the raw decoder's DNG compression support. TIFF encoding tags describe the stored pixels. The renderer uses CurveLab's embedded settings and ignores other development metadata, camera profiles and EXIF orientation. Camera mosaic DNGs require demosaicing before use.
- Registration assumes the reference contains the same image with rotation, crop and optional resizing. Fitting fails if the images cannot be aligned reliably, for example when perspective changes substantially or there is insufficient matching image structure.
- Global RGB curves and input matrices approximate color transformations. Classical healing uses an approximation, and unsupported retouch operations and other adjustments in references can leave residual differences.

## Tests

```sh
cargo test --workspace --release --locked
cargo test --manifest-path tools/curvelab-lightroom/Cargo.toml --workspace --release --locked
```

Run the end-to-end CLI tests on the synthetic linear DNG/reference pairs with `cargo test -p curvelab-cli --release --locked --test cli_workflow`.

## License

CurveLab is licensed under the [MIT License](LICENSE). Third-party dependencies retain their respective licenses, including Rawler's LGPL 2.1 license.

# CurveLab

A Rust CLI for recovering editable color and monochrome curves from film scanner DNGs and reference JPEGs. CurveLab infers rotation and crop from the images, fits curves in ProPhoto RGB, stores the edits in the DNG's XMP metadata, and exports at the cropped scan's native resolution. The library exposes the same pipeline for a future image editor.

## Build

Install Rust 1.89 or newer, OpenCV 4 (including `imgproc`, `features2d`, and `calib3d`), Clang/libclang, and pkg-config or CMake. Little CMS is used for reference JPEG color profiles.

On macOS with Homebrew:

```sh
brew install opencv pkgconf
cargo build --release --locked
```

On Debian/Ubuntu:

```sh
sudo apt install build-essential clang libclang-dev libopencv-dev pkg-config
cargo build --release --locked
```

The executable is `target/release/curvelab`. You can also install it with `cargo install --path . --locked`. See the [OpenCV Rust installation instructions](https://github.com/twistedfall/opencv-rust/blob/master/INSTALL.md) for other platforms or custom OpenCV installations.

## CLI

```sh
curvelab fit scan.dng reference.jpg --method optimize
curvelab migrate-clones scan.dng
curvelab render scan.dng -o photo.jpg
curvelab inspect scan.dng
```

The fit command updates `scan.dng` with the fitted settings and creates `scan.matched.jpg`. The render command reads the embedded settings directly from the DNG. Change the JPEG path with `--output`. Replacing existing embedded settings or output JPEGs requires `--force`.

`inspect` prints the embedded JSON on standard output. To apply manually edited settings, use `curvelab set scan.dng --force` and provide valid version 1 JSON on standard input. This updates the DNG metadata; render again to create an updated JPEG.

### Lightroom clone migration

After fitting a scan, run `curvelab migrate-clones scan.dng` to import Lightroom clone spots from the DNG's embedded Adobe Camera Raw XMP. It updates only the clone list in the current CurveLab settings and preserves the original Adobe metadata. Repeating an identical migration leaves the settings unchanged, as does migrating a photo with no Lightroom clone spots. Use `--force` to replace a different existing clone list when Lightroom supplies clone spots.

The current version 1 settings require a `clones` array. Use `fit --force` to regenerate older embedded settings if necessary. Fitting creates a new, empty clone list, so rerun the clone migration after refitting a photo with Lightroom clone spots.

The migration supports elliptical clone spots in Lightroom's structured retouch metadata and its older spot list. Other retouch operations, such as healing, are reported and skipped. Unsupported clone masks produce an error so that clone data is never silently lost during migration.

The `render` command applies the saved clone spots in order to the decoded linear scanner pixels before rotation, crop, and tone curves. It uses translated source samples with bilinear interpolation, an elliptical mask with a smoothstep feathered edge, and opacity blending. A zero feather produces a hard edge. Source areas may extend beyond the saved crop; corresponding destination pixels remain unchanged when the donor is outside the scanner image.

### Curve fitting

- `paired` (default) estimates descending curves from corresponding pixels after alignment.
- `optimize` starts with paired curves and refines both coordinates of the anchors against perceptual OKLab color differences. No extra correction parameters are stored.
- `histogram` matches reversed per-channel quantiles and is suitable when the crop cannot be registered. It is the default with `--no-align`.

Fitting samples a reduced-resolution version of the images. Rendering uses the cropped scan at full resolution. `--points` sets the number of initial fitted samples per channel (65 by default). CurveLab selects the fewest Bézier anchors that meet the control-point tolerance. More than six anchors can be retained when a richer fit improves the reference match.

The default tolerance is 12 out of 255 RGB levels. It limits the largest absolute difference in any RGB channel at any pixel of an 800-pixel-wide sRGB preview, compared with the fitting baseline. Optimized fitting evaluates richer candidate curves and uses the best fit according to its existing reference loss. Reductions below six anchors also have to satisfy the tolerance relative to the six-point fit used during calibration.

Set a different tolerance with `--control-point-tolerance` (0 requires identical previews). An optional `--max-control-points` sets an upper limit per curve; 0 retains all fitted points. `--quality` controls JPEG output quality (95 by default).

The tolerance was calibrated with eight scanner photographs, including monochrome, flash, sunlight, and retouched examples. Each photograph was fitted with two through six anchors per curve, exported at JPEG quality 95, and visually compared against its six-point render at 800 pixels wide. The smallest maximum channel difference among visually rejected fits was 14 RGB levels in the exported previews. Remeasuring every rejected fit with the runtime's uncompressed, area-resampled sRGB previews moved that boundary to 13. The default of 12 is the largest integer below the most sensitive observed boundary. With a six-point baseline, it matches five of the visually preferred counts and conservatively keeps one extra point in the other three. This calibration is independent of the requested export quality.

A neutral monochrome scan and neutral reference use one fitted gray curve. Its output remains monochrome. Color scans and tinted references use three independent RGB curves.

### Crop and rotation

The fitter uses image features to find the scan's rotation and crop. Geometry is relative to the stored scanner pixel orientation.

For a manual alignment, supply the rotation in degrees counterclockwise and the crop as normalized `[left, top, right, bottom]` bounds of the expanded rotated image.

```sh
curvelab fit scan.dng reference.jpg --rotation 0.35 --crop 0.04 0.12 0.90 0.94
```

Use `--no-align` for the whole scan. `--trim` excludes a fraction from each edge during fitting, from both images for paired and optimization mode and the scan for histogram mode. The saved geometry determines the actual output crop.

## Embedded settings

CurveLab stores the JSON value of the `Settings` property in the XMP namespace `https://github.com/andorthehood/curvelab/ns/1.0/`. DNG metadata updates preserve the scanner samples and existing XMP properties. Settings are written to a temporary copy and checked before replacing the DNG.

Version 1 requires the interpolation method, display color space, geometry, working-space transform, a `curves` object with an explicit mode, and a `clones` array. The display color space defines the space used for matching the reference and encoding the rendered image.

```json
{
  "version": 1,
  "curve_interpolation": "pchip_bezier",
  "display_color_space": "srgb",
  "rotation": 0.35,
  "crop": [0.04, 0.12, 0.90, 0.94],
  "color_transform": {
    "matrix": [
      [0.5292769776226118, 0.330154501978493, 0.1405685203988956],
      [0.09836585954044923, 0.8734707129069618, 0.028163427552589018],
      [0.016875340921386848, 0.11765941425612084, 0.8654652448224923]
    ],
    "gamma": 1.8,
    "linear_threshold": 0.001953125,
    "linear_scale": 16.0
  },
  "curves": {
    "mode": "rgb",
    "red": [[0, 1], [0.2, 0.45], [1, 0]],
    "green": [[0, 1], [0.2, 0.6], [1, 0]],
    "blue": [[0, 1], [0.2, 0.7], [1, 0]]
  },
  "clones": []
}
```

For monochrome settings, the `curves` object has this form:

```json
{
  "mode": "monochrome",
  "gray": [[0, 1], [0.2, 0.55], [1, 0]]
}
```

The matrix converts normalized linear scanner RGB (interpreted as linear sRGB) into linear ProPhoto RGB using D65-to-D50 Bradford adaptation. The gamma and linear toe parameters encode the curve coordinates. After the curves, the renderer reverses the working encoding, applies the inverse matrix, and encodes sRGB. Out-of-gamut RGB values are clipped to the valid range. See the [standard color conversion formulas](https://www.w3.org/TR/css-color-4/#color-conversion-code).

Monochrome mode uses the neutral gray axis of the same working-space transfer function. Its matrix must preserve neutral gray, and the renderer applies the single intensity curve to a neutral scanner image and produces equal sRGB channels.

Each curve contains `[x, y]` Bézier anchors in the range 0–1 with strictly increasing x coordinates. `pchip_bezier` derives shape-preserving cubic Bézier tangents using piecewise cubic Hermite interpolation (PCHIP) and extends the endpoints constantly. Shifting a descending curve's x coordinates to the right brightens that channel. Coordinates and color transforms use double precision. Version 1 requires `pchip_bezier` and `srgb`. Export quality is provided separately through `--quality`.

The clone array is empty for an unretouched fit. Each saved clone spot has this structure:

```json
{
  "source": [0.75, 0.37],
  "destination": [0.30, 0.38],
  "radius": [0.02, 0.02],
  "feather": 0.0,
  "opacity": 1.0
}
```

The source and destination centers are normalized `[x, y]` coordinates in the uncropped decoded scanner image, independent of EXIF orientation. Both ellipse radii are fractions of the image's longest edge, matching the geometry measured from Lightroom's clone spots. Feather is the fraction of the radius occupied by the soft edge, and opacity is the maximum blend amount. Both are in the range 0–1.

## Limitations

- Designed for 9–16-bit unsigned RGB and monochrome scanner DNGs in classic TIFF containers, including single-channel LinearRaw images. Uncompressed Plustek scans are verified. Other encodings depend on the raw decoder's DNG compression support. TIFF encoding tags describe the stored pixels. The renderer uses CurveLab's embedded settings and ignores other development metadata, camera profiles and EXIF orientation. Camera mosaic DNGs require demosaicing and are unsupported.
- Registration assumes the reference contains the same scan with rotation, crop and optional resizing. Perspective changes or too few matching features may require manual geometry.
- Global RGB curves approximate color transformations. Elliptical cloning is supported separately; healing and other local adjustments in references can leave residual differences.

## Tests

```sh
cargo test --release --locked
```

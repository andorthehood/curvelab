# CurveLab

A Rust CLI for recovering editable RGB curves from film scanner DNGs and reference JPEGs. CurveLab infers rotation and crop from the images, fits independent curves in ProPhoto RGB, and exports at the cropped scan's native resolution. The library exposes the same pipeline for a future image editor.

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
curvelab render scan.dng scan.curves.json -o photo.jpg
```

The fit command creates `scan.curves.json` and `scan.matched.jpg`. Change the paths with `--curves` and `--output`. Existing output files require `--force`.

### Curve fitting

- `paired` (default) estimates descending curves from corresponding pixels after alignment.
- `optimize` starts with paired curves and refines both coordinates of the anchors against perceptual OKLab color differences. No extra correction parameters are stored.
- `histogram` matches reversed per-channel quantiles and is suitable when the crop cannot be registered. It is the default with `--no-align`.

Fitting samples a reduced-resolution version of the images. Rendering uses the cropped scan at full resolution. `--points` sets the number of initial fitted samples per channel (65 by default). At most six Bézier anchors per channel are saved by default. Change the limit using `--max-control-points` (0 retains all fitted points). `--quality` controls JPEG output quality (95 by default).

### Crop and rotation

The fitter uses image features to find the scan's rotation and crop. Geometry is relative to the stored scanner pixel orientation.

For a manual alignment, supply the rotation in degrees counterclockwise and the crop as normalized `[left, top, right, bottom]` bounds of the expanded rotated image.

```sh
curvelab fit scan.dng reference.jpg --rotation 0.35 --crop 0.04 0.12 0.90 0.94
```

Use `--no-align` for the whole scan. `--trim` excludes a fraction from each edge during fitting, from both images for paired and optimization mode and the scan for histogram mode. The saved geometry determines the actual output crop.

## Curve file

The JSON holds exactly nine fields. Version 1 requires the interpolation method, display color space, geometry, working-space transform and three RGB curves. The display color space defines the space used for matching the reference and encoding the rendered image.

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
  "red": [[0, 1], [0.2, 0.45], [1, 0]],
  "green": [[0, 1], [0.2, 0.6], [1, 0]],
  "blue": [[0, 1], [0.2, 0.7], [1, 0]]
}
```

The matrix converts normalized linear scanner RGB (interpreted as linear sRGB) into linear ProPhoto RGB using D65-to-D50 Bradford adaptation. The gamma and linear toe parameters encode the curve coordinates. After the curves, the renderer reverses the working encoding, applies the inverse matrix, and encodes sRGB. Out-of-gamut RGB values are clipped to the valid range. See the [standard color conversion formulas](https://www.w3.org/TR/css-color-4/#color-conversion-code).

Each curve contains `[x, y]` Bézier anchors in the range 0–1 with strictly increasing x coordinates. `pchip_bezier` derives shape-preserving cubic Bézier tangents using piecewise cubic Hermite interpolation (PCHIP) and extends the endpoints constantly. Shifting a descending curve's x coordinates to the right brightens that channel. Coordinates and color transforms use double precision. Version 1 requires `pchip_bezier` and `srgb`. Export quality is provided separately through `--quality`.

## Limitations

- Designed for 9–16-bit unsigned RGB and LinearRaw scanner DNGs in classic TIFF containers. Uncompressed Plustek scans are verified. Other encodings depend on the raw decoder's DNG compression support. TIFF encoding tags describe the stored pixels. Camera profiles, development metadata and EXIF orientation in the DNG are ignored. Camera mosaic DNGs require demosaicing and are unsupported.
- Registration assumes the reference contains the same scan with rotation, crop and optional resizing. Perspective changes or too few matching features may require manual geometry.
- Global RGB curves approximate color transformations. Local edits or other adjustments in references can leave residual differences.

## Tests

```sh
cargo test --release --locked
```

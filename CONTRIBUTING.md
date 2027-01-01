# Contributing to CurveLab

Thanks for helping improve CurveLab.

## Looking for a Place to Start?

Start with the [open good first issues](https://github.com/andorthehood/curvelab/labels/good%20first%20issue), which are selected as entry points for new contributors.

Check the issue's assignees, recent comments, and linked pull requests. If the issue is unassigned, go ahead and start
work, then leave a comment on the issue saying you've started. Use the issue discussion for questions about scope or setup.

## Prerequisites

- Rust 1.89 or newer, with Cargo and rustfmt.
- Git LFS for the synthetic DNG and JPEG fixtures. Run `git lfs install` before cloning and `git lfs pull` in an existing checkout.
- OpenCV 4, including `imgproc`, `features2d`, and `calib3d`.
- Clang/libclang and pkg-config or CMake for the native dependencies.

Install the prerequisites using the [build instructions in the README](README.md#build).

## Getting Started

From the repository root, build the CLI and check that it runs.

```sh
cargo build --release --locked
cargo run -p curvelab-cli --release --locked -- --help
```

See the [runnable synthetic examples](README.md#try-the-synthetic-examples) to try fitting, migrating Lightroom edits and rendering with the included fixture pairs. The [CLI reference](README.md#cli) also covers inspecting the embedded JSON.

## Finding Your Way Around

The [`curvelab-cli` package](apps/cli/) builds the `curvelab` executable. Its [command modules](apps/cli/src/cli/) define arguments and workflows. The [CLI integration tests](apps/cli/tests/cli_workflow.rs) use [synthetic fixtures](apps/cli/tests/fixtures/).

Two private crates can be built and tested independently of the native image libraries.

- [`model`](crates/model/) defines the settings format, validation, Bézier curves and color transforms.
- [`dng_tiff`](crates/dng_tiff/) reads classic TIFF directories, XMP packets and BigTable blocks. Its writers operate on private DNG copies.

The [`curvelab-core` library](crates/curvelab-core/) implements the processing pipeline.

- [`fitting.rs`](crates/curvelab-core/src/fitting.rs) and [`fitting/`](crates/curvelab-core/src/fitting/) fit and simplify the editable tone curves.
- [`renderer.rs`](crates/curvelab-core/src/renderer.rs) coordinates retouching, gradients, geometry, and tone curves.
- [`dng.rs`](crates/curvelab-core/src/dng.rs) and [`saved_patch.rs`](crates/curvelab-core/src/saved_patch.rs) decode images and embedded patches. [`embedded.rs`](crates/curvelab-core/src/embedded.rs) coordinates locking, settings verification and atomic replacement.

The [standalone Lightroom importer](tools/curvelab-lightroom/) owns its XMP parsers, DNG update code, settings definitions and test fixtures. It has its own Cargo manifest and lockfile. When changing the embedded settings format, check that the importer and CurveLab can still read each other's output.

The [README](README.md) describes the processing pipeline and the editable JSON format.

## Development Workflow

Run checks from the repository root. Start with the relevant unit tests and run the complete release test suite before opening a pull request.

```sh
cargo fmt --all
cargo fmt --all --check
cargo test --workspace --release --locked
```

Run the importer checks separately from the repository root.

```sh
cargo fmt --manifest-path tools/curvelab-lightroom/Cargo.toml --all --check
cargo test --manifest-path tools/curvelab-lightroom/Cargo.toml --workspace --release --locked
```

Run `cargo test -p model -p dng_tiff --release --locked` for the private crates. For the DNG settings tests, use `cargo test -p curvelab-core --release --locked embedded`.
Run `cargo test -p curvelab-cli --release --locked --test cli_workflow` for the end-to-end CLI tests. The tests use small synthetic images and DNG fixtures, so you can work on CurveLab without a personal collection of DNG files.

For a refactor, preserve the current rendered pixels and settings behavior. For a change to the image processing algorithms,
compare representative reference JPEGs and renders when possible. Run experiments on copies of your DNGs because `fit`, `set`, and the migration commands update their embedded settings.

## Commits

Use a short, descriptive commit summary in the imperative mood, such as `Refactor Lightroom XMP parsing helpers`.
Keep commits focused on the issue being addressed and include relevant tests or documentation updates.

## Pull Requests

Include the following in your pull request.

- A concise summary of what changed and why.
- Test notes with the exact commands run.
- Linked issues when applicable.
- Before-and-after renders or measurements when changing image processing behavior.
- Documentation updates when CLI behavior, public APIs, settings formats, or contributor workflows change.

If you find the project useful, consider giving the repository a star on GitHub.

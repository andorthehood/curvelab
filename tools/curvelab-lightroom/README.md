# curvelab-lightroom

Import Lightroom edits from Adobe Camera Raw XMP into the CurveLab settings embedded in a DNG. The input must already contain valid settings. The importer reads and updates the DNG directly.

Build and test from this directory with Rust 1.89 or newer.

```sh
cargo build --release --locked
cargo test --workspace --release --locked
```

Run either command on a copy of the input DNG.

```sh
target/release/curvelab-lightroom retouching input.dng
target/release/curvelab-lightroom gradients input.dng
```

`retouching` imports clones, heals and saved removal patches in source order. It reads `RetouchAreas` and falls back to `RetouchInfo` when that list is absent. It checks the image canvas and the BigTable image references for saved patches before writing.

`gradients` imports linear and radial exposure gradients in source order.

Each command reports skipped edits and updates only its own list. An empty or identical import leaves the file untouched. Use `--force` to replace a different existing list. The importer verifies the updated settings on a private copy before replacing the DNG.

This workspace owns its [XMP parsers](crates/lightroom/), [settings model](crates/model/) and [TIFF support](crates/dng_tiff/). The [CLI test](tests/workflow.rs) uses a pre-fitted DNG with a clone spot and a gradient. When the embedded settings format changes, update the local model and check the fixture against the new format.

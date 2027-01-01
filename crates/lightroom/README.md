# lightroom

Translates Adobe Camera Raw metadata from Lightroom into CurveLab retouch operations and exposure gradients. Both public parsers take a `roxmltree::Node` pointing to the `rdf:RDF` root of an XMP document.

## Public interface

- [`parse_retouch`](src/retouching.rs) returns `ParsedRetouch`. Its `operations` list preserves the order of clones, heals and saved removal patches. It also reports `skipped_other` and the optional `patch_canvas` dimensions in pixels. The parser prefers `RetouchAreas` and uses `RetouchInfo` when that list is absent.
- [`parse_gradients`](src/gradients.rs) returns `ParsedGradients` with ordered linear and radial exposure `gradients` and a `skipped_other` count.

An absent edit list yields an empty result. Malformed supported edits return an error. [Core migration](../curvelab-core/src/lightroom.rs) decides whether to replace existing edits, checks patch references against the locked DNG and coordinates the write.

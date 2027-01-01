# dng_tiff

Reads and updates document-level XMP and BigTable data in classic TIFF DNGs. It handles byte order, directory entries, offsets and bounds checks. The interface works with raw bytes.

## [Public interface](src/lib.rs)

- `read_packet` takes a path and `read_packet_from` takes an open file. Both return the XMP packet from tag 700, or `None` if the tag is absent.
- `BigTableReader::open` and `BigTableReader::from_file` load the index once. `read_block` looks up a payload by its 32-digit hexadecimal digest. `read_blocks` returns multiple payloads in request order. Keep the file stable while the reader is open.
- `validate_image_table_tiff` checks the TIFF directory and field ranges of an embedded image before decoding.
- `write_packet` adds or replaces XMP. `merge_bigtable_blocks` adds digest and payload pairs and reports whether it wrote new blocks.

**Use a disposable DNG copy for writes.** Both writers modify the file in place. [Core storage](../curvelab-core/src/embedded.rs) handles locking, verification and atomic replacement.

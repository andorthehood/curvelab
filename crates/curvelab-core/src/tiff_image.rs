//! TIFF image fields and Rawler decoding shared by linear DNGs and saved patches.

use anyhow::{Context, Result, anyhow, bail, ensure};
use rawler::{
    RawImageData,
    decoders::plain_image_from_ifd,
    formats::tiff::{IFD, Value},
    rawsource::RawSource,
};

pub(crate) const WIDTH: u16 = 256;
pub(crate) const HEIGHT: u16 = 257;
pub(crate) const BITS: u16 = 258;
pub(crate) const COMPRESSION: u16 = 259;
pub(crate) const PHOTOMETRIC: u16 = 262;
pub(crate) const STRIP_OFFSETS: u16 = 273;
pub(crate) const SAMPLES: u16 = 277;
pub(crate) const ROWS_PER_STRIP: u16 = 278;
pub(crate) const STRIP_BYTE_COUNTS: u16 = 279;
pub(crate) const PLANAR: u16 = 284;
pub(crate) const TILE_WIDTH: u16 = 322;
pub(crate) const TILE_HEIGHT: u16 = 323;
pub(crate) const TILE_OFFSETS: u16 = 324;
pub(crate) const TILE_BYTE_COUNTS: u16 = 325;
pub(crate) const SAMPLE_FORMAT: u16 = 339;
pub(crate) const LINEARIZATION: u16 = 50712;

pub(crate) fn integer(ifd: &IFD, tag: u16) -> Option<u32> {
    ifd.get_entry(tag)?.get_u32(0).ok().flatten()
}

pub(crate) fn integers(ifd: &IFD, tag: u16) -> Result<Option<Vec<u32>>> {
    let Some(entry) = ifd.get_entry(tag) else {
        return Ok(None);
    };
    let values = match &entry.value {
        Value::Short(values) => values.iter().copied().map(u32::from).collect(),
        Value::Long(values) => values.clone(),
        _ => (0..entry.count() as usize)
            .map(|index| {
                entry
                    .get_u32(index)
                    .ok()
                    .flatten()
                    .ok_or_else(|| anyhow!("Invalid DNG encoding tag {tag}"))
            })
            .collect::<Result<_>>()?,
    };
    Ok(Some(values))
}

/// Rawler expects LONG storage tables even when TIFF stores SHORT offsets and counts.
pub(crate) fn normalize_storage(ifd: &mut IFD, tag: u16) -> Result<()> {
    let Some(entry) = ifd.get_entry(tag) else {
        return Ok(());
    };
    ensure!(entry.count() > 0, "Empty TIFF strip or tile table");
    if !matches!(entry.value, Value::Long(_)) {
        let values = integers(ifd, tag)?.context("Missing TIFF storage values")?;
        ifd.entries.get_mut(&tag).unwrap().value = Value::Long(values);
    }
    Ok(())
}

pub(crate) fn storage_values(ifd: &IFD, tag: u16) -> Option<&[u32]> {
    match &ifd.get_entry(tag)?.value {
        Value::Long(values) => Some(values),
        _ => None,
    }
}

pub(crate) fn decode_unsigned(ifd: &IFD, source: &RawSource) -> Result<Vec<u16>> {
    match plain_image_from_ifd(ifd, source).context("Cannot decode TIFF image samples")? {
        RawImageData::Integer(data) => Ok(data),
        _ => bail!("Expected unsigned integer TIFF image samples"),
    }
}

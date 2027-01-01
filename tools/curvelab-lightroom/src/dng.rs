//! Identify the uncropped DNG image canvas for saved patch validation.

use anyhow::{Context, Result, ensure};
use rawler::formats::tiff::IFD;
use std::{
    fs::File,
    io::{Read, Seek},
};

use crate::tiff_image::{BITS, HEIGHT, PHOTOMETRIC, SAMPLES, WIDTH, integer, integers};

const BLACK_IS_ZERO: u32 = 1;
const RGB: u32 = 2;
const CFA: u32 = 32803;
const LINEAR_RAW: u32 = 34892;
const SUBFILE_TYPE: u16 = 254;
const SUB_IFDS: u16 = 330;
const ACTIVE_AREA: u16 = 50829;

fn image_ifds<'a>(ifd: &'a IFD, result: &mut Vec<&'a IFD>) {
    // Traverse image directories only. EXIF, XMP, and camera information do not
    // participate in choosing the stored raw image.
    result.push(ifd);
    if let Some(subs) = ifd.sub.get(&SUB_IFDS) {
        for sub in subs {
            image_ifds(sub, result);
        }
    }
    for next in &ifd.chain {
        image_ifds(next, result);
    }
}

fn largest_raw(root: &IFD) -> Result<IFD> {
    let mut pages = Vec::new();
    image_ifds(root, &mut pages);
    pages
        .into_iter()
        .filter_map(|ifd| {
            if integer(ifd, SUBFILE_TYPE).unwrap_or(0) != 0 {
                return None;
            }
            let photometric = integer(ifd, PHOTOMETRIC)?;
            let priority = match photometric {
                LINEAR_RAW | CFA => 2,
                RGB if integer(ifd, BITS)? > 8 => 1,
                BLACK_IS_ZERO if integer(ifd, BITS)? > 8 && integer(ifd, SAMPLES)? == 1 => 1,
                _ => return None,
            };
            let pixels = u64::from(integer(ifd, WIDTH).unwrap_or(0))
                * u64::from(integer(ifd, HEIGHT).unwrap_or(0));
            (pixels > 0).then_some((ifd, (priority, pixels)))
        })
        .max_by_key(|(_, rank)| *rank)
        .map(|(ifd, _)| {
            let mut raw = ifd.clone();
            raw.chain.clear();
            raw.sub.clear();
            raw
        })
        .context("No full-resolution RGB, monochrome or LinearRaw image found in the DNG")
}

fn raw_directory(reader: &mut (impl Read + Seek)) -> Result<IFD> {
    let root = IFD::new_root_with_correction(reader, 0, 0, 0, 0, &[SUB_IFDS])
        .context("Cannot read DNG TIFF directories")?;
    largest_raw(&root)
}

fn active_area(raw: &IFD, width: u32, height: u32) -> Result<[u32; 4]> {
    let area = integers(raw, ACTIVE_AREA)?.unwrap_or_else(|| vec![0, 0, height, width]);
    ensure!(
        area.len() == 4
            && area[0] < area[2]
            && area[2] <= height
            && area[1] < area[3]
            && area[3] <= width,
        "Invalid DNG active area"
    );
    Ok(area.try_into().unwrap())
}

pub(crate) fn decoded_dimensions_from(file: &mut File) -> Result<[u32; 2]> {
    let raw = raw_directory(file)?;
    let width = integer(&raw, WIDTH).context("Missing DNG image width")?;
    let height = integer(&raw, HEIGHT).context("Missing DNG image height")?;
    let [top, left, bottom, right] = active_area(&raw, width, height)?;
    Ok([right - left, bottom - top])
}

#[cfg(test)]
pub(crate) fn raw_samples(path: &std::path::Path) -> Result<Vec<u16>> {
    let source = rawler::rawsource::RawSource::new(path)?;
    let raw = raw_directory(&mut source.reader())?;
    crate::tiff_image::decode_unsigned(&raw, &source)
}

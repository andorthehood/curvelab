//! Rotate and crop DNG pixels in the expanded, rotated image canvas.

use anyhow::{Context, Result, ensure};
use image::{Rgb32FImage, RgbImage};
use opencv::{
    core::{self, DataType, Mat, Scalar, Size},
    imgproc,
    prelude::*,
};

pub fn validate_geometry(rotation: f64, crop: [f64; 4]) -> Result<()> {
    ensure!(
        rotation.is_finite(),
        "Geometry rotation must be a finite number of degrees"
    );
    let [left, top, right, bottom] = crop;
    ensure!(
        crop.iter().all(|coordinate| coordinate.is_finite())
            && 0.0 <= left
            && left < right
            && right <= 1.0
            && 0.0 <= top
            && top < bottom
            && bottom <= 1.0,
        "Geometry crop must be an ordered rectangle within [0, 1]"
    );
    Ok(())
}

/// Return an edge-coordinate affine and the expanded canvas size for CCW rotation.
pub(crate) fn rotation_canvas(
    width: u32,
    height: u32,
    rotation: f64,
) -> Result<([[f64; 3]; 2], [u32; 2])> {
    ensure!(
        width > 0 && height > 0 && rotation.is_finite(),
        "Invalid image dimensions or rotation"
    );
    let angle = rotation.rem_euclid(360.0);
    let quadrant = (angle / 90.0).round_ties_even();
    // Exact quadrants avoid an extra pixel caused by trigonometric rounding.
    let (cosine, sine) = if (angle - quadrant * 90.0).abs() <= 1e-12 {
        [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)][quadrant as usize % 4]
    } else {
        let (sine, cosine) = angle.to_radians().sin_cos();
        (cosine, sine)
    };

    let corners = [
        [0.0, 0.0],
        [f64::from(width), 0.0],
        [0.0, f64::from(height)],
        [f64::from(width), f64::from(height)],
    ];
    let mut minimum = [f64::INFINITY; 2];
    let mut maximum = [f64::NEG_INFINITY; 2];
    for [x, y] in corners {
        let rotated = [cosine * x + sine * y, -sine * x + cosine * y];
        for axis in 0..2 {
            minimum[axis] = minimum[axis].min(rotated[axis]);
            maximum[axis] = maximum[axis].max(rotated[axis]);
        }
    }

    let extent = std::array::from_fn::<_, 2, _>(|axis| (maximum[axis] - minimum[axis]).ceil());
    ensure!(
        extent.iter().all(|&value| value <= f64::from(i32::MAX)),
        "Rotated canvas is too large"
    );
    Ok((
        [[cosine, sine, -minimum[0]], [-sine, cosine, -minimum[1]]],
        extent.map(|value| value as u32),
    ))
}

/// Rotate and crop at native scale. Exact, pixel-aligned quadrants need no interpolation.
pub fn apply_geometry(image: Rgb32FImage, rotation: f64, crop: [f64; 4]) -> Result<Rgb32FImage> {
    validate_geometry(rotation, crop)?;
    let (width, height) = image.dimensions();
    let (mut matrix, [canvas_width, canvas_height]) = rotation_canvas(width, height, rotation)?;
    let [left, top, right, bottom] = [
        crop[0] * f64::from(canvas_width),
        crop[1] * f64::from(canvas_height),
        crop[2] * f64::from(canvas_width),
        crop[3] * f64::from(canvas_height),
    ];
    let out_width = (right - left).round_ties_even() as u32;
    let out_height = (bottom - top).round_ties_even() as u32;
    ensure!(
        out_width > 0 && out_height > 0,
        "Crop is smaller than one pixel"
    );

    // Allow slight edge rounding, but exclude crops that extend beyond the image.
    for x in [left, left + f64::from(out_width)] {
        for y in [top, top + f64::from(out_height)] {
            let dx = x - matrix[0][2];
            let dy = y - matrix[1][2];
            let original_x = dx * matrix[0][0] + dy * matrix[1][0];
            let original_y = dx * matrix[0][1] + dy * matrix[1][1];
            ensure!(
                (-2.0..=f64::from(width) + 2.0).contains(&original_x)
                    && (-2.0..=f64::from(height) + 2.0).contains(&original_y),
                "Crop extends outside the rotated image"
            );
        }
    }

    if matrix[0][0].fract() == 0.0
        && matrix[0][1].fract() == 0.0
        && left.fract() == 0.0
        && top.fract() == 0.0
    {
        let quadrant = (rotation.rem_euclid(360.0) / 90.0).round_ties_even() as u32 % 4;
        if quadrant == 0 {
            // Copy complete rows when the crop has no rotation.
            if left == 0.0 && top == 0.0 && out_width == width && out_height == height {
                return Ok(image);
            }
            return Ok(image::imageops::crop_imm(
                &image,
                left as u32,
                top as u32,
                out_width,
                out_height,
            )
            .to_image());
        }
        return Ok(Rgb32FImage::from_fn(out_width, out_height, |x, y| {
            let (x, y) = (x + left as u32, y + top as u32);
            let (source_x, source_y) = match quadrant {
                1 => (width - 1 - y, x),
                2 => (width - 1 - x, height - 1 - y),
                _ => (y, height - 1 - x),
            };
            *image.get_pixel(source_x, source_y)
        }));
    }

    // OpenCV's coordinates locate pixel centers. Convert from the crop's edge
    // coordinates before adding the output canvas translation.
    matrix[0][2] += 0.5 * (matrix[0][0] + matrix[0][1]) - (0.5 + left);
    matrix[1][2] += 0.5 * (matrix[1][0] + matrix[1][1]) - (0.5 + top);

    let scalar_input = Mat::from_slice(image.as_raw())?;
    let input = scalar_input.reshape(3, height.try_into()?)?;
    let affine = Mat::from_slice_2d(&matrix)?;
    let mut output = Mat::default();
    imgproc::warp_affine(
        &input,
        &mut output,
        &affine,
        Size::new(out_width.try_into()?, out_height.try_into()?),
        imgproc::INTER_LINEAR,
        core::BORDER_REPLICATE,
        Scalar::default(),
    )?;
    let samples = output.reshape(1, 0)?.data_typed::<f32>()?.to_vec();
    Rgb32FImage::from_raw(out_width, out_height, samples)
        .context("Invalid rotated image dimensions")
}

fn resize_rgb<T: DataType + Copy>(
    pixels: &[T],
    source_height: u32,
    width: u32,
    height: u32,
) -> Result<Vec<T>> {
    let scalar_input = Mat::from_slice(pixels)?;
    let input = scalar_input.reshape(3, source_height.try_into()?)?;
    let mut output = Mat::default();
    imgproc::resize(
        &input,
        &mut output,
        Size::new(width.try_into()?, height.try_into()?),
        0.0,
        0.0,
        imgproc::INTER_AREA,
    )?;
    Ok(output.reshape(1, 0)?.data_typed::<T>()?.to_vec())
}

pub(crate) fn resize_source(image: &Rgb32FImage, width: u32, height: u32) -> Result<Rgb32FImage> {
    if (width, height) == image.dimensions() {
        return Ok(image.clone());
    }
    let samples = resize_rgb(image.as_raw(), image.height(), width, height)?;
    Rgb32FImage::from_raw(width, height, samples).context("Invalid resized image dimensions")
}

pub(crate) fn resize_reference(reference: &RgbImage, width: u32, height: u32) -> Result<RgbImage> {
    if (width, height) == reference.dimensions() {
        return Ok(reference.clone());
    }
    let samples = resize_rgb(reference.as_raw(), reference.height(), width, height)?;
    RgbImage::from_raw(width, height, samples).context("Invalid resized reference dimensions")
}

/// Resample corresponding images to a common moderate resolution.
pub fn resize_pair(
    image: &Rgb32FImage,
    reference: &RgbImage,
    max_edge: u32,
) -> Result<(Rgb32FImage, RgbImage)> {
    let source_edge = image.width().max(image.height());
    let reference_edge = reference.width().max(reference.height());
    ensure!(
        [
            image.width(),
            image.height(),
            reference.width(),
            reference.height(),
            max_edge
        ]
        .iter()
        .all(|&value| value > 0),
        "Invalid image dimensions"
    );
    let edge = max_edge.min(source_edge).min(reference_edge);
    let scale = f64::from(edge) / f64::from(source_edge);
    let width = (f64::from(image.width()) * scale)
        .round_ties_even()
        .max(1.0) as u32;
    let height = (f64::from(image.height()) * scale)
        .round_ties_even()
        .max(1.0) as u32;
    Ok((
        resize_source(image, width, height)?,
        resize_reference(reference, width, height)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn identity_geometry_reuses_the_input_allocation_after_validation() {
        let image = Rgb32FImage::new(4, 3);
        let pixels = image.as_raw().as_ptr();
        let full = apply_geometry(image, 0.0, [0.0, 0.0, 1.0, 1.0]).unwrap();
        assert_eq!(pixels, full.as_raw().as_ptr());
        assert!(apply_geometry(full, f64::NAN, [0.0, 0.0, 1.0, 1.0]).is_err());
    }

    #[test]
    fn right_angle_rotations_and_crops_keep_original_pixels() {
        let image = Rgb32FImage::from_fn(4, 3, |x, y| Rgb([x as f32, y as f32, 0.0]));
        let ccw = apply_geometry(image.clone(), 90.0, [0.0, 0.0, 1.0, 1.0]).unwrap();
        assert_eq!(ccw.dimensions(), (3, 4));
        assert_eq!(ccw.get_pixel(0, 0).0, [3.0, 0.0, 0.0]);
        assert_eq!(ccw.get_pixel(2, 3).0, [0.0, 2.0, 0.0]);
        let crop = apply_geometry(image, -90.0, [0.0, 0.25, 1.0, 0.75]).unwrap();
        assert_eq!(crop.dimensions(), (3, 2));
        assert_eq!(crop.get_pixel(2, 1).0, [2.0, 0.0, 0.0]);
    }

    #[test]
    fn fractional_crop_interpolates_in_pixel_center_coordinates() {
        let image = Rgb32FImage::from_fn(4, 3, |x, y| Rgb([x as f32, y as f32, 0.0]));
        let crop = apply_geometry(image, 0.0, [0.125, 0.0, 0.875, 1.0]).unwrap();
        assert_eq!(crop.dimensions(), (3, 3));
        for (x, y, pixel) in crop.enumerate_pixels() {
            assert_eq!(pixel.0, [x as f32 + 0.5, y as f32, 0.0]);
        }
    }
}

//! Heal a scanner patch by transferring donor texture and matching target tone.

use anyhow::{Result, ensure};
use image::Rgb32FImage;

const MAX_ITERATIONS: usize = 500;
const TOLERANCE: f64 = 1e-6;
const RELAXATION: f64 = 1.8;

fn neighbors(index: usize, width: usize, count: usize) -> [Option<usize>; 4] {
    let x = index % width;
    [
        (x > 0).then(|| index - 1),
        (x + 1 < width).then(|| index + 1),
        (index >= width).then(|| index - width),
        (index < count - width).then(|| index + width),
    ]
}

/// Correct the translated donor's color so that it matches the target along
/// the edge of the healed area, then blend its texture into the destination.
///
/// The patch includes the original destination and a one-pixel exterior when
/// available. Donors are aligned to the destination and are sampled for its
/// exterior as well. A missing donor or an image edge contributes no neighbor
/// to the solve, and pixels without a donor are left untouched.
pub(crate) fn heal_patch(
    original: &Rgb32FImage,
    donors: &[Option<[f64; 3]>],
    alpha: &[f64],
) -> Result<Rgb32FImage> {
    let width = original.width() as usize;
    let count = original.as_raw().len() / 3;
    ensure!(
        donors.len() == count && alpha.len() == count,
        "Healing patch dimensions do not match its donor and mask"
    );
    ensure!(
        alpha.iter().all(|value| (0.0..=1.0).contains(value)),
        "Invalid healing mask opacity"
    );
    if !alpha
        .iter()
        .zip(donors)
        .any(|(&opacity, donor)| opacity > 0.0 && donor.is_some())
    {
        return Ok(original.clone());
    }

    let interior = |index: usize| alpha[index] > 0.0 && donors[index].is_some();
    let mut active = [Vec::new(), Vec::new()];
    let mut correction = vec![[0.0; 3]; count];
    let mut boundary_sum = [0.0; 3];
    let mut boundary_count = 0;
    for (index, donor) in donors.iter().enumerate() {
        let Some(donor) = donor else {
            continue;
        };
        if interior(index) {
            // Orthogonal neighbors always have opposite parity, making
            // in-place red-black relaxation deterministic.
            let parity = ((index % width) + (index / width)) % 2;
            active[parity].push(index);
            continue;
        }
        let pixel = &original.as_raw()[index * 3..][..3];
        let difference = std::array::from_fn(|channel| f64::from(pixel[channel]) - donor[channel]);
        correction[index] = difference;
        if neighbors(index, width, count)
            .into_iter()
            .flatten()
            .any(interior)
        {
            for (sum, delta) in boundary_sum.iter_mut().zip(difference) {
                *sum += delta;
            }
            boundary_count += 1;
        }
    }

    // With no fixed boundary there is no target tone to match.
    if boundary_count == 0 {
        return Ok(original.clone());
    }
    let initial = boundary_sum.map(|sum| sum / boundary_count as f64);
    for &index in active.iter().flatten() {
        correction[index] = initial;
    }

    // Solve the discrete Laplace equation for the color correction, with
    // original-minus-donor fixed along the exterior. Adding the resulting
    // smooth correction to the source keeps its fine texture.
    for _ in 0..MAX_ITERATIONS {
        let mut max_change = 0.0f64;
        for indices in &active {
            for &index in indices {
                let mut sum = [0.0; 3];
                let mut neighbor_count = 0;
                for neighbor in neighbors(index, width, count).into_iter().flatten() {
                    if donors[neighbor].is_some() {
                        for (sum, value) in sum.iter_mut().zip(correction[neighbor]) {
                            *sum += value;
                        }
                        neighbor_count += 1;
                    }
                }
                if neighbor_count == 0 {
                    continue;
                }
                for (value, sum) in correction[index].iter_mut().zip(sum) {
                    let change = RELAXATION * (sum / neighbor_count as f64 - *value);
                    *value += change;
                    max_change = max_change.max(change.abs());
                }
            }
        }
        if max_change <= TOLERANCE {
            break;
        }
    }

    let mut output = original.clone();
    for &index in active.iter().flatten() {
        let donor = donors[index].expect("Active healing pixels have a donor");
        // An isolated donor has no usable color guidance.
        if !neighbors(index, width, count)
            .into_iter()
            .flatten()
            .any(|neighbor| donors[neighbor].is_some())
        {
            continue;
        }
        let target = &mut output.as_mut()[index * 3..][..3];
        for (channel, value) in target.iter_mut().enumerate() {
            let healed = (donor[channel] + correction[index][channel]).clamp(0.0, 1.0);
            *value = (f64::from(*value) * (1.0 - alpha[index]) + healed * alpha[index]) as f32;
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn image(width: u32, height: u32, value: f32) -> Rgb32FImage {
        Rgb32FImage::from_pixel(width, height, Rgb([value; 3]))
    }

    fn assert_pixel(patch: &Rgb32FImage, x: u32, y: u32, expected: f32) {
        for value in patch.get_pixel(x, y).0 {
            assert!((value - expected).abs() < 0.00001, "{value} != {expected}");
        }
    }

    #[test]
    fn transfers_donor_texture_at_the_target_tone() {
        let mut original = image(5, 5, 0.6);
        let mut donors = vec![Some([0.2; 3]); 25];
        let mut alpha = vec![0.0; 25];
        for y in 1..4 {
            for x in 1..4 {
                original.put_pixel(x, y, Rgb([0.0; 3]));
                alpha[(y * 5 + x) as usize] = 1.0;
            }
        }
        donors[12] = Some([0.25; 3]);
        donors[13] = Some([0.15; 3]);

        let healed = heal_patch(&original, &donors, &alpha).unwrap();
        assert_pixel(&healed, 2, 2, 0.65);
        assert_pixel(&healed, 3, 2, 0.55);
        assert_pixel(&healed, 1, 2, 0.6);
        assert_eq!(healed.get_pixel(0, 2), original.get_pixel(0, 2));
    }

    #[test]
    fn harmonic_correction_follows_a_linear_boundary_gradient() {
        let mut original = Rgb32FImage::from_fn(5, 5, |x, _| Rgb([0.4 + x as f32 * 0.1; 3]));
        let donors = vec![Some([0.2; 3]); 25];
        let mut alpha = vec![0.0; 25];
        for y in 1..4 {
            for x in 1..4 {
                original.put_pixel(x, y, Rgb([0.0; 3]));
                alpha[(y * 5 + x) as usize] = 1.0;
            }
        }

        let healed = heal_patch(&original, &donors, &alpha).unwrap();
        for y in 1..4 {
            for x in 1..4 {
                assert_pixel(&healed, x, y, 0.4 + x as f32 * 0.1);
            }
        }
    }

    #[test]
    fn clamps_healed_values_before_applying_mask_opacity() {
        let mut original = image(3, 3, 0.9);
        original.put_pixel(1, 1, Rgb([0.6; 3]));
        let mut donors = vec![Some([0.1; 3]); 9];
        donors[4] = Some([0.4; 3]);
        let mut alpha = vec![0.0; 9];
        alpha[4] = 0.5;

        let healed = heal_patch(&original, &donors, &alpha).unwrap();
        assert_pixel(&healed, 1, 1, 0.8);
        assert_eq!(healed.get_pixel(0, 1), original.get_pixel(0, 1));
    }

    #[test]
    fn missing_donors_are_untouched_and_do_not_supply_a_boundary() {
        let mut original = image(3, 3, 0.8);
        original.put_pixel(1, 1, Rgb([0.2; 3]));
        original.put_pixel(0, 1, Rgb([0.1; 3]));
        let mut donors = vec![Some([0.3; 3]); 9];
        for index in [0, 3, 6] {
            donors[index] = None;
        }
        let mut alpha = vec![0.0; 9];
        alpha[3] = 1.0;
        alpha[4] = 1.0;

        let healed = heal_patch(&original, &donors, &alpha).unwrap();
        assert_pixel(&healed, 1, 1, 0.8);
        assert_eq!(healed.get_pixel(0, 1), original.get_pixel(0, 1));
    }

    #[test]
    fn also_heals_destinations_on_the_image_edge() {
        let mut original = image(3, 3, 0.8);
        original.put_pixel(0, 0, Rgb([0.2; 3]));
        let donors = vec![Some([0.3; 3]); 9];
        let mut alpha = vec![0.0; 9];
        alpha[0] = 1.0;

        let healed = heal_patch(&original, &donors, &alpha).unwrap();
        assert_pixel(&healed, 0, 0, 0.8);
        assert_eq!(healed.get_pixel(1, 0), original.get_pixel(1, 0));
    }

    #[test]
    fn preserves_original_when_no_target_boundary_is_available() {
        let original = image(2, 2, 0.6);
        let donors = vec![Some([0.2; 3]); 4];
        assert_eq!(heal_patch(&original, &donors, &[1.0; 4]).unwrap(), original);
        assert_eq!(
            heal_patch(&original, &[None, Some([0.2; 3]), None, None], &[1.0; 4]).unwrap(),
            original
        );
    }
}

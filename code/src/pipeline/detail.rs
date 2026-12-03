//! Spatial Presence adjustment stages in working linear Rec.709/sRGB (`f32`):
//! Dehaze, Clarity, and Texture.
//!
//! All stages are deterministic, resolution-independent (radii scale with image
//! long edge relative to the 2048 px preview reference), exact identity at
//! `0.0`, safe on non-finite inputs, and accept an optional `MaskView`.

use crate::pipeline::color::linear_luminance;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::mask::{blend_rgb, MaskView};

/// Dehaze (`-100..=100`, neutral `0.0`) in working linear Rec.709/sRGB.
///
/// Positive values estimate and remove atmospheric haze using a fast,
/// halo-suppressed 1/8-scale dark-channel veil; negative values smoothly add
/// atmospheric haze toward the estimated airlight.
pub fn apply_dehaze(image: &mut LinearRgbImage, dehaze: f32, mask: Option<MaskView<'_>>) {
    if !dehaze.is_finite() || dehaze == 0.0 {
        return;
    }
    let width = image.width;
    let height = image.height;
    let d = dehaze.clamp(-100.0, 100.0) / 100.0;

    // Build a coarse 1/8-scale dark-channel veil plane for fast, halo-free
    // transmission estimation.
    let (coarse_w, coarse_h, mut veil) = build_dark_channel_coarse(image, 8);
    let long_edge = width.max(height) as f32;
    let blur_radius = ((long_edge / 2048.0) * 2.0).round().clamp(1.0, 6.0) as usize;
    box_blur_plane(&mut veil, coarse_w, coarse_h, blur_radius, 2);

    let airlight = estimate_airlight(&veil);
    let valid_mask = mask.filter(|m| m.matches_dimensions(width, height));

    if d > 0.0 {
        let strength = d * 0.75;
        for y in 0..height {
            let v_coord = (y as f32 + 0.5) * (coarse_h as f32 / height as f32) - 0.5;
            let row_start = y * width;
            for x in 0..width {
                let u_coord = (x as f32 + 0.5) * (coarse_w as f32 / width as f32) - 0.5;
                let local_veil = sample_bilinear(&veil, coarse_w, coarse_h, u_coord, v_coord);
                let transmission = (1.0 - strength * (local_veil / airlight)).clamp(0.25, 1.0);
                let inv_t = 1.0 / transmission;
                let veil_term = airlight * (1.0 - transmission);

                let pixel_idx = row_start + x;
                let base = pixel_idx * 3;
                let orig = [image.data[base], image.data[base + 1], image.data[base + 2]];
                let modified = [
                    ((orig[0] - veil_term) * inv_t).max(0.0),
                    ((orig[1] - veil_term) * inv_t).max(0.0),
                    ((orig[2] - veil_term) * inv_t).max(0.0),
                ];
                let out = match valid_mask {
                    Some(m) => blend_rgb(orig, modified, m.weights()[pixel_idx]),
                    None => modified,
                };
                image.data[base] = out[0];
                image.data[base + 1] = out[1];
                image.data[base + 2] = out[2];
            }
        }
    } else {
        let fog = (-d) * 0.55;
        let keep = 1.0 - fog;
        let haze_add = airlight * fog;
        match valid_mask {
            None => {
                for pixel in image.data.as_chunks_mut::<3>().0 {
                    pixel[0] = (pixel[0] * keep + haze_add).max(0.0);
                    pixel[1] = (pixel[1] * keep + haze_add).max(0.0);
                    pixel[2] = (pixel[2] * keep + haze_add).max(0.0);
                }
            }
            Some(m) => {
                for (pixel, &weight) in image
                    .data
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(m.weights())
                {
                    let orig = *pixel;
                    let modified = [
                        (orig[0] * keep + haze_add).max(0.0),
                        (orig[1] * keep + haze_add).max(0.0),
                        (orig[2] * keep + haze_add).max(0.0),
                    ];
                    *pixel = blend_rgb(orig, modified, weight);
                }
            }
        }
    }
}

/// Clarity (`-100..=100`, neutral `0.0`) in working linear Rec.709/sRGB.
///
/// Enhances or softens midtone local contrast using a coarse blurred
/// perceptual-luminance base computed at 1/4 scale (~28 px effective radius
/// at 2048 px) and weighted toward midtones (`4 * l * (1 - l)`).
pub fn apply_clarity(image: &mut LinearRgbImage, clarity: f32, mask: Option<MaskView<'_>>) {
    if !clarity.is_finite() || clarity == 0.0 {
        return;
    }
    let width = image.width;
    let height = image.height;
    let amount = (clarity.clamp(-100.0, 100.0) / 100.0) * 0.85;

    let luma_p = extract_perceptual_luma(image);
    let (coarse_w, coarse_h, mut coarse) = downscale_plane(&luma_p, width, height, 4);
    let long_edge = width.max(height) as f32;
    let blur_radius = ((long_edge / 2048.0) * 7.0).round().clamp(1.0, 14.0) as usize;
    box_blur_plane(&mut coarse, coarse_w, coarse_h, blur_radius, 2);

    let valid_mask = mask.filter(|m| m.matches_dimensions(width, height));
    for y in 0..height {
        let v_coord = (y as f32 + 0.5) * (coarse_h as f32 / height as f32) - 0.5;
        let row_start = y * width;
        for x in 0..width {
            let u_coord = (x as f32 + 0.5) * (coarse_w as f32 / width as f32) - 0.5;
            let pixel_idx = row_start + x;
            let l = luma_p[pixel_idx];
            let l_blur = sample_bilinear(&coarse, coarse_w, coarse_h, u_coord, v_coord);

            let l_clamped = l.clamp(0.0, 1.0);
            let midtone_weight = 4.0 * l_clamped * (1.0 - l_clamped);
            let detail = (l - l_blur).clamp(-0.35, 0.35);
            let l_new = (l + amount * midtone_weight * detail).max(0.0);

            apply_luma_ratio(image, pixel_idx, l * l, l_new * l_new, valid_mask);
        }
    }
}

/// Texture (`-100..=100`, neutral `0.0`) in working linear Rec.709/sRGB.
///
/// Enhances or smooths fine high-frequency detail using a full-resolution
/// 2-pass O(N) sliding-window box blur (~3 px radius at 2048 px).
pub fn apply_texture(image: &mut LinearRgbImage, texture: f32, mask: Option<MaskView<'_>>) {
    if !texture.is_finite() || texture == 0.0 {
        return;
    }
    let width = image.width;
    let height = image.height;
    let amount = (texture.clamp(-100.0, 100.0) / 100.0) * 0.9;

    let luma_p = extract_perceptual_luma(image);
    let mut blurred = luma_p.clone();
    let long_edge = width.max(height) as f32;
    let radius = ((long_edge / 2048.0) * 3.0).round().clamp(1.0, 6.0) as usize;
    box_blur_plane(&mut blurred, width, height, radius, 2);

    let valid_mask = mask.filter(|m| m.matches_dimensions(width, height));
    for (pixel_idx, (&l, &l_blur)) in luma_p.iter().zip(blurred.iter()).enumerate() {
        let detail = (l - l_blur).clamp(-0.25, 0.25);
        let l_new = (l + amount * detail).max(0.0);
        apply_luma_ratio(image, pixel_idx, l * l, l_new * l_new, valid_mask);
    }
}

#[inline]
fn apply_luma_ratio(
    image: &mut LinearRgbImage,
    pixel_idx: usize,
    current_y: f32,
    target_y: f32,
    mask: Option<MaskView<'_>>,
) {
    let base = pixel_idx * 3;
    let orig = [image.data[base], image.data[base + 1], image.data[base + 2]];
    let modified = if current_y > 1e-6 {
        let scale = (target_y / current_y).max(0.0);
        [orig[0] * scale, orig[1] * scale, orig[2] * scale]
    } else {
        let v = target_y.max(0.0);
        [v, v, v]
    };
    let out = match mask {
        Some(m) => blend_rgb(orig, modified, m.weights()[pixel_idx]),
        None => modified,
    };
    image.data[base] = out[0];
    image.data[base + 1] = out[1];
    image.data[base + 2] = out[2];
}

/// Fast perceptual luminance (`sqrt(Y)`) using hardware `sqrt` instead of `powf`.
fn extract_perceptual_luma(image: &LinearRgbImage) -> Vec<f32> {
    image
        .data
        .as_chunks::<3>()
        .0
        .iter()
        .map(|&[r, g, b]| linear_luminance(r, g, b).max(0.0).sqrt())
        .collect()
}

/// Builds a coarse dark-channel plane by blending each block's minimum and
/// mean dark channel (`min(R, G, B)`), suppressing single-pixel noise and
/// hard block halos.
fn build_dark_channel_coarse(image: &LinearRgbImage, scale: usize) -> (usize, usize, Vec<f32>) {
    let coarse_w = image.width.div_ceil(scale).max(1);
    let coarse_h = image.height.div_ceil(scale).max(1);
    let mut plane = vec![0.0f32; coarse_w * coarse_h];

    for cy in 0..coarse_h {
        let y0 = cy * scale;
        let y1 = (y0 + scale).min(image.height);
        for cx in 0..coarse_w {
            let x0 = cx * scale;
            let x1 = (x0 + scale).min(image.width);
            let mut block_min = f32::INFINITY;
            let mut block_sum = 0.0f32;
            let mut count = 0u32;

            for y in y0..y1 {
                let row = y * image.width;
                for x in x0..x1 {
                    let base = (row + x) * 3;
                    let dark = image.data[base]
                        .min(image.data[base + 1])
                        .min(image.data[base + 2])
                        .max(0.0);
                    block_min = block_min.min(dark);
                    block_sum += dark;
                    count += 1;
                }
            }
            let mean = if count > 0 {
                block_sum / count as f32
            } else {
                0.0
            };
            let min_val = if block_min.is_finite() {
                block_min
            } else {
                0.0
            };
            plane[cy * coarse_w + cx] = 0.7 * min_val + 0.3 * mean;
        }
    }

    (coarse_w, coarse_h, plane)
}

/// Estimates atmospheric airlight from the upper tail of the smoothed dark
/// channel, clamped into a safe linear range so dark or flat scenes remain
/// numerically stable.
fn estimate_airlight(veil: &[f32]) -> f32 {
    let peak = veil.iter().copied().fold(0.0f32, f32::max);
    peak.clamp(0.45, 1.2)
}

/// Box-averages a single-channel plane down by `scale`.
fn downscale_plane(
    src: &[f32],
    width: usize,
    height: usize,
    scale: usize,
) -> (usize, usize, Vec<f32>) {
    let coarse_w = width.div_ceil(scale).max(1);
    let coarse_h = height.div_ceil(scale).max(1);
    let mut dst = vec![0.0f32; coarse_w * coarse_h];

    for cy in 0..coarse_h {
        let y0 = cy * scale;
        let y1 = (y0 + scale).min(height);
        for cx in 0..coarse_w {
            let x0 = cx * scale;
            let x1 = (x0 + scale).min(width);
            let mut sum = 0.0f32;
            let mut count = 0u32;
            for y in y0..y1 {
                let row = y * width;
                for x in x0..x1 {
                    sum += src[row + x];
                    count += 1;
                }
            }
            dst[cy * coarse_w + cx] = if count > 0 { sum / count as f32 } else { 0.0 };
        }
    }

    (coarse_w, coarse_h, dst)
}

/// Separable O(N) sliding-window box blur (`passes` iterations).
fn box_blur_plane(plane: &mut [f32], width: usize, height: usize, radius: usize, passes: usize) {
    if radius == 0 || width == 0 || height == 0 || plane.len() != width * height {
        return;
    }
    let mut temp = vec![0.0f32; plane.len()];
    let window = (2 * radius + 1) as f32;
    let inv_window = 1.0 / window;

    for _ in 0..passes {
        // Horizontal pass: plane -> temp.
        for y in 0..height {
            let row = y * width;
            let mut acc = plane[row] * (radius as f32 + 1.0);
            for k in 1..=radius {
                acc += plane[row + k.min(width - 1)];
            }
            for x in 0..width {
                temp[row + x] = acc * inv_window;
                let add_idx = (x + radius + 1).min(width - 1);
                let sub_idx = x.saturating_sub(radius);
                acc += plane[row + add_idx] - plane[row + sub_idx];
            }
        }

        // Vertical pass: temp -> plane.
        for x in 0..width {
            let mut acc = temp[x] * (radius as f32 + 1.0);
            for k in 1..=radius {
                acc += temp[k.min(height - 1) * width + x];
            }
            for y in 0..height {
                plane[y * width + x] = acc * inv_window;
                let add_y = (y + radius + 1).min(height - 1);
                let sub_y = y.saturating_sub(radius);
                acc += temp[add_y * width + x] - temp[sub_y * width + x];
            }
        }
    }
}

#[inline]
fn sample_bilinear(plane: &[f32], width: usize, height: usize, x: f32, y: f32) -> f32 {
    let cx = x.clamp(0.0, (width - 1) as f32);
    let cy = y.clamp(0.0, (height - 1) as f32);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let fx = cx - x0 as f32;
    let fy = cy - y0 as f32;

    let top = plane[y0 * width + x0] * (1.0 - fx) + plane[y0 * width + x1] * fx;
    let bottom = plane[y1 * width + x0] * (1.0 - fx) + plane[y1 * width + x1] * fx;
    top * (1.0 - fy) + bottom * fy
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkerboard(size: usize, low: f32, high: f32) -> LinearRgbImage {
        let mut data = Vec::with_capacity(size * size * 3);
        for y in 0..size {
            for x in 0..size {
                let v = if (x + y) % 2 == 0 { high } else { low };
                data.extend_from_slice(&[v, v, v]);
            }
        }
        LinearRgbImage::new(size, size, data).unwrap()
    }

    #[test]
    fn all_presence_stages_are_exact_identity_at_zero_and_ignore_non_finite() {
        let orig = checkerboard(16, 0.15, 0.45);
        let mut img = orig.clone();
        apply_dehaze(&mut img, 0.0, None);
        apply_clarity(&mut img, 0.0, None);
        apply_texture(&mut img, 0.0, None);
        apply_dehaze(&mut img, f32::NAN, None);
        apply_clarity(&mut img, f32::INFINITY, None);
        apply_texture(&mut img, f32::NEG_INFINITY, None);
        assert_eq!(img.data, orig.data);
    }

    #[test]
    fn texture_and_clarity_preserve_uniform_flat_fields() {
        let flat = LinearRgbImage::new(16, 16, vec![0.25; 16 * 16 * 3]).unwrap();
        let mut t = flat.clone();
        apply_texture(&mut t, 80.0, None);
        let mut c = flat.clone();
        apply_clarity(&mut c, 80.0, None);

        for (&a, &b) in flat.data.iter().zip(t.data.iter()) {
            assert!((a - b).abs() < 1e-4, "texture altered flat field: {a} vs {b}");
        }
        for (&a, &b) in flat.data.iter().zip(c.data.iter()) {
            assert!((a - b).abs() < 1e-4, "clarity altered flat field: {a} vs {b}");
        }
    }

    #[test]
    fn texture_boosts_and_softens_fine_checkerboard_contrast() {
        let base = checkerboard(16, 0.2, 0.4);
        let base_diff = base.data[0] - base.data[3];

        let mut boosted = base.clone();
        apply_texture(&mut boosted, 80.0, None);
        let boosted_diff = boosted.data[0] - boosted.data[3];
        assert!(
            boosted_diff > base_diff,
            "expected +texture diff ({boosted_diff}) > base ({base_diff})"
        );

        let mut softened = base.clone();
        apply_texture(&mut softened, -80.0, None);
        let softened_diff = softened.data[0] - softened.data[3];
        assert!(
            softened_diff < base_diff,
            "expected -texture diff ({softened_diff}) < base ({base_diff})"
        );
    }

    #[test]
    fn clarity_increases_and_decreases_midtone_step_edge_contrast() {
        // 32x16 image with a midtone vertical step edge at x = 16.
        let mut data = Vec::with_capacity(32 * 16 * 3);
        for _y in 0..16 {
            for x in 0..32 {
                let v = if x < 16 { 0.15 } else { 0.35 };
                data.extend_from_slice(&[v, v, v]);
            }
        }
        let base = LinearRgbImage::new(32, 16, data).unwrap();
        let left_idx = (8 * 32 + 15) * 3;
        let right_idx = (8 * 32 + 16) * 3;
        let base_step = base.data[right_idx] - base.data[left_idx];

        let mut plus = base.clone();
        apply_clarity(&mut plus, 80.0, None);
        let plus_step = plus.data[right_idx] - plus.data[left_idx];
        assert!(plus_step > base_step);

        let mut minus = base.clone();
        apply_clarity(&mut minus, -80.0, None);
        let minus_step = minus.data[right_idx] - minus.data[left_idx];
        assert!(minus_step < base_step);
    }

    #[test]
    fn dehaze_removes_veil_when_positive_and_adds_haze_when_negative() {
        // Hazy low-contrast scene: bright veil across image + darker center.
        let mut data = Vec::with_capacity(16 * 16 * 3);
        for y in 0..16 {
            for x in 0..16 {
                let v = if (4..12).contains(&x) && (4..12).contains(&y) {
                    0.35
                } else {
                    0.55
                };
                data.extend_from_slice(&[v, v, v]);
            }
        }
        let base = LinearRgbImage::new(16, 16, data).unwrap();
        let center = (8 * 16 + 8) * 3;
        let corner = 0;

        let mut dehazed = base.clone();
        apply_dehaze(&mut dehazed, 80.0, None);
        assert!(
            dehazed.data[center] < base.data[center],
            "expected +dehaze to deepen hazy darks"
        );
        assert!(
            (dehazed.data[corner] - dehazed.data[center])
                > (base.data[corner] - base.data[center]),
            "expected +dehaze to expand contrast"
        );

        let mut hazed = base.clone();
        apply_dehaze(&mut hazed, -80.0, None);
        assert!(hazed.data[center] > base.data[center]);
    }

    #[test]
    fn presence_stages_respect_mask_weights() {
        let base = checkerboard(16, 0.2, 0.5);
        let mut weights = vec![0.0f32; 16 * 16];
        weights[1] = 1.0;
        let mask = MaskView::new(16, 16, &weights);

        let mut t = base.clone();
        apply_texture(&mut t, 100.0, mask);
        assert_eq!(&t.data[0..3], &base.data[0..3]);
        assert_ne!(&t.data[3..6], &base.data[3..6]);

        let mut d = base.clone();
        apply_dehaze(&mut d, 100.0, mask);
        assert_eq!(&d.data[0..3], &base.data[0..3]);
        assert_ne!(&d.data[3..6], &base.data[3..6]);
    }
}

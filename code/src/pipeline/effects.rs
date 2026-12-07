//! Step 5 Output Effects stages in working linear Rec.709/sRGB (`f32`):
//! Sharpening & Edge Masking, Deterministic Film Grain, and Creative Vignette.
//!
//! All stages are deterministic, resolution-independent (scaled relative to
//! `PREVIEW_MAX_LONG_EDGE = 2048` so preview and full-resolution export match),
//! exact no-ops at neutral, and accept an optional `MaskView`.

use crate::core::sidecar::{GrainState, SharpeningState, VignetteState};
use crate::pipeline::color::linear_luminance;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::mask::{blend_rgb, MaskView};
use crate::pipeline::parallel::for_each_row_band_mut;

/// Step 5a — Perceptual-luminance Unsharp Mask with gradient-magnitude Edge
/// Masking in working linear Rec.709/sRGB.
pub fn apply_sharpening(
    image: &mut LinearRgbImage,
    sharp: &SharpeningState,
    mask: Option<MaskView<'_>>,
) {
    if !sharp.amount.is_finite() || sharp.amount <= 0.0 || image.width < 2 || image.height < 2 {
        return;
    }

    let width = image.width;
    let height = image.height;
    let n = width * height;
    let gain = (sharp.amount.clamp(0.0, 150.0) / 100.0) * 1.6;
    let masking_norm = sharp.masking.clamp(0.0, 100.0) / 100.0;

    let long_edge = width.max(height) as f32;
    let scaled_radius = (sharp.radius.clamp(0.5, 3.0) * (long_edge / 2048.0)).clamp(0.5, 12.0);
    let r_low = scaled_radius.floor() as usize;
    let r_high = scaled_radius.ceil() as usize;
    let r_frac = scaled_radius - r_low as f32;

    // Extract perceptual luminance plane using fast hardware `sqrt` (gamma 2.0).
    let mut luma_p = vec![0.0f32; n];
    let src_data = &image.data;
    for_each_row_band_mut(&mut luma_p, height, width, |start_row, band| {
        let src_start = start_row * width * 3;
        let src_pixels = src_data[src_start..src_start + band.len() * 3]
            .as_chunks::<3>()
            .0;
        for (dst, pixel) in band.iter_mut().zip(src_pixels.iter()) {
            let y = linear_luminance(pixel[0].max(0.0), pixel[1].max(0.0), pixel[2].max(0.0));
            *dst = y.sqrt();
        }
    });

    // Build Gaussian-like blurred luma via 2-pass separable box blur, blending
    // adjacent integer radii for smooth fractional radius transitions.
    let blurred = if r_low == r_high || r_frac < 0.05 {
        let mut b = luma_p.clone();
        if r_low > 0 {
            box_blur_plane(&mut b, width, height, r_low, 2);
        }
        b
    } else if r_frac > 0.95 {
        let mut b = luma_p.clone();
        box_blur_plane(&mut b, width, height, r_high, 2);
        b
    } else {
        let mut b_low = luma_p.clone();
        if r_low > 0 {
            box_blur_plane(&mut b_low, width, height, r_low, 2);
        }
        let mut b_high = luma_p.clone();
        box_blur_plane(&mut b_high, width, height, r_high, 2);
        for (lo, hi) in b_low.iter_mut().zip(b_high.iter()) {
            *lo += r_frac * (*hi - *lo);
        }
        b_low
    };

    let mask_weights = mask
        .filter(|mk| mk.matches_dimensions(width, height))
        .map(MaskView::weights);
    let edge_thresh = masking_norm * 0.12;
    let luma_ref = &luma_p;
    let blurred_ref = &blurred;

    for_each_row_band_mut(&mut image.data, height, width * 3, |start_row, band| {
        let row_stride = width * 3;
        for (local_y, row_rgb) in band.chunks_exact_mut(row_stride).enumerate() {
            let y = start_row + local_y;
            let y_prev = y.saturating_sub(1);
            let y_next = (y + 1).min(height - 1);
            let row = y * width;
            let row_pixels = row_rgb.as_chunks_mut::<3>().0;

            for (x, pixel) in row_pixels.iter_mut().enumerate() {
                let idx = row + x;
                let orig_l = luma_ref[idx];
                if orig_l <= 1e-5 {
                    continue;
                }
                let detail = orig_l - blurred_ref[idx];
                if detail.abs() <= 1e-6 {
                    continue;
                }

                let edge_gate = if masking_norm > 0.0 {
                    let x_prev = x.saturating_sub(1);
                    let x_next = (x + 1).min(width - 1);
                    let gx = (blurred_ref[row + x_next] - blurred_ref[row + x_prev]) * 0.5;
                    let gy = (blurred_ref[y_next * width + x] - blurred_ref[y_prev * width + x]) * 0.5;
                    let grad = (gx * gx + gy * gy).sqrt();
                    smoothstep(edge_thresh * 0.5, edge_thresh * 1.5 + 1e-4, grad)
                } else {
                    1.0
                };

                let new_l = (orig_l + detail * gain * edge_gate).max(0.0);
                let r = new_l / orig_l;
                let ratio = (r * r).clamp(0.0, 4.0);

                let orig = *pixel;
                let modified = [
                    (orig[0] * ratio).max(0.0),
                    (orig[1] * ratio).max(0.0),
                    (orig[2] * ratio).max(0.0),
                ];
                *pixel = match mask_weights {
                    Some(weights) => blend_rgb(orig, modified, weights[idx]),
                    None => modified,
                };
            }
        }
    });
}

/// Step 5b — Deterministic, resolution-independent procedural Film Grain in
/// working linear Rec.709/sRGB.
pub fn apply_grain(image: &mut LinearRgbImage, grain: &GrainState, mask: Option<MaskView<'_>>) {
    if !grain.amount.is_finite() || grain.amount <= 0.0 || image.width == 0 || image.height == 0 {
        return;
    }

    let width = image.width;
    let height = image.height;
    let long_edge = width.max(height) as f32;
    let inv_long_edge = 1.0 / long_edge;

    let amount = grain.amount.clamp(0.0, 100.0) / 100.0;
    let size = grain.size.clamp(0.0, 100.0) / 100.0;
    let roughness = grain.roughness.clamp(0.0, 100.0) / 100.0;

    // Resolution-independent grain lattice frequency across the image long edge.
    // Size 0 -> fine (~1600 cells/long-edge); Size 100 -> coarse (~340 cells).
    let coarse_freq = 1600.0 - size * 1260.0;
    let fine_freq = coarse_freq * 2.1;
    let fine_mix = roughness * 0.65;
    let coarse_mix = 1.0 - fine_mix;
    let strength = amount * 0.16;

    let mask_weights = mask
        .filter(|mk| mk.matches_dimensions(width, height))
        .map(MaskView::weights);

    for_each_row_band_mut(&mut image.data, height, width * 3, |start_row, band| {
        let row_stride = width * 3;
        for (local_y, row_rgb) in band.chunks_exact_mut(row_stride).enumerate() {
            let y = start_row + local_y;
            let v = (y as f32 + 0.5) * inv_long_edge;
            let v_coarse = v * coarse_freq;
            let v_fine = v * fine_freq;
            let row = y * width;
            let row_pixels = row_rgb.as_chunks_mut::<3>().0;

            for (x, pixel) in row_pixels.iter_mut().enumerate() {
                let u = (x as f32 + 0.5) * inv_long_edge;
                let orig = *pixel;

                let y_lin = linear_luminance(orig[0].max(0.0), orig[1].max(0.0), orig[2].max(0.0));
                let l_p = y_lin.clamp(0.0, 1.0).sqrt();

                let coarse_n = value_noise_2d(u * coarse_freq, v_coarse, 0x9E37_79B9);
                let fine_n = value_noise_2d(u * fine_freq, v_fine, 0x517C_C1B7);
                let noise = coarse_mix * coarse_n + fine_mix * fine_n;

                // Midtone-weighted film-emulsion envelope.
                let emulsion = 0.25 + 0.75 * (4.0 * l_p * (1.0 - l_p)).clamp(0.0, 1.0);
                let delta_p = noise * strength * emulsion;

                let modified = if y_lin > 1e-5 {
                    let new_l_p = (l_p + delta_p).max(0.0);
                    let r = new_l_p / l_p.max(1e-5);
                    let ratio = (r * r).clamp(0.0, 4.0);
                    [
                        (orig[0] * ratio).max(0.0),
                        (orig[1] * ratio).max(0.0),
                        (orig[2] * ratio).max(0.0),
                    ]
                } else {
                    let d = delta_p.max(0.0);
                    let lift = d * d;
                    [orig[0] + lift, orig[1] + lift, orig[2] + lift]
                };

                *pixel = match mask_weights {
                    Some(weights) => blend_rgb(orig, modified, weights[row + x]),
                    None => modified,
                };
            }
        }
    });
}

/// Step 5c — Post-crop Creative Vignette in working linear Rec.709/sRGB.
/// Negative `amount` darkens corners (exposure gain `< 1.0`); positive lightens.
pub fn apply_vignette(
    image: &mut LinearRgbImage,
    vig: &VignetteState,
    mask: Option<MaskView<'_>>,
) {
    if !vig.amount.is_finite() || vig.amount == 0.0 || image.width == 0 || image.height == 0 {
        return;
    }

    let width = image.width;
    let height = image.height;
    let w_f = width as f32;
    let h_f = height as f32;
    let max_dim = w_f.max(h_f).max(1.0);

    let amount_ev = (vig.amount.clamp(-100.0, 100.0) / 100.0) * 2.5;
    let midpoint = 0.15 + (vig.midpoint.clamp(0.0, 100.0) / 100.0) * 0.85;
    let feather = 0.06 + (vig.feather.clamp(0.0, 100.0) / 100.0) * 0.94;
    let roundness = vig.roundness.clamp(-100.0, 100.0) / 100.0;

    // Negative roundness moves toward a rounded rectangle (super-ellipse p > 2);
    // positive roundness moves toward a true aspect-corrected circle (p == 2).
    let is_elliptical = roundness >= 0.0;
    let exp_p = if is_elliptical {
        2.0
    } else {
        2.0 + (-roundness) * 5.0
    };
    let inv_exp_p = 1.0 / exp_p;
    let circle_mix = roundness.max(0.0);
    let sx = 1.0 + circle_mix * ((w_f / max_dim) - 1.0);
    let sy = 1.0 + circle_mix * ((h_f / max_dim) - 1.0);
    // Normalize corner radius so `r = 1.0` lands consistently near the edges.
    let corner_scale = ((sx.powf(exp_p) + sy.powf(exp_p)).powf(inv_exp_p)).max(1e-4);
    let inv_corner_scale = 1.0 / corner_scale;

    let edge0 = (midpoint - feather * 0.5).max(0.0);
    let edge1 = (midpoint + feather * 0.75).max(edge0 + 0.04);

    // Precompute gain = 2^(falloff * amount_ev) over falloff in [0, 1].
    const GAIN_LUT_STEPS: usize = 512;
    let mut gain_lut = [1.0f32; GAIN_LUT_STEPS + 1];
    for (i, slot) in gain_lut.iter_mut().enumerate() {
        let t = i as f32 / GAIN_LUT_STEPS as f32;
        *slot = 2.0_f32.powf(t * amount_ev);
    }

    let mask_weights = mask
        .filter(|mk| mk.matches_dimensions(width, height))
        .map(MaskView::weights);
    let inv_w = 2.0 / w_f;
    let inv_h = 2.0 / h_f;

    for_each_row_band_mut(&mut image.data, height, width * 3, |start_row, band| {
        let row_stride = width * 3;
        for (local_y, row_rgb) in band.chunks_exact_mut(row_stride).enumerate() {
            let y = start_row + local_y;
            let ny = ((y as f32 + 0.5) * inv_h - 1.0) * sy;
            let ny_term = if is_elliptical {
                ny * ny
            } else {
                ny.abs().powf(exp_p)
            };
            let row = y * width;
            let row_pixels = row_rgb.as_chunks_mut::<3>().0;

            for (x, pixel) in row_pixels.iter_mut().enumerate() {
                let nx = ((x as f32 + 0.5) * inv_w - 1.0) * sx;
                let dist = if is_elliptical {
                    (nx * nx + ny_term).sqrt() * inv_corner_scale
                } else {
                    (nx.abs().powf(exp_p) + ny_term).powf(inv_exp_p) * inv_corner_scale
                };
                let falloff = smoothstep(edge0, edge1, dist);
                if falloff <= 0.0 {
                    continue;
                }
                let scaled = falloff * GAIN_LUT_STEPS as f32;
                let idx_lut = (scaled as usize).min(GAIN_LUT_STEPS - 1);
                let frac = scaled - idx_lut as f32;
                let gain = gain_lut[idx_lut] + frac * (gain_lut[idx_lut + 1] - gain_lut[idx_lut]);

                let orig = *pixel;
                let modified = [
                    (orig[0] * gain).max(0.0),
                    (orig[1] * gain).max(0.0),
                    (orig[2] * gain).max(0.0),
                ];
                *pixel = match mask_weights {
                    Some(weights) => blend_rgb(orig, modified, weights[row + x]),
                    None => modified,
                };
            }
        }
    });
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let denom = edge1 - edge0;
    if denom.abs() < 1e-6 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / denom).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn hash_signed_unit(ix: i32, iy: i32, seed: u32) -> f32 {
    let mut h = (ix as u32).wrapping_mul(0x85EB_CA6B)
        ^ (iy as u32).wrapping_mul(0xC2B2_AE35)
        ^ seed;
    h ^= h >> 16;
    h = h.wrapping_mul(0x7FEB_352D);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846C_A68B);
    h ^= h >> 16;
    // Triangular zero-mean distribution in [-1, 1] from two independent 16-bit halves.
    let u1 = (h & 0xFFFF) as f32 / 65535.0;
    let u2 = ((h >> 16) & 0xFFFF) as f32 / 65535.0;
    (u1 + u2) - 1.0
}

#[inline]
fn value_noise_2d(x: f32, y: f32, seed: u32) -> f32 {
    let ix = x.floor() as i32;
    let iy = y.floor() as i32;
    let fx = x - ix as f32;
    let fy = y - iy as f32;
    let sx = fx * fx * (3.0 - 2.0 * fx);
    let sy = fy * fy * (3.0 - 2.0 * fy);

    let n00 = hash_signed_unit(ix, iy, seed);
    let n10 = hash_signed_unit(ix + 1, iy, seed);
    let n01 = hash_signed_unit(ix, iy + 1, seed);
    let n11 = hash_signed_unit(ix + 1, iy + 1, seed);

    let nx0 = n00 + sx * (n10 - n00);
    let nx1 = n01 + sx * (n11 - n01);
    nx0 + sy * (nx1 - nx0)
}

/// Fast separable O(N) sliding-sum box blur on a single `f32` plane.
fn box_blur_plane(plane: &mut [f32], width: usize, height: usize, radius: usize, passes: usize) {
    if radius == 0 || width == 0 || height == 0 {
        return;
    }
    let mut scratch = vec![0.0f32; plane.len()];
    let window = (2 * radius + 1) as f32;
    let inv_window = 1.0 / window;

    for _ in 0..passes {
        // Horizontal pass.
        for y in 0..height {
            let row = y * width;
            let mut sum = plane[row] * (radius as f32 + 1.0);
            for dx in 1..=radius {
                sum += plane[row + dx.min(width - 1)];
            }
            for x in 0..width {
                scratch[row + x] = sum * inv_window;
                let left = x.saturating_sub(radius);
                let right = (x + radius + 1).min(width - 1);
                sum += plane[row + right] - plane[row + left];
            }
        }
        // Vertical pass.
        for x in 0..width {
            let mut sum = scratch[x] * (radius as f32 + 1.0);
            for dy in 1..=radius {
                sum += scratch[dy.min(height - 1) * width + x];
            }
            for y in 0..height {
                plane[y * width + x] = sum * inv_window;
                let top = y.saturating_sub(radius);
                let bottom = (y + radius + 1).min(height - 1);
                sum += scratch[bottom * width + x] - scratch[top * width + x];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_effects_are_exact_noops() {
        let mut img = LinearRgbImage::new(4, 4, vec![0.35; 4 * 4 * 3]).unwrap();
        let before = img.data.clone();
        apply_sharpening(&mut img, &SharpeningState::default(), None);
        apply_grain(&mut img, &GrainState::default(), None);
        apply_vignette(&mut img, &VignetteState::default(), None);
        assert_eq!(img.data, before);
    }

    #[test]
    fn sharpening_boosts_edges_and_masking_protects_flat_regions() {
        let w = 16;
        let h = 16;
        let mut data = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let v = if x < 8 { 0.2 } else { 0.6 };
                let jitter = if y == 0 && x == 1 { 0.005 } else { 0.0 };
                data.extend_from_slice(&[v + jitter, v + jitter, v + jitter]);
            }
        }
        let mut unmasked = LinearRgbImage::new(w, h, data.clone()).unwrap();
        apply_sharpening(
            &mut unmasked,
            &SharpeningState {
                amount: 100.0,
                radius: 1.5,
                masking: 0.0,
            },
            None,
        );
        // Step edge contrast increases on the bright side of the edge (x=8 vs x=7).
        let row = 8 * w;
        assert!(unmasked.data[(row + 8) * 3] > 0.6);
        assert!(unmasked.data[(row + 7) * 3] < 0.2);

        // High masking suppresses sharpening of the tiny 0.005 flat-area jitter.
        let mut masked = LinearRgbImage::new(w, h, data).unwrap();
        apply_sharpening(
            &mut masked,
            &SharpeningState {
                amount: 100.0,
                radius: 1.5,
                masking: 90.0,
            },
            None,
        );
        let unmasked_jitter_diff = (unmasked.data[3] - 0.205).abs();
        let masked_jitter_diff = (masked.data[3] - 0.205).abs();
        assert!(masked_jitter_diff < unmasked_jitter_diff);
    }

    #[test]
    fn grain_is_deterministic_and_roughly_zero_mean() {
        let base = LinearRgbImage::new(32, 32, vec![0.25; 32 * 32 * 3]).unwrap();
        let mut a = base.clone();
        let mut b = base;
        let grain = GrainState {
            amount: 50.0,
            size: 35.0,
            roughness: 50.0,
        };
        apply_grain(&mut a, &grain, None);
        apply_grain(&mut b, &grain, None);
        assert_eq!(a.data, b.data);

        let mean = a.data.iter().copied().sum::<f32>() / a.data.len() as f32;
        assert!((mean - 0.25).abs() < 0.03, "unexpected grain mean {mean}");
    }

    #[test]
    fn vignette_darkens_corners_while_leaving_center_unchanged() {
        let mut img = LinearRgbImage::new(21, 21, vec![0.5; 21 * 21 * 3]).unwrap();
        apply_vignette(
            &mut img,
            &VignetteState {
                amount: -60.0,
                midpoint: 50.0,
                roundness: 0.0,
                feather: 50.0,
            },
            None,
        );
        let center_idx = (10 * 21 + 10) * 3;
        assert!((img.data[center_idx] - 0.5).abs() < 1e-5);
        assert!(img.data[0] < 0.35);
    }
}

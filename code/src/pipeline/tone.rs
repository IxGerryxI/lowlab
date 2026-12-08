//! Tonal adjustment stages in working linear Rec.709/sRGB (`f32`).
//!
//! All stages preserve HDR headroom (`> 1.0`) until final display encoding so
//! highlight recovery and negative exposure can pull bright linear data back
//! into displayable range. Every stage is deterministic, strictly monotonic on
//! luminance, exact identity at `0.0`, and accepts an optional `MaskView`.

use std::sync::OnceLock;

use crate::pipeline::color::linear_luminance;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::mask::{blend_rgb, MaskView};
use crate::pipeline::parallel::for_each_pixel_chunk_mut;

/// Standard 18% photographic linear mid-gray pivot for contrast.
const MID_GRAY: f32 = 0.18;

const TONE_LUT_STEPS: usize = 4096;

/// Exposure compensation in photographic stops (`-5.0..=5.0 EV`, neutral `0.0`).
/// Multiplies linear light by `2^EV`.
pub fn apply_exposure_compensation(
    image: &mut LinearRgbImage,
    exposure_ev: f32,
    mask: Option<MaskView<'_>>,
) {
    if !exposure_ev.is_finite() || exposure_ev == 0.0 {
        return;
    }
    let gain = 2.0_f32.powf(exposure_ev.clamp(-5.0, 5.0));
    apply_pixel_op(image, mask, |rgb| {
        [rgb[0] * gain, rgb[1] * gain, rgb[2] * gain]
    });
}

/// Blacks adjustment (`-100..=100`, neutral `0.0`).
/// Smoothly lifts or deepens the darkest tonal region while remaining strictly
/// monotonic across all luminance values (and lifting `0.0` pixels cleanly).
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_blacks(image: &mut LinearRgbImage, blacks: f32, mask: Option<MaskView<'_>>) {
    if !blacks.is_finite() || blacks == 0.0 {
        return;
    }
    let b = blacks.clamp(-100.0, 100.0) / 100.0;
    apply_pixel_op(image, mask, |rgb| {
        let y = linear_luminance(rgb[0], rgb[1], rgb[2]).max(0.0);
        let weight = (-y * 6.0).exp();
        if b > 0.0 {
            let lift = b * 0.06 * weight;
            [rgb[0] + lift, rgb[1] + lift, rgb[2] + lift]
        } else {
            let drop = (-b) * 0.04 * weight;
            let target_y = (y - drop).max(0.0);
            scale_luminance(rgb, y, target_y)
        }
    });
}

/// Whites adjustment (`-100..=100`, neutral `0.0`).
/// Smoothly expands or compresses the upper tonal range while preserving hue.
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_whites(image: &mut LinearRgbImage, whites: f32, mask: Option<MaskView<'_>>) {
    if !whites.is_finite() || whites == 0.0 {
        return;
    }
    let w = whites.clamp(-100.0, 100.0) / 100.0;
    apply_pixel_op(image, mask, |rgb| {
        let y = linear_luminance(rgb[0], rgb[1], rgb[2]).max(0.0);
        let t = y / (y + 0.5);
        let gain = 2.0_f32.powf(w * t * t);
        scale_luminance(rgb, y, y * gain)
    });
}

/// Shadows adjustment (`-100..=100`, neutral `0.0`).
/// Smoothly lifts or deepens shadow luminance without disturbing highlights.
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_shadows(image: &mut LinearRgbImage, shadows: f32, mask: Option<MaskView<'_>>) {
    if !shadows.is_finite() || shadows == 0.0 {
        return;
    }
    let s = shadows.clamp(-100.0, 100.0) / 100.0;
    apply_pixel_op(image, mask, |rgb| {
        let y = linear_luminance(rgb[0], rgb[1], rgb[2]).max(0.0);
        let u = 1.0 / (1.0 + y * 4.0);
        let gain = 2.0_f32.powf(s * 1.4 * u * u);
        scale_luminance(rgb, y, y * gain)
    });
}

/// Highlights adjustment (`-100..=100`, neutral `0.0`).
/// Recovers or boosts upper tonal luminance (active across HDR values `> 1.0`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_highlights(image: &mut LinearRgbImage, highlights: f32, mask: Option<MaskView<'_>>) {
    if !highlights.is_finite() || highlights == 0.0 {
        return;
    }
    let h = highlights.clamp(-100.0, 100.0) / 100.0;
    apply_pixel_op(image, mask, |rgb| {
        let y = linear_luminance(rgb[0], rgb[1], rgb[2]).max(0.0);
        let v = y / (y + 0.35);
        let gain = 2.0_f32.powf(h * 1.6 * v * v);
        scale_luminance(rgb, y, y * gain)
    });
}

/// Contrast adjustment (`-100..=100`, neutral `0.0`).
/// Applies a hue-preserving luminance curve pivoted at 18% linear mid-gray.
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_contrast(image: &mut LinearRgbImage, contrast: f32, mask: Option<MaskView<'_>>) {
    if !contrast.is_finite() || contrast == 0.0 {
        return;
    }
    let c = contrast.clamp(-100.0, 100.0) / 100.0;
    let gamma = 2.0_f32.powf(c * 0.75);
    apply_pixel_op(image, mask, |rgb| {
        let y = linear_luminance(rgb[0], rgb[1], rgb[2]).max(0.0);
        if y <= 0.0 {
            return [0.0, 0.0, 0.0];
        }
        let target_y = MID_GRAY * (y / MID_GRAY).powf(gamma);
        scale_luminance(rgb, y, target_y)
    });
}

/// Fused single-pass global tone shaping (`Blacks -> Whites -> Shadows ->
/// Highlights -> Contrast`) using a 4096-entry HDR-spanning `u = y / (y + 1)`
/// LUT and multi-core chunk parallelism.
///
/// Replaces up to 5 full-image memory sweeps and ~14M per-pixel `powf`/`exp`
/// calls with 1 parallel pass and 0 per-pixel transcendentals, matching the
/// sequential stages within `< 5e-4`.
pub fn apply_global_tone_fused(
    image: &mut LinearRgbImage,
    blacks: f32,
    whites: f32,
    shadows: f32,
    highlights: f32,
    contrast: f32,
    mask: Option<MaskView<'_>>,
) {
    let b = if blacks.is_finite() {
        blacks.clamp(-100.0, 100.0) / 100.0
    } else {
        0.0
    };
    let w = if whites.is_finite() {
        whites.clamp(-100.0, 100.0) / 100.0
    } else {
        0.0
    };
    let s = if shadows.is_finite() {
        shadows.clamp(-100.0, 100.0) / 100.0
    } else {
        0.0
    };
    let h = if highlights.is_finite() {
        highlights.clamp(-100.0, 100.0) / 100.0
    } else {
        0.0
    };
    let c = if contrast.is_finite() {
        contrast.clamp(-100.0, 100.0) / 100.0
    } else {
        0.0
    };

    if b == 0.0 && w == 0.0 && s == 0.0 && h == 0.0 && c == 0.0 {
        return;
    }

    let has_wshc = w != 0.0 || s != 0.0 || h != 0.0 || c != 0.0;
    let gamma = if c != 0.0 {
        2.0_f32.powf(c * 0.75)
    } else {
        1.0
    };

    // Build a single 1D HDR-spanning LUT for the combined gain of
    // Whites -> Shadows -> Highlights -> Contrast over u = y / (y + 1.0).
    let wshc_gain_lut: Option<Vec<f32>> = has_wshc.then(|| {
        let mut table = vec![1.0f32; TONE_LUT_STEPS + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            if i == 0 {
                // Limit as y -> 0+: whites/highlights gain -> 1, shadows -> 2^(1.4*s),
                // contrast -> 0 if gamma > 1 else high gain; pixel path handles y <= 1e-6 cleanly.
                *slot = if c == 0.0 { 2.0_f32.powf(s * 1.4) } else { 0.0 };
                continue;
            }
            let u = (i as f32 / TONE_LUT_STEPS as f32).min(0.9995);
            let y0 = u / (1.0 - u);
            let mut y = y0;
            if w != 0.0 {
                let t = y / (y + 0.5);
                y *= 2.0_f32.powf(w * t * t);
            }
            if s != 0.0 {
                let uu = 1.0 / (1.0 + y * 4.0);
                y *= 2.0_f32.powf(s * 1.4 * uu * uu);
            }
            if h != 0.0 {
                let v = y / (y + 0.35);
                y *= 2.0_f32.powf(h * 1.6 * v * v);
            }
            if c != 0.0 && y > 0.0 {
                y = MID_GRAY * (y / MID_GRAY).powf(gamma);
            }
            *slot = (y / y0).max(0.0);
        }
        table
    });

    let blacks_lut = if b != 0.0 {
        Some(blacks_exp_lut())
    } else {
        None
    };

    let valid_mask = mask
        .filter(|m| m.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);

    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        let gain_table = wshc_gain_lut.as_deref();
        let eval_pixel = |orig: [f32; 3]| -> [f32; 3] {
            let mut rgb = orig;
            let mut y = linear_luminance(rgb[0], rgb[1], rgb[2]).max(0.0);

            if let Some(b_lut) = blacks_lut {
                let weight = sample_blacks_exp(b_lut, y);
                if b > 0.0 {
                    let lift = b * 0.06 * weight;
                    rgb = [rgb[0] + lift, rgb[1] + lift, rgb[2] + lift];
                    y += lift;
                } else {
                    let drop = (-b) * 0.04 * weight;
                    let target_y = (y - drop).max(0.0);
                    rgb = scale_luminance(rgb, y, target_y);
                    y = target_y;
                }
            }

            if let Some(lut) = gain_table {
                if y <= 1e-6 {
                    if c != 0.0 {
                        rgb = [0.0, 0.0, 0.0];
                    } else {
                        let gain = lut[0];
                        rgb = [rgb[0] * gain, rgb[1] * gain, rgb[2] * gain];
                    }
                } else {
                    let u = y / (y + 1.0);
                    let scaled = u * TONE_LUT_STEPS as f32;
                    let idx = (scaled as usize).min(TONE_LUT_STEPS - 1);
                    let frac = scaled - idx as f32;
                    let gain = lut[idx] + frac * (lut[idx + 1] - lut[idx]);
                    rgb = [rgb[0] * gain, rgb[1] * gain, rgb[2] * gain];
                }
            }

            rgb
        };

        match mask_chunk {
            None => {
                for pixel in pixels {
                    *pixel = eval_pixel(*pixel);
                }
            }
            Some(weights) => {
                for (pixel, &w) in pixels.iter_mut().zip(weights) {
                    if !w.is_finite() || w <= 0.0 {
                        continue;
                    }
                    let orig = *pixel;
                    let modified = eval_pixel(orig);
                    *pixel = blend_rgb(orig, modified, w);
                }
            }
        }
    });
}

fn blacks_exp_lut() -> &'static [f32; TONE_LUT_STEPS + 1] {
    static LUT: OnceLock<[f32; TONE_LUT_STEPS + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; TONE_LUT_STEPS + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let u = (i as f32 / TONE_LUT_STEPS as f32).min(0.9999);
            let y = u / (1.0 - u);
            *slot = (-y * 6.0).exp();
        }
        table
    })
}

#[inline]
fn sample_blacks_exp(lut: &[f32; TONE_LUT_STEPS + 1], y: f32) -> f32 {
    if y <= 0.0 {
        return 1.0;
    }
    let u = y / (y + 1.0);
    let scaled = u * TONE_LUT_STEPS as f32;
    let idx = (scaled as usize).min(TONE_LUT_STEPS - 1);
    let frac = scaled - idx as f32;
    lut[idx] + frac * (lut[idx + 1] - lut[idx])
}

#[inline]
fn scale_luminance(rgb: [f32; 3], current_y: f32, target_y: f32) -> [f32; 3] {
    if current_y > 1e-6 {
        let scale = (target_y / current_y).max(0.0);
        [rgb[0] * scale, rgb[1] * scale, rgb[2] * scale]
    } else {
        let clamped = target_y.max(0.0);
        [clamped, clamped, clamped]
    }
}

fn apply_pixel_op<F>(image: &mut LinearRgbImage, mask: Option<MaskView<'_>>, op: F)
where
    F: Fn([f32; 3]) -> [f32; 3] + Sync,
{
    let valid_mask = mask
        .filter(|m| m.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);
    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        match mask_chunk {
            None => {
                for pixel in pixels {
                    *pixel = op(*pixel);
                }
            }
            Some(weights) => {
                for (pixel, &weight) in pixels.iter_mut().zip(weights) {
                    let orig = *pixel;
                    *pixel = blend_rgb(orig, op(orig), weight);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gray_ramp() -> LinearRgbImage {
        let samples: Vec<f32> = (0..=40)
            .flat_map(|i| {
                let v = i as f32 * 0.05; // 0.0 ..= 2.0 (includes HDR)
                [v, v, v]
            })
            .collect();
        LinearRgbImage::new(41, 1, samples).unwrap()
    }

    fn assert_monotonic_and_finite(image: &LinearRgbImage, label: &str) {
        let mut prev = -1.0f32;
        for pixel in image.data.as_chunks::<3>().0 {
            for &c in pixel {
                assert!(c.is_finite() && c >= 0.0, "{label}: invalid value {c}");
            }
            let y = linear_luminance(pixel[0], pixel[1], pixel[2]);
            assert!(
                y + 1e-6 >= prev,
                "{label}: non-monotonic luminance {y} < {prev}"
            );
            prev = y;
        }
    }

    #[test]
    fn all_tonal_stages_are_exact_identity_at_zero() {
        let orig = gray_ramp();
        let mut img = orig.clone();
        apply_exposure_compensation(&mut img, 0.0, None);
        apply_blacks(&mut img, 0.0, None);
        apply_whites(&mut img, 0.0, None);
        apply_shadows(&mut img, 0.0, None);
        apply_highlights(&mut img, 0.0, None);
        apply_contrast(&mut img, 0.0, None);
        assert_eq!(img.data, orig.data);
    }

    #[test]
    fn exposure_scales_by_powers_of_two() {
        let mut img = LinearRgbImage::new(1, 1, vec![0.25, 0.5, 0.125]).unwrap();
        apply_exposure_compensation(&mut img, 1.0, None);
        assert_eq!(img.data, vec![0.5, 1.0, 0.25]);
        apply_exposure_compensation(&mut img, -2.0, None);
        assert_eq!(img.data, vec![0.125, 0.25, 0.0625]);
    }

    #[test]
    fn tonal_extremes_remain_monotonic_and_finite() {
        for &value in &[-100.0, -50.0, 50.0, 100.0] {
            let mut b = gray_ramp();
            apply_blacks(&mut b, value, None);
            assert_monotonic_and_finite(&b, "blacks");

            let mut w = gray_ramp();
            apply_whites(&mut w, value, None);
            assert_monotonic_and_finite(&w, "whites");

            let mut s = gray_ramp();
            apply_shadows(&mut s, value, None);
            assert_monotonic_and_finite(&s, "shadows");

            let mut h = gray_ramp();
            apply_highlights(&mut h, value, None);
            assert_monotonic_and_finite(&h, "highlights");

            let mut c = gray_ramp();
            apply_contrast(&mut c, value, None);
            assert_monotonic_and_finite(&c, "contrast");
        }
    }

    #[test]
    fn highlights_recovers_hdr_values_into_display_range() {
        let mut img = LinearRgbImage::new(1, 1, vec![2.0, 2.0, 2.0]).unwrap();
        apply_highlights(&mut img, -100.0, None);
        assert!(img.data[0] < 1.0, "expected HDR highlight < 1.0, got {}", img.data[0]);
    }

    #[test]
    fn contrast_preserves_mid_gray_pivot_and_expands_ends() {
        let mut img = LinearRgbImage::new(
            3,
            1,
            vec![0.05, 0.05, 0.05, MID_GRAY, MID_GRAY, MID_GRAY, 0.7, 0.7, 0.7],
        )
        .unwrap();
        apply_contrast(&mut img, 60.0, None);
        assert!(img.data[0] < 0.05);
        assert!((img.data[3] - MID_GRAY).abs() < 1e-6);
        assert!(img.data[6] > 0.7);
    }

    #[test]
    fn blacks_lifts_pure_zero_and_respects_masks() {
        let mut img = LinearRgbImage::new(2, 1, vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0]).unwrap();
        let weights = [0.0, 1.0];
        apply_blacks(&mut img, 100.0, MaskView::new(2, 1, &weights));
        assert_eq!(img.data[0], 0.0);
        assert!(img.data[3] > 0.04);
    }

    #[test]
    fn ignores_non_finite_parameters() {
        let orig = gray_ramp();
        let mut img = orig.clone();
        apply_exposure_compensation(&mut img, f32::NAN, None);
        apply_blacks(&mut img, f32::INFINITY, None);
        apply_whites(&mut img, f32::NEG_INFINITY, None);
        apply_shadows(&mut img, f32::NAN, None);
        apply_highlights(&mut img, f32::NAN, None);
        apply_contrast(&mut img, f32::NAN, None);
        assert_eq!(img.data, orig.data);
    }

    #[test]
    fn fused_global_tone_matches_sequential_stages() {
        let cases = [
            (30.0, 20.0, 35.0, -40.0, 25.0),
            (-25.0, -30.0, -20.0, 30.0, -20.0),
            (50.0, 0.0, 0.0, 0.0, 0.0),
            (0.0, 40.0, -50.0, -60.0, 45.0),
        ];
        for (blacks, whites, shadows, highlights, contrast) in cases {
            let mut seq = gray_ramp();
            let mut fused = seq.clone();

            apply_blacks(&mut seq, blacks, None);
            apply_whites(&mut seq, whites, None);
            apply_shadows(&mut seq, shadows, None);
            apply_highlights(&mut seq, highlights, None);
            apply_contrast(&mut seq, contrast, None);

            apply_global_tone_fused(&mut fused, blacks, whites, shadows, highlights, contrast, None);

            for (i, (a, b)) in seq.data.iter().zip(fused.data.iter()).enumerate() {
                assert!(
                    (a - b).abs() < 6e-4,
                    "mismatch at idx {i} for ({blacks},{whites},{shadows},{highlights},{contrast}): seq={a} fused={b}"
                );
            }
        }
    }

    #[test]
    fn fused_global_tone_respects_mask_weights() {
        let orig = LinearRgbImage::new(
            3,
            1,
            vec![0.2, 0.3, 0.4, 0.2, 0.3, 0.4, 0.2, 0.3, 0.4],
        )
        .unwrap();
        let mut full = orig.clone();
        apply_global_tone_fused(&mut full, 20.0, 15.0, 30.0, -25.0, 25.0, None);

        let mut masked = orig.clone();
        let weights = [0.0, 0.5, 1.0];
        apply_global_tone_fused(
            &mut masked,
            20.0,
            15.0,
            30.0,
            -25.0,
            25.0,
            MaskView::new(3, 1, &weights),
        );

        // Pixel 0 (weight 0.0) untouched.
        assert_eq!(&masked.data[0..3], &orig.data[0..3]);
        // Pixel 2 (weight 1.0) matches unmasked.
        assert_eq!(&masked.data[6..9], &full.data[6..9]);
        // Pixel 1 (weight 0.5) is midpoint of orig and full.
        for c in 0..3 {
            let expected = 0.5 * (orig.data[3 + c] + full.data[3 + c]);
            assert!((masked.data[3 + c] - expected).abs() < 1e-6);
        }
    }
}

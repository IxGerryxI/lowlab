//! Tonal adjustment stages in working linear Rec.709/sRGB (`f32`).
//!
//! All stages preserve HDR headroom (`> 1.0`) until final display encoding so
//! highlight recovery and negative exposure can pull bright linear data back
//! into displayable range. Every stage is deterministic, strictly monotonic on
//! luminance, exact identity at `0.0`, and accepts an optional `MaskView`.

use std::sync::OnceLock;

use crate::core::sidecar::NormalizationState;
use crate::pipeline::color::{
    apply_color_matrix_pixel, compute_white_balance_multipliers, linear_luminance,
    resolve_color_matrix, white_balance_pixel_with_highlights, ColorMatrix,
};
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::mask::{blend_rgb, MaskView};
use crate::pipeline::parallel::{for_each_pixel_chunk_mut, linear_to_srgb_fast};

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

/// Result of an off-UI-thread Step 2 Auto Exposure & Tone analysis.
/// Maps directly onto the 6 editable `Exposure & Tone` sliders in
/// `NormalizationState`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AutoToneResult {
    pub exposure_ev: f32,
    pub contrast: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub whites: f32,
    pub blacks: f32,
}

/// Computes automatic Step 2 `Exposure & Tone` slider values (`exposure_ev`,
/// `contrast`, `highlights`, `shadows`, `whites`, `blacks`) from `post_step1`
/// by sampling the pre-exposure working-linear Rec.709/sRGB luminance
/// distribution (~32,768 strided pixels, `< 1 ms`, zero full-image copies).
///
/// Applying the active White Balance + Color Profile (and honoring Step 1d
/// Film Negative inversion) before measuring luminance makes the result
/// idempotent across repeated clicks and well-behaved on standard RAWs,
/// full-spectrum/IR images, HDR Linear DNGs, and inverted film negatives.
pub fn auto_exposure_tone_from_linear(
    post_step1: &LinearRgbImage,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    normalization: &NormalizationState,
    negative_inverted: bool,
    sensor_clip: Option<[f32; 3]>,
) -> AutoToneResult {
    let total_pixels = post_step1.width.saturating_mul(post_step1.height);
    if total_pixels == 0 {
        return AutoToneResult::default();
    }

    let effective_camera_wb = if negative_inverted {
        [1.0, 1.0, 1.0]
    } else {
        camera_wb
    };
    let wb_multipliers = compute_white_balance_multipliers(
        effective_camera_wb,
        normalization.wb_custom_mul,
        normalization.wb_temperature,
        normalization.wb_tint,
        normalization.wb_range,
    );
    let active_clip = sensor_clip.filter(|_| !negative_inverted);
    let effective_matrix = if negative_inverted {
        ColorMatrix::IDENTITY
    } else {
        resolve_color_matrix(color_matrix, normalization.color_profile)
    };

    const TARGET_SAMPLES: usize = 32_768;
    let stride = ((total_pixels as f64 / TARGET_SAMPLES as f64).sqrt().floor() as usize).max(1);
    let est_cap = (post_step1.width / stride + 1) * (post_step1.height / stride + 1);
    let mut ys = Vec::with_capacity(est_cap);
    let mut max_chs = Vec::with_capacity(est_cap);
    let mut log_sum = 0.0_f64;

    for row_idx in (0..post_step1.height).step_by(stride) {
        let row = row_idx * post_step1.width;
        for col_idx in (0..post_step1.width).step_by(stride) {
            let base = (row + col_idx) * 3;
            let raw = [
                post_step1.data[base],
                post_step1.data[base + 1],
                post_step1.data[base + 2],
            ];
            if !raw[0].is_finite() || !raw[1].is_finite() || !raw[2].is_finite() {
                continue;
            }
            let wb = white_balance_pixel_with_highlights(raw, wb_multipliers, active_clip);
            let lin = apply_color_matrix_pixel(wb, &effective_matrix);
            let y = linear_luminance(lin[0], lin[1], lin[2]).max(0.0);
            let max_c = lin[0].max(lin[1]).max(lin[2]).max(0.0);
            ys.push(y);
            max_chs.push(max_c);
            log_sum += (y.max(1e-4) as f64).ln();
        }
    }

    if ys.is_empty() {
        return AutoToneResult::default();
    }

    ys.sort_unstable_by(f32::total_cmp);
    max_chs.sort_unstable_by(f32::total_cmp);

    let p01 = sorted_percentile(&ys, 0.01);
    let p05 = sorted_percentile(&ys, 0.05);
    let p15 = sorted_percentile(&ys, 0.15);
    let p50 = sorted_percentile(&ys, 0.50);
    let p85 = sorted_percentile(&ys, 0.85);
    let p95 = sorted_percentile(&ys, 0.95);
    let p99 = sorted_percentile(&ys, 0.99);
    let p98_max = sorted_percentile(&max_chs, 0.98);
    let y_log_mean = (log_sum / ys.len() as f64).exp() as f32;

    // Pure-black / lens-cap guard.
    if p99 <= 1e-5 {
        return AutoToneResult::default();
    }

    // 1. Exposure EV: anchor photographic midtone key gently toward 18% gray
    // while keeping intentionally dark/bright scenes natural and protecting
    // recoverable highlight headroom.
    let y_key = (y_log_mean.max(1e-4).powf(0.6) * p50.max(1e-4).powf(0.4)).max(1e-4);
    let mut ev = (0.78 * (MID_GRAY / y_key).log2()).clamp(-2.5, 2.5);

    if p98_max > 1e-4 && ev > 0.0 {
        let cap_target = if p50 * 2.0_f32.powf(ev) < 0.08 {
            1.80
        } else {
            1.35
        };
        let max_safe_ev = (cap_target / p98_max).log2();
        if max_safe_ev < ev {
            ev = max_safe_ev.max(-2.5);
        }
    }
    let exposure_ev = ((ev * 20.0).round() / 20.0).clamp(-2.5, 2.5);

    // Uniform / flat-field guard: adjust exposure only, leave tonal shaping neutral.
    if (p99 - p01) < 1e-4 {
        return AutoToneResult {
            exposure_ev,
            ..AutoToneResult::default()
        };
    }

    let exp_gain = 2.0_f32.powf(exposure_ev);
    let e01 = p01 * exp_gain;
    let e05 = p05 * exp_gain;
    let e15 = p15 * exp_gain;
    let e85 = p85 * exp_gain;
    let e95 = p95 * exp_gain;
    let e99 = p99 * exp_gain;
    let e98_max = p98_max * exp_gain;

    // 2. Highlights & Shadows solved directly against LowLab's exact formulas.
    let y_hi = e99.max(e98_max * 0.92);
    let highlights_raw = if y_hi > 0.92 {
        let v = y_hi / (y_hi + 0.35);
        let denom = (1.6 * v * v).max(1e-4);
        (((0.92 / y_hi).log2() / denom) * 100.0).clamp(-85.0, 0.0)
    } else if e95 < 0.45 && e99 < 0.65 && e99 > 0.05 {
        let target = 0.72_f32.min(e99 * 1.35);
        let v = e99 / (e99 + 0.35);
        let denom = (1.6 * v * v).max(1e-4);
        (((target / e99).log2() / denom) * 65.0).clamp(0.0, 25.0)
    } else {
        0.0
    };
    let highlights = highlights_raw.round().clamp(-85.0, 25.0);

    let shadows_raw = if e15 < 0.032 && e15 > 1e-4 {
        let u = 1.0 / (1.0 + e15 * 4.0);
        let denom = (1.4 * u * u).max(1e-4);
        (((0.035 / e15).log2() / denom) * 65.0).clamp(0.0, 75.0)
    } else if e15 > 0.075 && e05 > 0.030 {
        let u = 1.0 / (1.0 + e15 * 4.0);
        let denom = (1.4 * u * u).max(1e-4);
        (((0.055 / e15).log2() / denom) * 55.0).clamp(-25.0, 0.0)
    } else {
        0.0
    };
    let shadows = shadows_raw.round().clamp(-25.0, 75.0);

    // 3. Endpoint anchoring (Whites & Blacks) evaluated after Exposure + Shadows + Highlights.
    let eval_sh = |y: f32| eval_highlights_y(eval_shadows_y(y, shadows), highlights);
    let t01 = eval_sh(e01);
    let t05 = eval_sh(e05);
    let t99 = eval_sh(e99);

    let whites_raw = if t99 > 1e-4 {
        let target_w = 0.90;
        let t = t99 / (t99 + 0.5);
        let denom = (t * t).max(1e-4);
        let solved = ((target_w / t99).log2() / denom) * 70.0;
        if solved > 0.0 && e98_max >= 0.98 {
            // Avoid pushing already-saturated highlights harder into clip.
            0.0
        } else {
            solved.clamp(-50.0, 60.0)
        }
    } else {
        0.0
    };
    let whites = whites_raw.round().clamp(-50.0, 60.0);

    let blacks_raw = if t01 > 0.014 {
        let weight = (-t01 * 6.0).exp().max(0.05);
        let drop_needed = (t01 - 0.008).max(0.0);
        (-((drop_needed / (0.04 * weight)) * 75.0)).clamp(-50.0, 0.0)
    } else if t01 < 0.002 && t05 < 0.008 {
        let weight = (-t01 * 6.0).exp().max(0.05);
        let lift_needed = (0.004 - t01).max(0.0);
        ((lift_needed / (0.06 * weight)) * 70.0).clamp(0.0, 35.0)
    } else {
        0.0
    };
    let blacks = blacks_raw.round().clamp(-50.0, 35.0);

    // 4. Contrast from perceptual sRGB mid-spread after Blacks -> Whites -> Shadows -> Highlights.
    let eval_pre_contrast = |y: f32| {
        let y = eval_blacks_y(y, blacks);
        let y = eval_whites_y(y, whites);
        let y = eval_shadows_y(y, shadows);
        eval_highlights_y(y, highlights)
    };
    let l15 = linear_to_srgb_fast(eval_pre_contrast(e15).clamp(0.0, 1.0));
    let l85 = linear_to_srgb_fast(eval_pre_contrast(e85).clamp(0.0, 1.0));
    let spread = (l85 - l15).max(0.0);
    let contrast_raw = if spread < 0.48 {
        ((0.48 - spread) * 140.0).clamp(0.0, 35.0)
    } else if spread > 0.64 {
        ((0.64 - spread) * 100.0).clamp(-20.0, 0.0)
    } else {
        0.0
    };
    let contrast = contrast_raw.round().clamp(-20.0, 35.0);

    AutoToneResult {
        exposure_ev,
        contrast,
        highlights,
        shadows,
        whites,
        blacks,
    }
}

#[inline]
fn sorted_percentile(sorted: &[f32], q: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f32 * q.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[inline]
fn eval_blacks_y(y: f32, blacks: f32) -> f32 {
    let b = blacks.clamp(-100.0, 100.0) / 100.0;
    if b == 0.0 {
        return y.max(0.0);
    }
    let y = y.max(0.0);
    let weight = (-y * 6.0).exp();
    if b > 0.0 {
        y + b * 0.06 * weight
    } else {
        (y - (-b) * 0.04 * weight).max(0.0)
    }
}

#[inline]
fn eval_whites_y(y: f32, whites: f32) -> f32 {
    let w = whites.clamp(-100.0, 100.0) / 100.0;
    if w == 0.0 {
        return y.max(0.0);
    }
    let y = y.max(0.0);
    let t = y / (y + 0.5);
    y * 2.0_f32.powf(w * t * t)
}

#[inline]
fn eval_shadows_y(y: f32, shadows: f32) -> f32 {
    let s = shadows.clamp(-100.0, 100.0) / 100.0;
    if s == 0.0 {
        return y.max(0.0);
    }
    let y = y.max(0.0);
    let u = 1.0 / (1.0 + y * 4.0);
    y * 2.0_f32.powf(s * 1.4 * u * u)
}

#[inline]
fn eval_highlights_y(y: f32, highlights: f32) -> f32 {
    let h = highlights.clamp(-100.0, 100.0) / 100.0;
    if h == 0.0 {
        return y.max(0.0);
    }
    let y = y.max(0.0);
    let v = y / (y + 0.35);
    y * 2.0_f32.powf(h * 1.6 * v * v)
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

    fn make_gradient_image(width: usize, height: usize, f: impl Fn(f32) -> [f32; 3]) -> LinearRgbImage {
        let total = width * height;
        let mut data = Vec::with_capacity(total * 3);
        for i in 0..total {
            let t = i as f32 / (total.saturating_sub(1).max(1)) as f32;
            data.extend_from_slice(&f(t));
        }
        LinearRgbImage::new(width, height, data).unwrap()
    }

    #[test]
    fn auto_tone_lifts_underexposed_recovers_hdr_and_shapes_flat_and_backlit_frames() {
        let neutral = NormalizationState::default();

        // 1. Underexposed scene (dark midtones around 0.03) -> positive EV.
        let dark = make_gradient_image(64, 64, |t| {
            let v = 0.002 + 0.09 * t * t;
            [v, v, v]
        });
        let dark_res = auto_exposure_tone_from_linear(
            &dark,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &neutral,
            false,
            Some([1.0; 3]),
        );
        assert!(dark_res.exposure_ev > 1.0, "expected positive EV, got {dark_res:?}");

        // 2. Overexposed / HDR Linear DNG (values up to 3.0) -> negative EV and/or highlights.
        let hdr = make_gradient_image(64, 64, |t| {
            let v = 0.15 + 2.85 * t * t;
            [v, v, v]
        });
        let hdr_res = auto_exposure_tone_from_linear(
            &hdr,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &neutral,
            false,
            None,
        );
        assert!(
            hdr_res.exposure_ev < 0.0 || hdr_res.highlights < -20.0,
            "expected HDR highlight recovery, got {hdr_res:?}"
        );

        // 3. Backlit high-DR scene (half deep shadows 0.008, half bright sky 1.5).
        let backlit = make_gradient_image(64, 64, |t| {
            let v = if t < 0.5 { 0.008 + 0.02 * t } else { 0.5 + 1.1 * (t - 0.5) * 2.0 };
            [v, v, v]
        });
        let backlit_res = auto_exposure_tone_from_linear(
            &backlit,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &neutral,
            false,
            None,
        );
        assert!(
            backlit_res.highlights < 0.0 && backlit_res.shadows > 0.0,
            "expected highlight recovery + shadow lift on backlit frame, got {backlit_res:?}"
        );

        // 4. Flat/hazy low-contrast scene (compressed in 0.12..0.28) -> +contrast, -blacks, +whites.
        let flat = make_gradient_image(64, 64, |t| {
            let v = 0.12 + 0.16 * t;
            [v, v, v]
        });
        let flat_res = auto_exposure_tone_from_linear(
            &flat,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &neutral,
            false,
            Some([1.0; 3]),
        );
        assert!(flat_res.contrast > 0.0, "expected +contrast on flat scene, got {flat_res:?}");
        assert!(flat_res.blacks < 0.0, "expected -blacks on milky floor, got {flat_res:?}");
        assert!(flat_res.whites > 0.0, "expected +whites on flat ceiling, got {flat_res:?}");

        // 5. Idempotence: existing Exposure/Tone sliders in NormalizationState do NOT shift the result.
        let already_tuned = NormalizationState {
            exposure_ev: dark_res.exposure_ev,
            contrast: dark_res.contrast,
            highlights: dark_res.highlights,
            shadows: dark_res.shadows,
            whites: dark_res.whites,
            blacks: dark_res.blacks,
            ..NormalizationState::default()
        };
        let repeated = auto_exposure_tone_from_linear(
            &dark,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &already_tuned,
            false,
            Some([1.0; 3]),
        );
        assert_eq!(repeated, dark_res);

        // 6. Degenerate all-black and uniform frames stay finite and bounded.
        let black = LinearRgbImage::new(8, 8, vec![0.0; 8 * 8 * 3]).unwrap();
        assert_eq!(
            auto_exposure_tone_from_linear(
                &black,
                [1.0; 3],
                &ColorMatrix::IDENTITY,
                &neutral,
                false,
                Some([1.0; 3]),
            ),
            AutoToneResult::default()
        );
        let uniform = LinearRgbImage::new(8, 8, vec![0.05; 8 * 8 * 3]).unwrap();
        let uni_res = auto_exposure_tone_from_linear(
            &uniform,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &neutral,
            false,
            Some([1.0; 3]),
        );
        assert!(uni_res.exposure_ev > 0.0);
        assert_eq!(uni_res.contrast, 0.0);
        assert_eq!(uni_res.highlights, 0.0);
        assert_eq!(uni_res.shadows, 0.0);
    }
}

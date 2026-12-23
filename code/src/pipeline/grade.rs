//! Step 3 Color Grading stages in working linear Rec.709/sRGB (`f32`):
//! Channel Mixer (with Full-Spectrum R↔B swap), 8-band HSL / Color Mixer, and
//! 3-way Split Toning (Shadows / Midtones / Highlights + Balance).
//!
//! All stages are deterministic, exact no-ops at neutral, preserve HDR values
//! above `1.0`, and accept an optional `MaskView`.

use std::f32::consts::PI;

use crate::core::sidecar::{ChannelMixerState, HslState, SplitToningState, ToneTint};
use crate::pipeline::color::linear_luminance;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::mask::{blend_rgb, MaskView};
use crate::pipeline::parallel::{
    for_each_pixel_chunk_mut, gamma22_to_linear_fast, linear_to_gamma22_fast,
};

/// Hue anchor angles (degrees) for the 8 HSL color bands:
/// Red, Orange, Yellow, Green, Aqua, Blue, Purple, Magenta.
const HSL_ANCHORS: [f32; 8] = [0.0, 30.0, 60.0, 120.0, 180.0, 240.0, 280.0, 320.0];

/// Step 3a — Additive 3×3 Channel Mixer in working linear Rec.709/sRGB.
/// Runs before HSL/Split Toning/Curves so full-spectrum `R ↔ B Swap` produces
/// natural downstream hue/color controls.
pub fn apply_channel_mixer(
    image: &mut LinearRgbImage,
    mixer: &ChannelMixerState,
    mask: Option<MaskView<'_>>,
) {
    if mixer.is_neutral() {
        return;
    }
    let m = mixer.to_matrix();
    let valid_mask = mask
        .filter(|mk| mk.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);
    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        match mask_chunk {
            None => {
                for pixel in pixels {
                    let [r, g, b] = *pixel;
                    pixel[0] = (m[0][0] * r + m[0][1] * g + m[0][2] * b).max(0.0);
                    pixel[1] = (m[1][0] * r + m[1][1] * g + m[1][2] * b).max(0.0);
                    pixel[2] = (m[2][0] * r + m[2][1] * g + m[2][2] * b).max(0.0);
                }
            }
            Some(weights) => {
                for (pixel, &weight) in pixels.iter_mut().zip(weights) {
                    let orig = *pixel;
                    let [r, g, b] = orig;
                    let modified = [
                        (m[0][0] * r + m[0][1] * g + m[0][2] * b).max(0.0),
                        (m[1][0] * r + m[1][1] * g + m[1][2] * b).max(0.0),
                        (m[2][0] * r + m[2][1] * g + m[2][2] * b).max(0.0),
                    ];
                    *pixel = blend_rgb(orig, modified, weight);
                }
            }
        }
    });
}

/// Step 3b — 8-band selective HSL / Color Mixer in working linear Rec.709/sRGB.
/// Uses smooth raised-cosine overlapping hue weights so adjacent bands blend
/// seamlessly with zero posterization or neutral-gray drift.
///
/// When `luminance_only` is true (Monochrome `B&W Mix`), band `hue` and
/// `saturation` offsets are skipped non-destructively so only `luminance`
/// shapes B&W tonal separation.
pub fn apply_hsl(
    image: &mut LinearRgbImage,
    hsl: &HslState,
    luminance_only: bool,
    mask: Option<MaskView<'_>>,
) {
    if hsl.is_neutral() {
        return;
    }
    let bands = hsl.bands();
    if luminance_only && bands.iter().all(|b| b.luminance == 0.0) {
        return;
    }
    let valid_mask = mask
        .filter(|mk| mk.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);
    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        match mask_chunk {
            None => {
                for pixel in pixels {
                    *pixel = hsl_pixel(*pixel, &bands, luminance_only);
                }
            }
            Some(weights) => {
                for (pixel, &weight) in pixels.iter_mut().zip(weights) {
                    let orig = *pixel;
                    *pixel = blend_rgb(orig, hsl_pixel(orig, &bands, luminance_only), weight);
                }
            }
        }
    });
}

#[inline]
fn hsl_pixel(
    rgb: [f32; 3],
    bands: &[crate::core::sidecar::HslBand; 8],
    luminance_only: bool,
) -> [f32; 3] {
    let r = rgb[0].max(0.0);
    let g = rgb[1].max(0.0);
    let b = rgb[2].max(0.0);
    let peak = r.max(g).max(b).max(1.0);
    let inv_peak = 1.0 / peak;

    // Convert normalized linear channels to perceptual space via L1/L2-cached
    // gamma 2.2 LUTs while preserving HDR headroom via `peak`.
    let pr = linear_to_gamma22_fast(r * inv_peak);
    let pg = linear_to_gamma22_fast(g * inv_peak);
    let pb = linear_to_gamma22_fast(b * inv_peak);

    let (h, s, l) = rgb_to_hsl(pr, pg, pb);
    if s < 1e-4 {
        return rgb;
    }

    let (idx0, idx1, w0, w1) = hue_band_weights(h);
    let b0 = bands[idx0];
    let b1 = bands[idx1];

    let dh = if luminance_only {
        0.0
    } else {
        w0 * b0.hue + w1 * b1.hue
    };
    let ds = if luminance_only {
        0.0
    } else {
        w0 * b0.saturation + w1 * b1.saturation
    };
    let dl = w0 * b0.luminance + w1 * b1.luminance;
    if dh == 0.0 && ds == 0.0 && dl == 0.0 {
        return rgb;
    }

    // Smoothly fade effect at very low chroma so near-neutral grays stay clean.
    let chroma_gate = smoothstep(0.0, 0.08, s);

    let new_h = (h + (dh / 100.0) * 30.0 * chroma_gate).rem_euclid(360.0);
    let sat_scale = (1.0 + (ds / 100.0) * chroma_gate).clamp(0.0, 2.0);
    let new_s = (s * sat_scale).clamp(0.0, 1.0);
    // Exposure-like smooth luminance lift/drop gated by chroma.
    let luma_delta = (dl / 100.0) * 0.35 * chroma_gate;
    let new_l = if luma_delta >= 0.0 {
        (l + luma_delta * (1.0 - l) * l.sqrt()).clamp(0.0, 1.0)
    } else {
        (l * (1.0 + luma_delta)).clamp(0.0, 1.0)
    };

    let (out_pr, out_pg, out_pb) = hsl_to_rgb(new_h, new_s, new_l);
    [
        (gamma22_to_linear_fast(out_pr.max(0.0)) * peak).max(0.0),
        (gamma22_to_linear_fast(out_pg.max(0.0)) * peak).max(0.0),
        (gamma22_to_linear_fast(out_pb.max(0.0)) * peak).max(0.0),
    ]
}

/// Returns `(idx0, idx1, w0, w1)` with `w0 + w1 == 1.0` using a raised-cosine
/// transition between the two bracketing anchor angles on the 360° hue circle.
#[inline]
fn hue_band_weights(hue_deg: f32) -> (usize, usize, f32, f32) {
    let h = hue_deg.rem_euclid(360.0);
    for (i, &a0) in HSL_ANCHORS.iter().enumerate() {
        let next = (i + 1) % HSL_ANCHORS.len();
        let a1 = if next == 0 { 360.0 } else { HSL_ANCHORS[next] };
        if h >= a0 && h <= a1 {
            let t = ((h - a0) / (a1 - a0)).clamp(0.0, 1.0);
            let w1 = 0.5 - 0.5 * (PI * t).cos();
            return (i, next, 1.0 - w1, w1);
        }
    }
    (0, 1, 1.0, 0.0)
}

/// Step 3d — 3-way Split Toning / Color Grading (Shadows, Midtones, Highlights
/// + Balance) in working linear Rec.709/sRGB.
///
/// Applies zero-luminance-shift chroma tints weighted smoothly across tonal
/// zones so blacks remain clean and overall exposure is preserved.
pub fn apply_split_toning(
    image: &mut LinearRgbImage,
    toning: &SplitToningState,
    mask: Option<MaskView<'_>>,
) {
    if toning.is_neutral() {
        return;
    }

    let s_vec = tint_chroma_vector(toning.shadows);
    let m_vec = tint_chroma_vector(toning.midtones);
    let h_vec = tint_chroma_vector(toning.highlights);
    if s_vec == [0.0; 3] && m_vec == [0.0; 3] && h_vec == [0.0; 3] {
        return;
    }

    let pivot = (0.5 + (toning.balance.clamp(-100.0, 100.0) / 100.0) * 0.25).clamp(0.2, 0.8);
    let valid_mask = mask
        .filter(|mk| mk.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);
    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        match mask_chunk {
            None => {
                for pixel in pixels {
                    *pixel = split_tone_pixel(*pixel, s_vec, m_vec, h_vec, pivot);
                }
            }
            Some(weights) => {
                for (pixel, &weight) in pixels.iter_mut().zip(weights) {
                    let orig = *pixel;
                    let modified = split_tone_pixel(orig, s_vec, m_vec, h_vec, pivot);
                    *pixel = blend_rgb(orig, modified, weight);
                }
            }
        }
    });
}

/// Converts a polar `(hue, saturation)` tint into a zero-Rec.709-luminance
/// linear chroma vector.
fn tint_chroma_vector(tint: ToneTint) -> [f32; 3] {
    if !tint.saturation.is_finite() || tint.saturation <= 0.0 {
        return [0.0; 3];
    }
    let strength = (tint.saturation.clamp(0.0, 100.0) / 100.0) * 0.42;
    let (r, g, b) = hsl_to_rgb(tint.hue.rem_euclid(360.0), 1.0, 0.5);
    let lr = r.powf(2.2);
    let lg = g.powf(2.2);
    let lb = b.powf(2.2);
    let y = linear_luminance(lr, lg, lb);
    [(lr - y) * strength, (lg - y) * strength, (lb - y) * strength]
}

#[inline]
fn split_tone_pixel(
    rgb: [f32; 3],
    s_vec: [f32; 3],
    m_vec: [f32; 3],
    h_vec: [f32; 3],
    pivot: f32,
) -> [f32; 3] {
    let y_lin = linear_luminance(rgb[0].max(0.0), rgb[1].max(0.0), rgb[2].max(0.0));
    if y_lin <= 1e-6 {
        return rgb;
    }
    let l_p = linear_to_gamma22_fast(y_lin.clamp(0.0, 1.0));

    let black_rolloff = smoothstep(0.0, 0.05, l_p);
    let white_rolloff = 1.0 - smoothstep(0.95, 1.0, l_p);
    let w_shadow = (1.0 - smoothstep(0.0, pivot, l_p)) * black_rolloff;
    let w_highlight = smoothstep(pivot, 1.0, l_p) * white_rolloff;
    let w_midtone = (4.0 * l_p * (1.0 - l_p)).clamp(0.0, 1.0);

    // Scale chroma shift proportionally to local luminance (capped at 1.0 for
    // HDR highlights) so shadows and highlights receive balanced visual tint.
    let amp = y_lin.clamp(0.015, 1.0);
    let dr = (w_shadow * s_vec[0] + w_midtone * m_vec[0] + w_highlight * h_vec[0]) * amp;
    let dg = (w_shadow * s_vec[1] + w_midtone * m_vec[1] + w_highlight * h_vec[1]) * amp;
    let db = (w_shadow * s_vec[2] + w_midtone * m_vec[2] + w_highlight * h_vec[2]) * amp;

    [
        (rgb[0] + dr).max(0.0),
        (rgb[1] + dg).max(0.0),
        (rgb[2] + db).max(0.0),
    ]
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
fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let l = 0.5 * (max_c + min_c);
    let d = max_c - min_c;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max_c - min_c).max(1e-6)
    } else {
        d / (max_c + min_c).max(1e-6)
    };
    let h = if (max_c - r).abs() <= 1e-6 {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if (max_c - g).abs() <= 1e-6 {
        60.0 * (((b - r) / d) + 2.0)
    } else {
        60.0 * (((r - g) / d) + 4.0)
    };
    (h.rem_euclid(360.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

#[inline]
pub(crate) fn hsl_to_rgb(h_deg: f32, s: f32, l: f32) -> (f32, f32, f32) {
    if s <= 1e-6 {
        return (l, l, l);
    }
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let h_prime = h_deg.rem_euclid(360.0) / 60.0;
    let x = c * (1.0 - (h_prime.rem_euclid(2.0) - 1.0).abs());
    let (r1, g1, b1) = if h_prime < 1.0 {
        (c, x, 0.0)
    } else if h_prime < 2.0 {
        (x, c, 0.0)
    } else if h_prime < 3.0 {
        (0.0, c, x)
    } else if h_prime < 4.0 {
        (0.0, x, c)
    } else if h_prime < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let m = l - 0.5 * c;
    (r1 + m, g1 + m, b1 + m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::sidecar::HslBand;

    #[test]
    fn channel_mixer_rb_swap_swaps_red_and_blue_exactly() {
        let mut img = LinearRgbImage::new(2, 1, vec![0.8, 0.3, 0.1, 0.2, 0.5, 0.9]).unwrap();
        apply_channel_mixer(&mut img, &ChannelMixerState::rb_swap(), None);
        assert!((img.data[0] - 0.1).abs() < 1e-6);
        assert!((img.data[1] - 0.3).abs() < 1e-6);
        assert!((img.data[2] - 0.8).abs() < 1e-6);
        assert!((img.data[3] - 0.9).abs() < 1e-6);
        assert!((img.data[4] - 0.5).abs() < 1e-6);
        assert!((img.data[5] - 0.2).abs() < 1e-6);
    }

    #[test]
    fn hsl_red_band_targets_red_without_shifting_gray_or_blue() {
        // Pixel 0: pure red; Pixel 1: neutral gray; Pixel 2: pure blue.
        let mut img = LinearRgbImage::new(
            3,
            1,
            vec![0.7, 0.05, 0.05, 0.4, 0.4, 0.4, 0.05, 0.05, 0.7],
        )
        .unwrap();
        let hsl = HslState {
            red: HslBand {
                hue: 0.0,
                saturation: -100.0,
                luminance: 0.0,
            },
            ..HslState::default()
        };
        apply_hsl(&mut img, &hsl, false, None);

        // Red pixel desaturated cleanly.
        assert!((img.data[0] - img.data[1]).abs() < 1e-3);
        // Gray pixel completely untouched.
        assert!((img.data[3] - 0.4).abs() < 1e-5);
        assert!((img.data[4] - 0.4).abs() < 1e-5);
        // Blue pixel completely untouched.
        assert!((img.data[8] - 0.7).abs() < 1e-4);
        assert!(img.data[8] > img.data[6] * 5.0);
    }

    #[test]
    fn split_toning_tints_shadows_and_highlights_independently_and_preserves_black() {
        // Pixel 0: pure black; Pixel 1: dark gray shadow; Pixel 2: bright highlight.
        let mut img =
            LinearRgbImage::new(3, 1, vec![0.0, 0.0, 0.0, 0.04, 0.04, 0.04, 0.65, 0.65, 0.65])
                .unwrap();
        let toning = SplitToningState {
            shadows: ToneTint {
                hue: 220.0, // blue
                saturation: 60.0,
            },
            midtones: ToneTint::default(),
            highlights: ToneTint {
                hue: 40.0, // warm amber
                saturation: 60.0,
            },
            balance: 0.0,
        };
        apply_split_toning(&mut img, &toning, None);

        // Pure black stays pure black.
        assert_eq!(&img.data[0..3], &[0.0, 0.0, 0.0]);
        // Shadow shifted cooler (B > R).
        assert!(img.data[5] > img.data[3]);
        // Highlight shifted warmer (R > B).
        assert!(img.data[6] > img.data[8]);
    }

    #[test]
    fn grade_stages_respect_mask_weights_and_neutral_is_noop() {
        let src = vec![0.6, 0.2, 0.1, 0.6, 0.2, 0.1];
        let weights = [0.0, 1.0];
        let mask = MaskView::new(2, 1, &weights);

        let mut img = LinearRgbImage::new(2, 1, src.clone()).unwrap();
        apply_channel_mixer(&mut img, &ChannelMixerState::rb_swap(), mask);
        assert_eq!(&img.data[0..3], &src[0..3]);
        assert!((img.data[3] - 0.1).abs() < 1e-6);

        let mut neutral = LinearRgbImage::new(2, 1, src.clone()).unwrap();
        apply_channel_mixer(&mut neutral, &ChannelMixerState::default(), None);
        apply_hsl(&mut neutral, &HslState::default(), false, None);
        apply_split_toning(&mut neutral, &SplitToningState::default(), None);
        assert_eq!(neutral.data, src);
    }

    #[test]
    fn hsl_luminance_only_mode_ignores_hue_and_saturation_for_bw_mix() {
        let orig = vec![0.05, 0.05, 0.70]; // pure blue
        let hsl = HslState {
            blue: HslBand {
                hue: 90.0,
                saturation: -100.0,
                luminance: 0.0,
            },
            ..HslState::default()
        };
        let mut ignored = LinearRgbImage::new(1, 1, orig.clone()).unwrap();
        apply_hsl(&mut ignored, &hsl, true, None);
        assert_eq!(ignored.data, orig);

        let hsl_luma = HslState {
            blue: HslBand {
                hue: 90.0,
                saturation: -100.0,
                luminance: -60.0,
            },
            ..HslState::default()
        };
        let mut darkened = LinearRgbImage::new(1, 1, orig.clone()).unwrap();
        apply_hsl(&mut darkened, &hsl_luma, true, None);
        assert!(darkened.data[2] < orig[2]);
        // Hue remained blue (B >> R).
        assert!(darkened.data[2] > darkened.data[0] * 3.0);
    }
}

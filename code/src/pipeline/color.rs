//! Explicit color-space and color-shaping stages in linear `f32` RGB.
//!
//! Color-space transitions:
//! - `apply_white_balance`: camera-linear RGB -> white-balanced camera-linear RGB
//!   (channel-level multipliers; full-spectrum friendly).
//! - `apply_color_matrix`: white-balanced camera-linear RGB -> working linear Rec.709/sRGB
//!   (swappable 3x3 matrix; defaults to LibRaw `rgb_cam` or identity fallback).
//! - `apply_vibrance`, `apply_saturation`: working linear Rec.709/sRGB -> working linear Rec.709/sRGB.

use crate::core::sidecar::{ColorProfile, WbRange, WB_MUL_MAX, WB_MUL_MIN};
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::mask::{blend_rgb, MaskView};
use crate::pipeline::parallel::for_each_pixel_chunk_mut;

/// Rec.709 / sRGB linear luminance coefficients.
const LUMA_R: f32 = 0.2126;
const LUMA_G: f32 = 0.7152;
const LUMA_B: f32 = 0.0722;

#[inline]
pub(crate) fn linear_luminance(r: f32, g: f32, b: f32) -> f32 {
    LUMA_R * r + LUMA_G * g + LUMA_B * b
}

/// Swappable 3x3 camera->working linear color matrix (row-major).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorMatrix(pub [[f32; 3]; 3]);

impl ColorMatrix {
    pub const IDENTITY: Self = Self([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);

    /// Extracts the 3x3 camera->linear-sRGB matrix from LibRaw's `color.rgb_cam`.
    /// Falls back to `ColorMatrix::IDENTITY` when LibRaw has no valid matrix
    /// (e.g., cameras absent from LibRaw 0.21.3 tables or degenerate inputs).
    pub fn from_libraw_rgb_cam(rgb_cam: [[f32; 4]; 3]) -> Self {
        let rows = [
            [rgb_cam[0][0], rgb_cam[0][1], rgb_cam[0][2]],
            [rgb_cam[1][0], rgb_cam[1][1], rgb_cam[1][2]],
            [rgb_cam[2][0], rgb_cam[2][1], rgb_cam[2][2]],
        ];

        let all_finite = rows.iter().flatten().all(|v| v.is_finite());
        if !all_finite {
            return Self::IDENTITY;
        }

        let valid_rows = rows.iter().all(|row| {
            let sum = row[0] + row[1] + row[2];
            sum > 0.1 && sum < 10.0
        });
        if !valid_rows {
            return Self::IDENTITY;
        }

        let det = rows[0][0] * (rows[1][1] * rows[2][2] - rows[1][2] * rows[2][1])
            - rows[0][1] * (rows[1][0] * rows[2][2] - rows[1][2] * rows[2][0])
            + rows[0][2] * (rows[1][0] * rows[2][1] - rows[1][1] * rows[2][0]);
        if det.abs() < 1e-4 {
            return Self::IDENTITY;
        }

        Self(rows)
    }
}

/// Normalizes raw as-shot WB multipliers (LibRaw `cam_mul`, RGB) for
/// headroom-preserving application: the largest channel becomes 1.0, so no
/// channel is amplified past the recorded highlight range.
///
/// Degenerate input (zero/negative/non-finite components, which cameras
/// without recorded WB report) falls back to neutral multipliers.
pub fn normalize_white_balance_multipliers(cam_mul: [f32; 3]) -> [f32; 3] {
    let all_valid = cam_mul.iter().copied().all(|v| v.is_finite() && v > 0.0);
    if !all_valid {
        return [1.0, 1.0, 1.0];
    }
    let max = cam_mul.iter().copied().fold(0.0f32, f32::max);
    [cam_mul[0] / max, cam_mul[1] / max, cam_mul[2] / max]
}

/// Normalizes positive WB multipliers so the green channel equals `1.0`
/// (display convention for direct R/G/B full-spectrum gain controls).
pub fn green_normalized_multipliers(mul: [f32; 3]) -> [f32; 3] {
    let all_valid = mul.iter().copied().all(|v| v.is_finite() && v > 0.0);
    if !all_valid {
        return [1.0, 1.0, 1.0];
    }
    let g = mul[1].max(1e-6);
    [
        (mul[0] / g).clamp(WB_MUL_MIN, WB_MUL_MAX),
        1.0,
        (mul[2] / g).clamp(WB_MUL_MIN, WB_MUL_MAX),
    ]
}

/// Composes headroom-normalized base WB multipliers (`custom_wb` if present,
/// otherwise as-shot `camera_wb`) with relative `temperature` and `tint` slider
/// offsets (`-100..=100`, neutral `0.0`).
///
/// `WbRange::Standard` uses `±0.6` / `±0.25` stops (identical to Phase 2).
/// `WbRange::Wide` expands to `±2.0` / `±1.0` stops for extreme full-spectrum /
/// infrared / UV casts.
///
/// Relative channel scales are luminance-normalized so shifting white balance
/// preserves overall perceived exposure. At `(None, 0.0, 0.0, _)`, returns the
/// exact normalized `camera_wb`.
pub fn compute_white_balance_multipliers(
    camera_wb: [f32; 3],
    custom_wb: Option<[f32; 3]>,
    temperature: f32,
    tint: f32,
    range: WbRange,
) -> [f32; 3] {
    let base = normalize_white_balance_multipliers(custom_wb.unwrap_or(camera_wb));
    let temp = if temperature.is_finite() {
        temperature.clamp(-100.0, 100.0) / 100.0
    } else {
        0.0
    };
    let tint = if tint.is_finite() {
        tint.clamp(-100.0, 100.0) / 100.0
    } else {
        0.0
    };
    if temp == 0.0 && tint == 0.0 {
        return base;
    }

    let (temp_stops, tint_stops) = match range {
        WbRange::Standard => (0.6_f32, 0.25_f32),
        WbRange::Wide => (2.0_f32, 1.0_f32),
    };

    // Positive temperature warms (boosts R, reduces B);
    // positive tint shifts toward magenta (boosts R & B, reduces G).
    let r_rel = 2.0_f32.powf(temp * temp_stops + tint * tint_stops);
    let g_rel = 2.0_f32.powf(-tint * tint_stops);
    let b_rel = 2.0_f32.powf(-temp * temp_stops + tint * tint_stops);

    let luma = linear_luminance(r_rel, g_rel, b_rel).max(1e-6);
    [
        base[0] * (r_rel / luma),
        base[1] * (g_rel / luma),
        base[2] * (b_rel / luma),
    ]
}

/// Resolves the camera->working color matrix for the active Step 2 profile.
/// `RawSensorIdentity` bypasses LibRaw's standard IR-cut `rgb_cam` matrix.
pub fn resolve_color_matrix(camera_to_srgb: &ColorMatrix, profile: ColorProfile) -> ColorMatrix {
    match profile {
        ColorProfile::CameraDefault => *camera_to_srgb,
        ColorProfile::RawSensorIdentity => ColorMatrix::IDENTITY,
    }
}

/// Samples a `(2 * half_window + 1)^2` patch around `(norm_x, norm_y)` in a
/// camera-linear RGB image (worker-owned `post_step1`) using a 20% per-channel
/// trimmed mean to reject hot pixels or dust specks.
///
/// Returns `Some((multipliers, sampled_rgb))` where `multipliers` are exact
/// neutralising multipliers anchored at `G = 1.0` (clamped to
/// `WB_MUL_MIN..=WB_MUL_MAX`) so applying them makes the sampled patch neutral
/// (`R == G == B`), even on extreme full-spectrum / IR casts.
pub fn sample_white_balance_from_linear(
    image: &LinearRgbImage,
    norm_x: f32,
    norm_y: f32,
    half_window: usize,
) -> Option<([f32; 3], [f32; 3])> {
    if image.width == 0 || image.height == 0 || !norm_x.is_finite() || !norm_y.is_finite() {
        return None;
    }
    let cx = ((norm_x.clamp(0.0, 1.0) * (image.width as f32 - 1.0)).round() as usize)
        .min(image.width - 1);
    let cy = ((norm_y.clamp(0.0, 1.0) * (image.height as f32 - 1.0)).round() as usize)
        .min(image.height - 1);

    let x0 = cx.saturating_sub(half_window);
    let y0 = cy.saturating_sub(half_window);
    let x1 = (cx + half_window).min(image.width - 1);
    let y1 = (cy + half_window).min(image.height - 1);

    let count = (x1 - x0 + 1) * (y1 - y0 + 1);
    let mut rs = Vec::with_capacity(count);
    let mut gs = Vec::with_capacity(count);
    let mut bs = Vec::with_capacity(count);

    for y in y0..=y1 {
        let row = y * image.width;
        for x in x0..=x1 {
            let base = (row + x) * 3;
            let r = image.data[base];
            let g = image.data[base + 1];
            let b = image.data[base + 2];
            if r.is_finite() && g.is_finite() && b.is_finite() {
                rs.push(r.max(0.0));
                gs.push(g.max(0.0));
                bs.push(b.max(0.0));
            }
        }
    }

    if rs.is_empty() {
        return None;
    }

    let sampled = [
        trimmed_mean(&mut rs),
        trimmed_mean(&mut gs),
        trimmed_mean(&mut bs),
    ];
    let floor = 1e-5_f32;
    let inv = [
        1.0 / sampled[0].max(floor),
        1.0 / sampled[1].max(floor),
        1.0 / sampled[2].max(floor),
    ];
    let multipliers = green_normalized_multipliers(inv);
    Some((multipliers, sampled))
}

fn trimmed_mean(values: &mut [f32]) -> f32 {
    values.sort_by(|a, b| a.total_cmp(b));
    let n = values.len();
    let trim = if n >= 5 { n / 5 } else { 0 };
    let slice = &values[trim..(n - trim)];
    let sum: f32 = slice.iter().copied().sum();
    sum / (slice.len().max(1) as f32)
}

/// Applies channel-level white-balance multipliers in place.
///
/// Color space: camera-linear RGB -> white-balanced camera-linear RGB.
pub fn apply_white_balance(
    image: &mut LinearRgbImage,
    multipliers: [f32; 3],
    mask: Option<MaskView<'_>>,
) {
    if multipliers == [1.0, 1.0, 1.0] {
        return;
    }
    let valid_mask = mask
        .filter(|m| m.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);
    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        match mask_chunk {
            None => {
                for pixel in pixels {
                    pixel[0] *= multipliers[0];
                    pixel[1] *= multipliers[1];
                    pixel[2] *= multipliers[2];
                }
            }
            Some(weights) => {
                for (pixel, &weight) in pixels.iter_mut().zip(weights) {
                    let orig = *pixel;
                    let modified = [
                        orig[0] * multipliers[0],
                        orig[1] * multipliers[1],
                        orig[2] * multipliers[2],
                    ];
                    *pixel = blend_rgb(orig, modified, weight);
                }
            }
        }
    });
}

/// Applies a camera->working color matrix in place.
///
/// Color space: white-balanced camera-linear RGB -> working linear Rec.709/sRGB.
/// Negative out-of-gamut components are clamped at `0.0` so downstream tonal
/// curves never receive negative linear light.
pub fn apply_color_matrix(image: &mut LinearRgbImage, matrix: &ColorMatrix) {
    if *matrix == ColorMatrix::IDENTITY {
        return;
    }
    let m = matrix.0;
    for_each_pixel_chunk_mut(&mut image.data, None, |pixels, _| {
        for pixel in pixels {
            let [r, g, b] = *pixel;
            pixel[0] = (m[0][0] * r + m[0][1] * g + m[0][2] * b).max(0.0);
            pixel[1] = (m[1][0] * r + m[1][1] * g + m[1][2] * b).max(0.0);
            pixel[2] = (m[2][0] * r + m[2][1] * g + m[2][2] * b).max(0.0);
        }
    });
}

/// Adjusts saturation (`-100..=100`, neutral `0.0`) in working linear Rec.709/sRGB.
/// `-100` produces luminance grayscale; `+100` doubles chromatic distance from luma.
pub fn apply_saturation(
    image: &mut LinearRgbImage,
    saturation: f32,
    mask: Option<MaskView<'_>>,
) {
    if !saturation.is_finite() || saturation == 0.0 {
        return;
    }
    let factor = 1.0 + saturation.clamp(-100.0, 100.0) / 100.0;
    let valid_mask = mask
        .filter(|m| m.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);
    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        match mask_chunk {
            None => {
                for pixel in pixels {
                    *pixel = scale_chroma(*pixel, factor);
                }
            }
            Some(weights) => {
                for (pixel, &weight) in pixels.iter_mut().zip(weights) {
                    let orig = *pixel;
                    *pixel = blend_rgb(orig, scale_chroma(orig, factor), weight);
                }
            }
        }
    });
}

/// Adjusts vibrance (`-100..=100`, neutral `0.0`) in working linear Rec.709/sRGB.
/// Boosts/reduces muted colors more strongly than already-saturated colors.
pub fn apply_vibrance(image: &mut LinearRgbImage, vibrance: f32, mask: Option<MaskView<'_>>) {
    if !vibrance.is_finite() || vibrance == 0.0 {
        return;
    }
    let amount = vibrance.clamp(-100.0, 100.0) / 100.0;
    let valid_mask = mask
        .filter(|m| m.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);
    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        match mask_chunk {
            None => {
                for pixel in pixels {
                    *pixel = vibrance_pixel(*pixel, amount);
                }
            }
            Some(weights) => {
                for (pixel, &weight) in pixels.iter_mut().zip(weights) {
                    let orig = *pixel;
                    *pixel = blend_rgb(orig, vibrance_pixel(orig, amount), weight);
                }
            }
        }
    });
}

#[inline]
fn scale_chroma(rgb: [f32; 3], factor: f32) -> [f32; 3] {
    let y = linear_luminance(rgb[0], rgb[1], rgb[2]);
    [
        (y + factor * (rgb[0] - y)).max(0.0),
        (y + factor * (rgb[1] - y)).max(0.0),
        (y + factor * (rgb[2] - y)).max(0.0),
    ]
}

#[inline]
fn vibrance_pixel(rgb: [f32; 3], amount: f32) -> [f32; 3] {
    let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
    let min_c = rgb[0].min(rgb[1]).min(rgb[2]);
    let local_sat = if max_c > 1e-6 {
        ((max_c - min_c) / max_c).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let factor = (1.0 + amount * (1.0 - local_sat)).max(0.0);
    scale_chroma(rgb, factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_by_largest_channel() {
        assert_eq!(
            normalize_white_balance_multipliers([2.0, 1.0, 1.5]),
            [1.0, 0.5, 0.75]
        );
    }

    #[test]
    fn neutral_fallback_for_degenerate_multipliers() {
        assert_eq!(
            normalize_white_balance_multipliers([0.0, 0.0, 0.0]),
            [1.0, 1.0, 1.0]
        );
        assert_eq!(
            normalize_white_balance_multipliers([-1.0, 2.0, 1.0]),
            [1.0, 1.0, 1.0]
        );
        assert_eq!(
            normalize_white_balance_multipliers([f32::NAN, 1.0, 1.0]),
            [1.0, 1.0, 1.0]
        );
    }

    #[test]
    fn wb_relative_offsets_are_exact_identity_at_zero_and_shift_channels() {
        let base = normalize_white_balance_multipliers([2.0, 1.0, 1.5]);
        assert_eq!(
            compute_white_balance_multipliers([2.0, 1.0, 1.5], None, 0.0, 0.0, WbRange::Standard),
            base
        );

        let warm =
            compute_white_balance_multipliers([1.0, 1.0, 1.0], None, 50.0, 0.0, WbRange::Standard);
        assert!(warm[0] > warm[2]);
        assert!((linear_luminance(warm[0], warm[1], warm[2]) - 1.0).abs() < 1e-5);

        let magenta =
            compute_white_balance_multipliers([1.0, 1.0, 1.0], None, 0.0, 50.0, WbRange::Standard);
        assert!(magenta[0] > magenta[1] && magenta[2] > magenta[1]);

        let wide_warm =
            compute_white_balance_multipliers([1.0, 1.0, 1.0], None, 50.0, 0.0, WbRange::Wide);
        assert!(wide_warm[0] / wide_warm[2] > warm[0] / warm[2]);

        let custom = compute_white_balance_multipliers(
            [2.0, 1.0, 1.5],
            Some([0.25, 1.0, 2.5]),
            0.0,
            0.0,
            WbRange::Standard,
        );
        assert_eq!(custom, normalize_white_balance_multipliers([0.25, 1.0, 2.5]));
    }

    #[test]
    fn wb_pipette_neutralizes_extreme_ir_cast_and_rejects_hot_pixel() {
        // 5x5 uniform strong IR cast (10:2:1 R:G:B) with one hot-pixel outlier.
        let mut data = Vec::with_capacity(25 * 3);
        for i in 0..25 {
            if i == 12 {
                data.extend_from_slice(&[50.0, 50.0, 50.0]);
            } else {
                data.extend_from_slice(&[0.80, 0.16, 0.08]);
            }
        }
        let img = LinearRgbImage::new(5, 5, data).unwrap();
        let (mul, sampled) = sample_white_balance_from_linear(&img, 0.5, 0.5, 2).unwrap();
        assert!((sampled[0] - 0.80).abs() < 1e-4);
        assert!((sampled[1] - 0.16).abs() < 1e-4);
        assert!((sampled[2] - 0.08).abs() < 1e-4);
        assert!((mul[1] - 1.0).abs() < 1e-5);

        // Applying the computed multipliers neutralizes the patch cleanly.
        let eff = compute_white_balance_multipliers([1.0; 3], Some(mul), 0.0, 0.0, WbRange::Standard);
        let r = 0.80 * eff[0];
        let g = 0.16 * eff[1];
        let b = 0.08 * eff[2];
        assert!((r - g).abs() < 1e-5 && (g - b).abs() < 1e-5);
    }

    #[test]
    fn color_profile_switches_between_camera_matrix_and_identity() {
        let cam = ColorMatrix([[1.4, -0.3, -0.1], [-0.1, 1.2, -0.1], [0.0, -0.2, 1.2]]);
        assert_eq!(resolve_color_matrix(&cam, ColorProfile::CameraDefault), cam);
        assert_eq!(
            resolve_color_matrix(&cam, ColorProfile::RawSensorIdentity),
            ColorMatrix::IDENTITY
        );
    }

    #[test]
    fn applies_white_balance_with_and_without_mask() {
        let mut image = LinearRgbImage::new(2, 1, vec![0.5, 0.4, 0.2, 1.0, 0.0, 0.1]).unwrap();
        apply_white_balance(&mut image, [1.0, 0.5, 2.0], None);
        assert_eq!(image.data, vec![0.5, 0.2, 0.4, 1.0, 0.0, 0.2]);

        let mut masked = LinearRgbImage::new(2, 1, vec![0.5, 0.4, 0.2, 1.0, 0.4, 0.2]).unwrap();
        let weights = [0.0, 0.5];
        let mask = MaskView::new(2, 1, &weights);
        apply_white_balance(&mut masked, [1.0, 0.5, 2.0], mask);
        assert_eq!(&masked.data[0..3], &[0.5, 0.4, 0.2]);
        assert!((masked.data[3] - 1.0).abs() < 1e-6);
        assert!((masked.data[4] - 0.3).abs() < 1e-6);
        assert!((masked.data[5] - 0.3).abs() < 1e-6);
    }

    #[test]
    fn color_matrix_validates_libraw_input_and_falls_back_to_identity() {
        let zeros = [[0.0; 4]; 3];
        assert_eq!(
            ColorMatrix::from_libraw_rgb_cam(zeros),
            ColorMatrix::IDENTITY
        );

        let nan_mat = [
            [f32::NAN, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ];
        assert_eq!(
            ColorMatrix::from_libraw_rgb_cam(nan_mat),
            ColorMatrix::IDENTITY
        );

        let valid = [
            [1.5, -0.3, -0.2, 0.0],
            [-0.2, 1.3, -0.1, 0.0],
            [0.0, -0.4, 1.4, 0.0],
        ];
        let matrix = ColorMatrix::from_libraw_rgb_cam(valid);
        assert_ne!(matrix, ColorMatrix::IDENTITY);

        // White [1, 1, 1] stays white when rows sum to 1.0.
        let mut img = LinearRgbImage::new(1, 1, vec![1.0, 1.0, 1.0]).unwrap();
        apply_color_matrix(&mut img, &matrix);
        for c in &img.data {
            assert!((c - 1.0).abs() < 1e-5);
        }
    }

    #[test]
    fn saturation_identity_grayscale_and_mask() {
        let mut img = LinearRgbImage::new(2, 1, vec![0.6, 0.2, 0.1, 0.5, 0.5, 0.5]).unwrap();
        let original = img.data.clone();
        apply_saturation(&mut img, 0.0, None);
        assert_eq!(img.data, original);

        // -100 produces exact Rec.709 grayscale.
        apply_saturation(&mut img, -100.0, None);
        let y0 = linear_luminance(0.6, 0.2, 0.1);
        assert!((img.data[0] - y0).abs() < 1e-5);
        assert!((img.data[1] - y0).abs() < 1e-5);
        assert!((img.data[2] - y0).abs() < 1e-5);
        // Neutral gray stays unchanged.
        assert!((img.data[3] - 0.5).abs() < 1e-5);

        // Masking preserves unmasked pixel.
        let mut masked = LinearRgbImage::new(2, 1, original.clone()).unwrap();
        let weights = [0.0, 1.0];
        apply_saturation(&mut masked, 50.0, MaskView::new(2, 1, &weights));
        assert_eq!(&masked.data[0..3], &original[0..3]);
    }

    #[test]
    fn vibrance_boosts_muted_colors_more_than_vivid_colors() {
        // Pixel 0: muted reddish-gray; Pixel 1: highly saturated red.
        let muted = [0.55, 0.48, 0.48];
        let vivid = [0.95, 0.05, 0.05];
        let mut img = LinearRgbImage::new(
            2,
            1,
            vec![muted[0], muted[1], muted[2], vivid[0], vivid[1], vivid[2]],
        )
        .unwrap();
        apply_vibrance(&mut img, 80.0, None);

        let muted_chroma_before = muted[0] - muted[1];
        let muted_chroma_after = img.data[0] - img.data[1];
        let muted_ratio = muted_chroma_after / muted_chroma_before;

        let vivid_chroma_before = vivid[0] - vivid[1];
        let vivid_chroma_after = img.data[3] - img.data[4];
        let vivid_ratio = vivid_chroma_after / vivid_chroma_before;

        assert!(
            muted_ratio > vivid_ratio,
            "expected muted boost ({muted_ratio}) > vivid boost ({vivid_ratio})"
        );
    }
}

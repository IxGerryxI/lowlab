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

/// Stop spans `(temp_stops, tint_stops)` for Step 2's relative WB sliders.
pub const fn wb_range_stops(range: WbRange) -> (f32, f32) {
    match range {
        WbRange::Standard => (0.6, 0.25),
        WbRange::Wide => (2.0, 1.0),
    }
}

/// Rescales `(-100..=100)` Temperature and Tint slider positions when toggling
/// between `WbRange::Standard` and `WbRange::Wide` so the effective WB
/// multipliers do not jump visually.
pub fn rescale_wb_sliders_for_range(
    temperature: f32,
    tint: f32,
    from: WbRange,
    to: WbRange,
) -> (f32, f32) {
    if from == to {
        return (temperature, tint);
    }
    let (from_temp, from_tint) = wb_range_stops(from);
    let (to_temp, to_tint) = wb_range_stops(to);
    let next_temp = if temperature.is_finite() {
        (temperature * (from_temp / to_temp)).clamp(-100.0, 100.0)
    } else {
        0.0
    };
    let next_tint = if tint.is_finite() {
        (tint * (from_tint / to_tint)).clamp(-100.0, 100.0)
    } else {
        0.0
    };
    (next_temp, next_tint)
}

/// Returns `true` when `Wide`-range Temperature/Tint values fit losslessly
/// inside `Standard` (`±0.6` / `±0.25` stops).
pub fn wb_sliders_fit_standard(temperature: f32, tint: f32) -> bool {
    if !temperature.is_finite() || !tint.is_finite() {
        return true;
    }
    let (std_temp, std_tint) = wb_range_stops(WbRange::Standard);
    let (wide_temp, wide_tint) = wb_range_stops(WbRange::Wide);
    temperature.abs() <= 100.0 * (std_temp / wide_temp) + 1e-4
        && tint.abs() <= 100.0 * (std_tint / wide_tint) + 1e-4
}

/// Ratio threshold (`max(R,G,B) / min(R,G,B)`) above which sampled multipliers
/// are considered an extreme infrared/UV cast that benefits from `RawSensorIdentity`.
pub const EXTREME_WB_RATIO_THRESHOLD: f32 = 4.0;

/// Returns `true` when WB multipliers exhibit an extreme channel imbalance
/// typical of 590nm–850nm IR or UV-pass filters.
pub fn is_extreme_wb_cast(multipliers: [f32; 3]) -> bool {
    if !multipliers.iter().all(|v| v.is_finite() && *v > 0.0) {
        return false;
    }
    let min = multipliers.iter().copied().fold(f32::INFINITY, f32::min);
    let max = multipliers.iter().copied().fold(0.0f32, f32::max);
    (max / min) > EXTREME_WB_RATIO_THRESHOLD
}

/// Quality diagnostics for a camera-linear WB sample patch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WbSampleQuality {
    /// True for each channel (`[R, G, B]`) at or above linear highlight saturation (`>= 0.98`).
    pub clipped_channels: [bool; 3],
    /// True when the brightest sampled channel is near the black noise floor (`<= 0.002`).
    pub near_black: bool,
}

impl WbSampleQuality {
    #[cfg(test)]
    pub fn any_clipped(self) -> bool {
        self.clipped_channels.iter().any(|&c| c)
    }

    pub fn clipped_channel_names(self) -> Option<String> {
        let names: Vec<&'static str> = ["Red", "Green", "Blue"]
            .into_iter()
            .zip(self.clipped_channels)
            .filter_map(|(name, clipped)| clipped.then_some(name))
            .collect();
        if names.is_empty() {
            None
        } else {
            Some(names.join("/"))
        }
    }
}

/// Evaluates whether a sampled camera-linear RGB patch was clipped (relative
/// to the camera's per-channel `sensor_clip` ceiling) or near black.
pub fn classify_wb_sample(sampled_rgb: [f32; 3], sensor_clip: [f32; 3]) -> WbSampleQuality {
    let thresh = [
        sanitize_clip_level(sensor_clip[0]) * 0.97,
        sanitize_clip_level(sensor_clip[1]) * 0.97,
        sanitize_clip_level(sensor_clip[2]) * 0.97,
    ];
    let clipped_channels = [
        sampled_rgb[0] >= thresh[0],
        sampled_rgb[1] >= thresh[1],
        sampled_rgb[2] >= thresh[2],
    ];
    let max_val = sampled_rgb.iter().copied().fold(0.0f32, f32::max);
    WbSampleQuality {
        clipped_channels,
        near_black: max_val <= 0.002,
    }
}

fn sanitize_clip_level(level: f32) -> f32 {
    if level.is_finite() {
        level.clamp(0.65, 1.0)
    } else {
        1.0
    }
}

/// Computes the effective green-normalized WB multipliers (`G == 1.0`) after
/// composing base multipliers with relative `Temperature` and `Tint` offsets.
pub fn effective_green_normalized_multipliers(
    camera_wb: [f32; 3],
    custom_wb: Option<[f32; 3]>,
    temperature: f32,
    tint: f32,
    range: WbRange,
) -> [f32; 3] {
    let eff = compute_white_balance_multipliers(camera_wb, custom_wb, temperature, tint, range);
    green_normalized_multipliers(eff)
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

    let (temp_stops, tint_stops) = wb_range_stops(range);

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

/// Computes automatic camera-linear white-balance multipliers using a
/// strided, 20%-trimmed midtone grey-world neutralizer (ignoring clipped
/// highlights `>= 0.96` and deep noise floor `<= 0.004`).
///
/// Designed to neutralize both normal visible-light RAWs and strongly tinted
/// 590nm–850nm IR / UV camera-linear frames in `< 1 ms`.
pub fn auto_white_balance_from_linear(image: &LinearRgbImage) -> Option<([f32; 3], [f32; 3])> {
    if image.width == 0 || image.height == 0 {
        return None;
    }
    let total_pixels = image.width.saturating_mul(image.height);
    if total_pixels == 0 {
        return None;
    }
    const TARGET_SAMPLES: usize = 16_384;
    let stride = ((total_pixels as f64 / TARGET_SAMPLES as f64).sqrt().floor() as usize).max(1);
    let est_cap = (image.width / stride + 1) * (image.height / stride + 1);

    let mut mid_r = Vec::with_capacity(est_cap);
    let mut mid_g = Vec::with_capacity(est_cap);
    let mut mid_b = Vec::with_capacity(est_cap);
    let mut all_r = Vec::new();
    let mut all_g = Vec::new();
    let mut all_b = Vec::new();

    for y in (0..image.height).step_by(stride) {
        let row = y * image.width;
        for x in (0..image.width).step_by(stride) {
            let base = (row + x) * 3;
            let r = image.data[base];
            let g = image.data[base + 1];
            let b = image.data[base + 2];
            if !r.is_finite() || !g.is_finite() || !b.is_finite() {
                continue;
            }
            if r > 0.004 && g > 0.004 && b > 0.004 && r < 0.96 && g < 0.96 && b < 0.96 {
                mid_r.push(r);
                mid_g.push(g);
                mid_b.push(b);
            } else if r > 1e-5 || g > 1e-5 || b > 1e-5 {
                all_r.push(r.max(0.0));
                all_g.push(g.max(0.0));
                all_b.push(b.max(0.0));
            }
        }
    }

    let (rs, gs, bs) = if mid_r.len() >= 64 || (mid_r.len() >= 4 && all_r.is_empty()) {
        (&mut mid_r, &mut mid_g, &mut mid_b)
    } else {
        all_r.extend_from_slice(&mid_r);
        all_g.extend_from_slice(&mid_g);
        all_b.extend_from_slice(&mid_b);
        if all_r.is_empty() {
            return None;
        }
        (&mut all_r, &mut all_g, &mut all_b)
    };

    let sampled = [
        trimmed_mean(rs),
        trimmed_mean(gs),
        trimmed_mean(bs),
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

/// Applies channel-level white-balance multipliers to a single camera-linear
/// pixel, optionally applying the same C1 smoothstep highlight reconstruction
/// as `apply_white_balance_reconstructing_highlights`.
#[inline]
pub(crate) fn white_balance_pixel_with_highlights(
    raw: [f32; 3],
    multipliers: [f32; 3],
    sensor_clip: Option<[f32; 3]>,
) -> [f32; 3] {
    if multipliers == [1.0, 1.0, 1.0] {
        return raw;
    }
    let mut wb = [
        raw[0] * multipliers[0],
        raw[1] * multipliers[1],
        raw[2] * multipliers[2],
    ];
    if let Some(sensor_clip) = sensor_clip {
        const KNEE_FACTOR: f32 = 0.94;
        const CEIL_FACTOR: f32 = 0.99;
        let clip = [
            sanitize_clip_level(sensor_clip[0]),
            sanitize_clip_level(sensor_clip[1]),
            sanitize_clip_level(sensor_clip[2]),
        ];
        let knee = [
            clip[0] * KNEE_FACTOR,
            clip[1] * KNEE_FACTOR,
            clip[2] * KNEE_FACTOR,
        ];
        if raw[0] > knee[0] || raw[1] > knee[1] || raw[2] > knee[2] {
            let max_wb = wb[0].max(wb[1]).max(wb[2]);
            for c in 0..3 {
                if raw[c] > knee[c] && wb[c] < max_wb {
                    let inv_span = 1.0 / (clip[c] * (CEIL_FACTOR - KNEE_FACTOR));
                    let u = ((raw[c] - knee[c]) * inv_span).clamp(0.0, 1.0);
                    let t = u * u * (3.0 - 2.0 * u);
                    wb[c] += t * (max_wb - wb[c]);
                }
            }
        }
    }
    wb
}

/// Applies a camera->working color matrix to a single linear pixel, clamping
/// negative out-of-gamut components to `0.0`.
#[inline]
pub(crate) fn apply_color_matrix_pixel(rgb: [f32; 3], matrix: &ColorMatrix) -> [f32; 3] {
    if *matrix == ColorMatrix::IDENTITY {
        return [rgb[0].max(0.0), rgb[1].max(0.0), rgb[2].max(0.0)];
    }
    let m = matrix.0;
    let [r, g, b] = rgb;
    [
        (m[0][0] * r + m[0][1] * g + m[0][2] * b).max(0.0),
        (m[1][0] * r + m[1][1] * g + m[1][2] * b).max(0.0),
        (m[2][0] * r + m[2][1] * g + m[2][2] * b).max(0.0),
    ]
}

/// Collapses working linear Rec.709/sRGB RGB to Rec.709 linear luminance
/// (`[Y, Y, Y]`) in place, preserving HDR headroom above `1.0`.
///
/// Runs inside Step 3 (`apply_color_grading_stage`) after Channel Mixer &
/// 8-band HSL B&W Mix and before Split Toning & Tone Curves.
pub fn apply_monochrome(image: &mut LinearRgbImage) {
    for_each_pixel_chunk_mut(&mut image.data, None, |pixels, _| {
        for pixel in pixels {
            let y = linear_luminance(pixel[0].max(0.0), pixel[1].max(0.0), pixel[2].max(0.0));
            *pixel = [y, y, y];
        }
    });
}

/// Applies channel-level white-balance multipliers in place for standard
/// integer-sensor RAWs using the camera's exact per-channel `sensor_clip`
/// ceiling (`[R, G, B]` in `[0.65..=1.0]`, derived from LibRaw `linear_max`,
/// `black`/`cblack`, and post-process `maximum`).
///
/// Prevents pink/magenta blown highlights (e.g., sunlit snow or clouds where
/// Green clips at `linear_max` before Red and Blue) by smoothly lifting
/// clipped channels (`raw[c] > 0.94 * sensor_clip[c]`) up toward
/// `max(r_wb, g_wb, b_wb)` using a C1 smoothstep across `0.94..=0.99 * clip`.
/// Unclipped pixels stay bit-for-bit identical, and unclipped channels on
/// saturated highlights (red sunsets, blue skies, yellow flowers) are never
/// lifted.
///
/// Color space: camera-linear RGB -> white-balanced camera-linear RGB.
pub fn apply_white_balance_reconstructing_highlights(
    image: &mut LinearRgbImage,
    multipliers: [f32; 3],
    sensor_clip: [f32; 3],
) {
    if multipliers == [1.0, 1.0, 1.0] {
        return;
    }
    const KNEE_FACTOR: f32 = 0.94;
    const CEIL_FACTOR: f32 = 0.99;

    let clip = [
        sanitize_clip_level(sensor_clip[0]),
        sanitize_clip_level(sensor_clip[1]),
        sanitize_clip_level(sensor_clip[2]),
    ];
    let knee = [
        clip[0] * KNEE_FACTOR,
        clip[1] * KNEE_FACTOR,
        clip[2] * KNEE_FACTOR,
    ];
    let inv_span = [
        1.0 / (clip[0] * (CEIL_FACTOR - KNEE_FACTOR)),
        1.0 / (clip[1] * (CEIL_FACTOR - KNEE_FACTOR)),
        1.0 / (clip[2] * (CEIL_FACTOR - KNEE_FACTOR)),
    ];

    for_each_pixel_chunk_mut(&mut image.data, None, |pixels, _| {
        for pixel in pixels {
            let raw = *pixel;
            let mut wb = [
                raw[0] * multipliers[0],
                raw[1] * multipliers[1],
                raw[2] * multipliers[2],
            ];
            if raw[0] > knee[0] || raw[1] > knee[1] || raw[2] > knee[2] {
                let max_wb = wb[0].max(wb[1]).max(wb[2]);
                for c in 0..3 {
                    if raw[c] > knee[c] && wb[c] < max_wb {
                        let u = ((raw[c] - knee[c]) * inv_span[c]).clamp(0.0, 1.0);
                        let t = u * u * (3.0 - 2.0 * u);
                        wb[c] += t * (max_wb - wb[c]);
                    }
                }
            }
            *pixel = wb;
        }
    });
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

    #[test]
    fn rescale_wb_sliders_preserves_effective_multipliers() {
        let cam_wb = [2.0, 1.0, 1.5];
        let before = compute_white_balance_multipliers(
            cam_wb,
            None,
            -100.0,
            60.0,
            WbRange::Standard,
        );
        let (wide_temp, wide_tint) =
            rescale_wb_sliders_for_range(-100.0, 60.0, WbRange::Standard, WbRange::Wide);
        assert!((wide_temp - (-30.0)).abs() < 1e-5);
        assert!((wide_tint - 15.0).abs() < 1e-5);
        assert!(wb_sliders_fit_standard(wide_temp, wide_tint));

        let after = compute_white_balance_multipliers(
            cam_wb,
            None,
            wide_temp,
            wide_tint,
            WbRange::Wide,
        );
        for i in 0..3 {
            assert!(
                (before[i] - after[i]).abs() < 1e-5,
                "channel {i} jumped from {} to {}",
                before[i],
                after[i]
            );
        }

        // Round-trip Wide -> Standard when within bounds.
        let (std_temp, std_tint) =
            rescale_wb_sliders_for_range(wide_temp, wide_tint, WbRange::Wide, WbRange::Standard);
        assert!((std_temp - (-100.0)).abs() < 1e-4);
        assert!((std_tint - 60.0).abs() < 1e-4);
        assert!(!wb_sliders_fit_standard(-50.0, 0.0));
        assert!(!wb_sliders_fit_standard(0.0, 40.0));
    }

    #[test]
    fn auto_wb_neutralizes_ir_cast_and_ignores_clipped_highlights() {
        // 16x16 synthetic 720nm IR frame: strong red cast (0.80, 0.16, 0.08)
        // plus clipped highlight rows (1.0, 1.0, 1.0) and black border.
        let mut data = Vec::with_capacity(16 * 16 * 3);
        for y in 0..16 {
            for x in 0..16 {
                if y == 0 {
                    data.extend_from_slice(&[1.0, 1.0, 1.0]);
                } else if x == 0 {
                    data.extend_from_slice(&[0.001, 0.001, 0.001]);
                } else {
                    data.extend_from_slice(&[0.80, 0.16, 0.08]);
                }
            }
        }
        let img = LinearRgbImage::new(16, 16, data).unwrap();
        let (mul, sampled) = auto_white_balance_from_linear(&img).expect("auto WB");
        assert!((sampled[0] - 0.80).abs() < 1e-4);
        assert!((sampled[1] - 0.16).abs() < 1e-4);
        assert!((sampled[2] - 0.08).abs() < 1e-4);
        assert!((mul[0] - 0.20).abs() < 1e-4);
        assert!((mul[1] - 1.0).abs() < 1e-4);
        assert!((mul[2] - 2.0).abs() < 1e-4);
        assert!(is_extreme_wb_cast(mul));
    }

    #[test]
    fn extreme_wb_cast_and_sample_quality_classification() {
        // Normal daylight & tungsten stay below 4.0x ratio.
        assert!(!is_extreme_wb_cast([2.1, 1.0, 1.5]));
        assert!(!is_extreme_wb_cast([1.2, 1.0, 2.8]));
        // 590nm / 720nm / UV ratios exceed 4.0x.
        assert!(is_extreme_wb_cast([0.22, 1.0, 1.9]));
        assert!(is_extreme_wb_cast([0.15, 1.0, 4.5]));
        assert!(!is_extreme_wb_cast([f32::NAN, 1.0, 1.0]));

        let clipped = classify_wb_sample([0.99, 0.45, 0.20], [1.0, 1.0, 1.0]);
        assert!(clipped.any_clipped());
        assert!(!clipped.near_black);
        assert_eq!(clipped.clipped_channel_names().as_deref(), Some("Red"));

        // Nikon-style linear_max (~0.93) flags 0.91 as clipped too.
        let nikon_clipped = classify_wb_sample([0.45, 0.91, 0.55], [0.93, 0.93, 0.93]);
        assert_eq!(nikon_clipped.clipped_channel_names().as_deref(), Some("Green"));

        let dark = classify_wb_sample([0.001, 0.0015, 0.0005], [1.0, 1.0, 1.0]);
        assert!(!dark.any_clipped());
        assert!(dark.near_black);
    }

    #[test]
    fn white_balance_highlight_reconstruction_eliminates_pink_snow_and_preserves_colors() {
        // Typical daylight camera WB: R=2.1, G=1.0, B=1.6 -> headroom-normalized [1.0, 0.476, 0.762].
        let mul = normalize_white_balance_multipliers([2.1, 1.0, 1.6]);

        // Pixel 0: unclipped bright snow (raw <= 0.94) -> untouched.
        // Pixel 1: G-clipped neutral snow (1.4x G-clip).
        // Pixel 2: G+B-clipped neutral snow (1.8x G-clip).
        // Pixel 3: fully clipped snow ([1.0, 1.0, 1.0]).
        // Pixel 4: saturated red sunset ([1.0, 0.15, 0.05]).
        // Pixel 5: bright blue sky ([0.25, 0.85, 1.0]).
        let mut img = LinearRgbImage::new(
            6,
            1,
            vec![
                0.42, 0.88, 0.55, // unclipped snow
                0.6667, 1.0, 0.875, // G-clipped snow
                0.8571, 1.0, 1.0, // G+B-clipped snow
                1.0, 1.0, 1.0, // fully blown snow
                1.0, 0.15, 0.05, // saturated red
                0.25, 0.85, 1.0, // bright blue sky
            ],
        )
        .unwrap();
        let mut plain = img.clone();
        apply_white_balance(&mut plain, mul, None);
        apply_white_balance_reconstructing_highlights(&mut img, mul, [1.0, 1.0, 1.0]);

        // 0. Unclipped pixel is bit-for-bit identical to plain WB.
        assert_eq!(&img.data[0..3], &plain.data[0..3]);

        // 1..=3. Clipped snow pixels are strictly neutral (R == G == B) and monotonic up to 1.0.
        let p1 = &img.data[3..6];
        let p2 = &img.data[6..9];
        let p3 = &img.data[9..12];
        assert!((p1[0] - p1[1]).abs() < 1e-3 && (p1[1] - p1[2]).abs() < 1e-3);
        assert!((p2[0] - p2[1]).abs() < 1e-3 && (p2[1] - p2[2]).abs() < 1e-3);
        assert!((p3[0] - 1.0).abs() < 1e-5 && (p3[1] - 1.0).abs() < 1e-5 && (p3[2] - 1.0).abs() < 1e-5);
        assert!(p1[0] < p2[0] && p2[0] < p3[0]);

        // 4. Saturated red preserves dark unclipped G and B channels.
        assert_eq!(&img.data[12..15], &plain.data[12..15]);

        // 5. Bright blue sky preserves unclipped R and G channels.
        assert_eq!(&img.data[15..18], &plain.data[15..18]);
    }

    #[test]
    fn white_balance_highlight_reconstruction_respects_per_channel_linear_max() {
        let mul = normalize_white_balance_multipliers([2.1, 1.0, 1.6]);

        // Nikon-style ceiling (0.930): snow clipped at G=0.930 (below old 0.96 threshold)
        // must reconstruct to neutral white without needing Vignetting boost.
        let mut nikon = LinearRgbImage::new(
            2,
            1,
            vec![
                0.65, 0.930, 0.85, // G-clipped at Nikon linear_max
                0.930, 0.930, 0.930, // all 3 channels clipped at Nikon linear_max
            ],
        )
        .unwrap();
        apply_white_balance_reconstructing_highlights(&mut nikon, mul, [0.930, 0.930, 0.930]);
        assert!((nikon.data[0] - nikon.data[1]).abs() < 1e-3);
        assert!((nikon.data[3] - 0.930).abs() < 1e-5);
        assert!((nikon.data[4] - 0.930).abs() < 1e-5);
        assert!((nikon.data[5] - 0.930).abs() < 1e-5);

        // Canon-style SpecularWhiteLevel ceiling (0.871): snow clipped at 0.871 reconstructs cleanly.
        let mut canon = LinearRgbImage::new(1, 1, vec![0.871, 0.871, 0.871]).unwrap();
        apply_white_balance_reconstructing_highlights(&mut canon, mul, [0.871, 0.871, 0.871]);
        assert!((canon.data[0] - 0.871).abs() < 1e-5);
        assert!((canon.data[1] - 0.871).abs() < 1e-5);
        assert!((canon.data[2] - 0.871).abs() < 1e-5);
    }

    #[test]
    fn monochrome_collapses_to_rec709_linear_luminance_and_preserves_hdr() {
        let mut img =
            LinearRgbImage::new(2, 1, vec![0.8, 0.4, 0.1, 2.5, 1.5, 0.5]).unwrap();
        apply_monochrome(&mut img);

        let y0 = linear_luminance(0.8, 0.4, 0.1);
        assert!((img.data[0] - y0).abs() < 1e-6);
        assert_eq!(img.data[0], img.data[1]);
        assert_eq!(img.data[1], img.data[2]);

        let y1 = linear_luminance(2.5, 1.5, 0.5);
        assert!(y1 > 1.0);
        assert!((img.data[3] - y1).abs() < 1e-6);
        assert_eq!(img.data[3], img.data[4]);
        assert_eq!(img.data[4], img.data[5]);
    }
}

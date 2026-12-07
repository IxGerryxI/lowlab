//! Ordered 5-step preview rendering and 8-bit sRGB display encoding.
//!
//! Deterministic execution order & color-space transitions (AGENTS.md
//! "Color Space Handling"):
//!
//! ```text
//! camera-linear RGB (f32, from LibRaw; no WB, no matrix, linear gamma)
//!   -> Step 1: Technical Corrections (apply_technical_stage, cached on worker)
//!        - 1a. Lens Profile Corrections (Lensfun XML: vignetting -> distortion + TCA)
//!        - 1b. Sensor Dust / Blemish Removal (pre-crop normalized coords, Heal/Clone)
//!        - 1c. Crop & Straighten (90° turns, flip, straighten angle, crop rect)
//!   -> Step 2: Normalization (apply_normalization_stage)
//!        - white balance (channel multipliers: normalized cam_mul * temp/tint)
//!        - camera -> working color space (swappable 3x3 ColorMatrix -> linear Rec.709/sRGB)
//!        - exposure (linear gain 2^EV)
//!        - dehaze (atmospheric veil removal/addition in linear light)
//!        - tone shaping (blacks, whites, shadows, highlights, contrast)
//!        - presence / local contrast (clarity, texture)
//!   -> Step 3: Color Grading (apply_color_grading_stage)
//!        - color shaping (vibrance, saturation; future: HSL, split toning, curves)
//!   -> [Step 4: Local Adjustments / Masks — future: MaskView-weighted ops]
//!   -> [Step 5: Output Effects — future: sharpening, grain, vignette]
//!   -> sRGB display output (IEC 61966-2-1 transfer, 8-bit)
//! ```

use std::sync::OnceLock;

use crate::core::sidecar::{
    AdjustmentState, ColorGradingState, NormalizationState, TechnicalState,
};
use crate::pipeline::blemish::apply_blemish_removal;
use crate::pipeline::color::{
    apply_color_matrix, apply_saturation, apply_vibrance, apply_white_balance,
    compute_white_balance_multipliers, ColorMatrix,
};
use crate::pipeline::crop::apply_crop_and_straighten;
use crate::pipeline::detail::{apply_clarity, apply_dehaze, apply_texture};
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::lens::{apply_lens_correction, ResolvedLensProfile};
use crate::pipeline::tone::{
    apply_blacks, apply_contrast, apply_exposure_compensation, apply_highlights, apply_shadows,
    apply_whites,
};

/// LUT resolution for fast linear->sRGB display encoding.
/// 16384 steps cover `[0.0, 1.0]` with max error <= 1 LSB (exact at endpoints).
const SRGB_LUT_STEPS: usize = 16384;

/// Runs Step 1 (Technical Corrections) in camera-linear RGB (`f32`):
/// Lens Corrections -> Sensor Dust / Blemish Removal -> Crop & Straighten.
///
/// Returns `None` when Step 1 is an effective no-op so callers can reuse
/// `source` directly with zero extra allocation.
pub fn apply_technical_stage(
    source: &LinearRgbImage,
    technical: &TechnicalState,
    lens_profile: Option<&ResolvedLensProfile>,
    apply_crop_rect: bool,
    high_quality: bool,
) -> Option<LinearRgbImage> {
    let mut current: Option<LinearRgbImage> =
        apply_lens_correction(source, &technical.lens, lens_profile);

    if !technical.spots.is_empty() {
        let mut working = current.take().unwrap_or_else(|| source.clone());
        apply_blemish_removal(&mut working, &technical.spots);
        current = Some(working);
    }

    let crop_input = current.as_ref().unwrap_or(source);
    if let Some(cropped) =
        apply_crop_and_straighten(crop_input, &technical.crop, apply_crop_rect, high_quality)
    {
        current = Some(cropped);
    }

    current
}

/// Runs Steps 2–5 + 8-bit sRGB display encoding from a post-Step-1
/// camera-linear RGB image into a caller-owned reusable `scratch` buffer.
pub fn render_post_step1_into(
    post_step1: &LinearRgbImage,
    scratch: &mut Vec<f32>,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    adjustments: &AdjustmentState,
) -> Vec<u8> {
    scratch.clear();
    scratch.extend_from_slice(&post_step1.data);

    let mut working = LinearRgbImage {
        width: post_step1.width,
        height: post_step1.height,
        data: std::mem::take(scratch),
    };

    // Step 2: Global Exposure, White Balance & Presence (camera-linear -> working linear Rec.709/sRGB).
    apply_normalization_stage(
        &mut working,
        camera_wb,
        color_matrix,
        &adjustments.normalization,
    );

    // Step 3: Global & Selective Color Adjustments (working linear Rec.709/sRGB).
    apply_color_grading_stage(&mut working, &adjustments.color);

    // Final display conversion (working linear Rec.709/sRGB -> 8-bit sRGB).
    let rgb8 = encode_srgb_preview(&working);

    // Return the allocation to the caller for reuse on the next render.
    *scratch = working.data;
    rgb8
}

/// Convenience wrapper running the full `1 -> 2 -> 3 -> 4 -> 5 -> sRGB`
/// pipeline without an external Step 1 cache (used by Culling previews and
/// unit tests).
pub fn render_preview_into(
    source: &LinearRgbImage,
    scratch: &mut Vec<f32>,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    adjustments: &AdjustmentState,
) -> Vec<u8> {
    let post_step1 = apply_technical_stage(source, &adjustments.technical, None, true, true);
    let stage2_input = post_step1.as_ref().unwrap_or(source);
    render_post_step1_into(
        stage2_input,
        scratch,
        camera_wb,
        color_matrix,
        adjustments,
    )
}

/// Step 2 pipeline stage: converts camera-linear RGB into white-balanced
/// working linear Rec.709/sRGB, then applies exposure, dehaze, tone shaping,
/// and presence adjustments.
pub(crate) fn apply_normalization_stage(
    image: &mut LinearRgbImage,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    normalization: &NormalizationState,
) {
    // Camera-linear RGB -> white-balanced camera-linear RGB.
    let wb_multipliers = compute_white_balance_multipliers(
        camera_wb,
        normalization.wb_temperature,
        normalization.wb_tint,
    );
    apply_white_balance(image, wb_multipliers, None);

    // White-balanced camera-linear RGB -> working linear Rec.709/sRGB.
    apply_color_matrix(image, color_matrix);

    // Exposure + physical-space atmospheric dehaze in working linear RGB.
    apply_exposure_compensation(image, normalization.exposure_ev, None);
    apply_dehaze(image, normalization.dehaze, None);

    // Global tone shaping in working linear Rec.709/sRGB (HDR-preserving).
    apply_blacks(image, normalization.blacks, None);
    apply_whites(image, normalization.whites, None);
    apply_shadows(image, normalization.shadows, None);
    apply_highlights(image, normalization.highlights, None);
    apply_contrast(image, normalization.contrast, None);

    // Spatial presence / detail shaping (clarity, texture).
    apply_clarity(image, normalization.clarity, None);
    apply_texture(image, normalization.texture, None);
}

/// Step 3 pipeline stage: creative color grading in working linear Rec.709/sRGB.
pub(crate) fn apply_color_grading_stage(image: &mut LinearRgbImage, color: &ColorGradingState) {
    apply_vibrance(image, color.vibrance, None);
    apply_saturation(image, color.saturation, None);
}

/// Display conversion (final 8-bit step per AGENTS.md): encodes a linear
/// Rec.709/sRGB buffer to 8-bit sRGB for egui presentation. One byte per
/// channel, RGB packed, row-major. Input values outside `[0, 1]` are clamped.
pub fn encode_srgb_preview(image: &LinearRgbImage) -> Vec<u8> {
    let lut = srgb_lut();
    let scale = SRGB_LUT_STEPS as f32;
    let mut output = Vec::with_capacity(image.data.len());
    for &linear in &image.data {
        let clamped = if linear.is_finite() {
            linear.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let index = (clamped * scale + 0.5) as usize;
        output.push(lut[index.min(SRGB_LUT_STEPS)]);
    }
    output
}

fn srgb_lut() -> &'static [u8; SRGB_LUT_STEPS + 1] {
    static LUT: OnceLock<[u8; SRGB_LUT_STEPS + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0u8; SRGB_LUT_STEPS + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let linear = i as f32 / SRGB_LUT_STEPS as f32;
            *slot = linear_to_srgb_component(linear);
        }
        table
    })
}

/// Linear-light `[0, 1]` value to 8-bit sRGB, using the standard sRGB
/// transfer function (IEC 61966-2-1).
fn linear_to_srgb_component(linear: f32) -> u8 {
    let clamped = linear.clamp(0.0, 1.0);
    let encoded = if clamped <= 0.0031308 {
        clamped * 12.92
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0 + 0.5) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_transfer_endpoints() {
        assert_eq!(linear_to_srgb_component(0.0), 0);
        assert_eq!(linear_to_srgb_component(1.0), 255);
        assert_eq!(linear_to_srgb_component(-0.5), 0);
        assert_eq!(linear_to_srgb_component(2.0), 255);
    }

    #[test]
    fn srgb_transfer_is_continuous_at_segment_boundary() {
        let below = linear_to_srgb_component(0.0031308);
        let above = linear_to_srgb_component(0.0031309);
        assert!(above >= below);
        assert!(above - below <= 1);
    }

    #[test]
    fn srgb_lut_matches_exact_formula_within_one_lsb() {
        let samples: Vec<f32> = (0..=1000).map(|i| i as f32 / 1000.0).collect();
        let mut rgb = Vec::with_capacity(samples.len() * 3);
        for &v in &samples {
            rgb.extend_from_slice(&[v, v, v]);
        }
        let img = LinearRgbImage::new(samples.len(), 1, rgb).unwrap();
        let encoded = encode_srgb_preview(&img);

        let mut prev = 0u8;
        for (i, &v) in samples.iter().enumerate() {
            let lut_val = encoded[i * 3];
            let exact = linear_to_srgb_component(v);
            assert!(
                lut_val.abs_diff(exact) <= 1,
                "LUT mismatch at {v}: lut={lut_val}, exact={exact}"
            );
            assert!(lut_val >= prev, "LUT not monotonic at {v}");
            prev = lut_val;
        }
        assert_eq!(encoded[0], 0);
        assert_eq!(encoded[encoded.len() - 1], 255);
    }

    #[test]
    fn preview_is_one_byte_per_channel() {
        let image = LinearRgbImage::new(2, 1, vec![0.0, 0.5, 1.0, 1.0, 0.5, 0.0]).unwrap();
        let encoded = encode_srgb_preview(&image);
        assert_eq!(encoded.len(), 6);
        assert_eq!(encoded[0], 0);
        assert_eq!(encoded[2], 255);
    }

    #[test]
    fn render_preview_into_is_deterministic_and_reuses_scratch() {
        let source = LinearRgbImage::new(2, 1, vec![0.2, 0.3, 0.4, 0.8, 0.6, 0.3]).unwrap();
        let mut scratch = Vec::new();
        let adjustments = AdjustmentState {
            technical: TechnicalState::default(),
            normalization: NormalizationState {
                exposure_ev: 0.5,
                wb_temperature: 15.0,
                wb_tint: -5.0,
                contrast: 20.0,
                highlights: -25.0,
                shadows: 20.0,
                whites: 10.0,
                blacks: -5.0,
                texture: 15.0,
                clarity: 20.0,
                dehaze: 10.0,
            },
            color: ColorGradingState {
                vibrance: 15.0,
                saturation: 10.0,
            },
        };

        let first = render_preview_into(
            &source,
            &mut scratch,
            [1.8, 1.0, 1.4],
            &ColorMatrix::IDENTITY,
            &adjustments,
        );
        let capacity_after_first = scratch.capacity();
        assert_eq!(scratch.len(), source.data.len());

        let second = render_preview_into(
            &source,
            &mut scratch,
            [1.8, 1.0, 1.4],
            &ColorMatrix::IDENTITY,
            &adjustments,
        );
        assert_eq!(first, second);
        assert_eq!(scratch.capacity(), capacity_after_first);
    }

    #[test]
    fn neutral_color_grading_stage_is_noop() {
        let mut working = LinearRgbImage::new(2, 1, vec![0.2, 0.4, 0.6, 0.7, 0.3, 0.1]).unwrap();
        let before = working.data.clone();
        apply_color_grading_stage(&mut working, &ColorGradingState::default());
        assert_eq!(working.data, before);
    }
}

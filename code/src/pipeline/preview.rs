//! Ordered preview rendering and 8-bit sRGB display encoding.
//!
//! Color-space transitions (AGENTS.md "Color Space Handling"):
//!
//! ```text
//! camera-linear RGB (f32, from LibRaw; no WB, no matrix, linear gamma)
//!   -> white balance (channel multipliers: normalized cam_mul * temp/tint)
//!   -> camera -> working color space (swappable 3x3 ColorMatrix -> linear Rec.709/sRGB)
//!   -> exposure (linear gain 2^EV)
//!   -> dehaze (atmospheric veil removal/addition in linear light)
//!   -> tone shaping (blacks, whites, shadows, highlights, contrast)
//!   -> presence / local contrast (clarity, texture)
//!   -> color shaping (vibrance, saturation)
//!   -> sRGB display output (IEC 61966-2-1 transfer, 8-bit)
//! ```

use std::sync::OnceLock;

use crate::core::sidecar::AdjustmentState;
use crate::pipeline::color::{
    apply_color_matrix, apply_saturation, apply_vibrance, apply_white_balance,
    compute_white_balance_multipliers, ColorMatrix,
};
use crate::pipeline::detail::{apply_clarity, apply_dehaze, apply_texture};
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::tone::{
    apply_blacks, apply_contrast, apply_exposure_compensation, apply_highlights, apply_shadows,
    apply_whites,
};

/// LUT resolution for fast linear->sRGB display encoding.
/// 16384 steps cover `[0.0, 1.0]` with max error <= 1 LSB (exact at endpoints).
const SRGB_LUT_STEPS: usize = 16384;

/// Runs the full non-destructive Phase 2 adjustment pipeline from an immutable
/// camera-linear `source` into a caller-owned `scratch` buffer (reused across
/// slider updates to avoid heap churn), returning packed 8-bit sRGB display
/// bytes (`width * height * 3`).
pub fn render_preview_into(
    source: &LinearRgbImage,
    scratch: &mut Vec<f32>,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    adjustments: &AdjustmentState,
) -> Vec<u8> {
    scratch.clear();
    scratch.extend_from_slice(&source.data);

    let mut working = LinearRgbImage {
        width: source.width,
        height: source.height,
        data: std::mem::take(scratch),
    };

    // 1. Camera-linear RGB -> white-balanced camera-linear RGB.
    let wb_multipliers = compute_white_balance_multipliers(
        camera_wb,
        adjustments.wb_temperature,
        adjustments.wb_tint,
    );
    apply_white_balance(&mut working, wb_multipliers, None);

    // 2. White-balanced camera-linear RGB -> working linear Rec.709/sRGB.
    apply_color_matrix(&mut working, color_matrix);

    // 3. Exposure + physical-space atmospheric dehaze in working linear RGB.
    apply_exposure_compensation(&mut working, adjustments.exposure_ev, None);
    apply_dehaze(&mut working, adjustments.dehaze, None);

    // 4. Global tone shaping in working linear Rec.709/sRGB (HDR-preserving).
    apply_blacks(&mut working, adjustments.blacks, None);
    apply_whites(&mut working, adjustments.whites, None);
    apply_shadows(&mut working, adjustments.shadows, None);
    apply_highlights(&mut working, adjustments.highlights, None);
    apply_contrast(&mut working, adjustments.contrast, None);

    // 5. Spatial presence / detail shaping (clarity, texture).
    apply_clarity(&mut working, adjustments.clarity, None);
    apply_texture(&mut working, adjustments.texture, None);

    // 6. Color adjustments in working linear Rec.709/sRGB.
    apply_vibrance(&mut working, adjustments.vibrance, None);
    apply_saturation(&mut working, adjustments.saturation, None);

    // 7. Final display conversion (working linear Rec.709/sRGB -> 8-bit sRGB).
    let rgb8 = encode_srgb_preview(&working);

    // Return the allocation to the caller for reuse on the next render.
    *scratch = working.data;
    rgb8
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
            exposure_ev: 0.5,
            wb_temperature: 15.0,
            wb_tint: -5.0,
            contrast: 20.0,
            saturation: 10.0,
            vibrance: 15.0,
            highlights: -25.0,
            shadows: 20.0,
            whites: 10.0,
            blacks: -5.0,
            texture: 15.0,
            clarity: 20.0,
            dehaze: 10.0,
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
}

//! Phase 1 preview rendering stages.
//!
//! Color-space transitions (AGENTS.md "Color Space Handling"):
//!
//! ```text
//! camera-linear RGB (f32, from LibRaw; no WB, no matrix, linear gamma)
//!   -> white balance (channel multipliers, as-shot cam_mul)
//!   -> sRGB display output (linear -> sRGB transfer, 8-bit)
//! ```
//!
//! No camera->working color matrix is applied yet: LibRaw's built-in matrix
//! tables proved incomplete (no Nikon Z 8 entry; Phase 0 spike), so LowLab
//! will own matrix application as an explicit stage in the Phase 2
//! adjustment pipeline.

use crate::pipeline::image::LinearRgbImage;

/// Normalizes raw as-shot WB multipliers (LibRaw `cam_mul`, RGB) for
/// headroom-preserving application: the largest channel becomes 1.0, so no
/// channel is amplified past the recorded highlight range. Brightness
/// recovery is the exposure stage's job (Phase 2).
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

/// Applies channel-level white-balance multipliers in place.
///
/// In-place processing with explicit ownership: the caller hands over the
/// only mutable reference (AGENTS.md pipeline rules). After this stage the
/// buffer's color space is white-balanced camera-linear RGB.
pub fn apply_white_balance(image: &mut LinearRgbImage, multipliers: [f32; 3]) {
    for pixel in image.data.chunks_exact_mut(3) {
        pixel[0] *= multipliers[0];
        pixel[1] *= multipliers[1];
        pixel[2] *= multipliers[2];
    }
}

/// Display conversion (final 8-bit step per AGENTS.md): encodes a linear
/// RGB buffer to sRGB for egui presentation. One byte per channel, RGB
/// packed, row-major. Input values outside [0, 1] are clamped.
pub fn encode_srgb_preview(image: &LinearRgbImage) -> Vec<u8> {
    let mut output = Vec::with_capacity(image.data.len());
    for &linear in &image.data {
        output.push(linear_to_srgb_component(linear));
    }
    output
}

/// Linear-light [0, 1] value to 8-bit sRGB, using the standard sRGB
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
    fn applies_multipliers_per_channel() {
        let mut image = LinearRgbImage::new(2, 1, vec![0.5, 0.4, 0.2, 1.0, 0.0, 0.1]).unwrap();
        apply_white_balance(&mut image, [1.0, 0.5, 2.0]);
        assert_eq!(image.data, vec![0.5, 0.2, 0.4, 1.0, 0.0, 0.2]);
    }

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
    fn srgb_transfer_is_monotonic() {
        let mut previous = 0u8;
        for step in 0..=100u8 {
            let value = f32::from(step) / 100.0;
            let encoded = linear_to_srgb_component(value);
            assert!(encoded >= previous, "not monotonic at {value}");
            previous = encoded;
        }
    }

    #[test]
    fn preview_is_one_byte_per_channel() {
        let image = LinearRgbImage::new(2, 1, vec![0.0, 0.5, 1.0, 1.0, 0.5, 0.0]).unwrap();
        let encoded = encode_srgb_preview(&image);
        assert_eq!(encoded.len(), 6);
        assert_eq!(encoded[0], 0);
        assert_eq!(encoded[2], 255);
    }
}

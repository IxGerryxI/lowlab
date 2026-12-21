//! Pure-Rust Exposure / HDR Radiance Merging & Deghosting in camera-linear
//! `f32` RGB.
//!
//! Because LowLab decodes RAWs (and Linear DNGs) directly into camera-linear
//! light, pixel values are already proportional to physical scene radiance — no
//! JPEG camera-response-function (CRF) recovery is needed.
//!
//! - **Streaming O(1) peak RAM:** [`HdrAccumulator`] holds only the reference
//!   frame + running weighted sum/weight buffers and absorbs one aligned
//!   full-resolution frame at a time.
//! - **Chained re-stacking:** Detects floating-point HDR inputs (`max > 1.05`,
//!   e.g. already-stacked Linear DNGs) so unclipped HDR values above `1.0` are
//!   not mistakenly treated as sensor saturation.
//! - **Deghosting:** Compares exposure-normalized radiance against the
//!   reference frame and outputs a per-pixel `ghost_mask` (`u8`) for the Stack
//!   modal's diagnostic overlay.

use crate::pipeline::color::{apply_color_matrix, apply_white_balance, linear_luminance, normalize_white_balance_multipliers, ColorMatrix};
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::parallel::for_each_pixel_chunk_mut;
use crate::pipeline::preview::encode_srgb_preview;

/// Strength of moving-subject deghosting during HDR radiance merging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeghostStrength {
    Off,
    #[default]
    Low,
    Medium,
    High,
}

impl DeghostStrength {
    pub const ALL: [Self; 4] = [Self::Off, Self::Low, Self::Medium, Self::High];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Med",
            Self::High => "High",
        }
    }

    fn log_threshold(self) -> f32 {
        match self {
            Self::Off => f32::INFINITY,
            Self::Low => 0.55,
            Self::Medium => 0.35,
            Self::High => 0.20,
        }
    }
}

/// Estimates relative exposure ratios `ratio[i] = exposure[i] / exposure[ref]`
/// (so `frame[i] / ratio[i]` maps every frame into `ref`'s linear radiance
/// scale).
///
/// Seeds from EXIF `EV_100` (`ratio = 2^(ev_ref - ev_i)`), then refines via
/// robust median on mutually unclipped midtone pixels so manual lenses or minor
/// shutter tolerances stay seamless.
pub fn estimate_exposure_ratios(
    frames: &[LinearRgbImage],
    ref_idx: usize,
    exif_evs: &[Option<f32>],
) -> Vec<f32> {
    let n = frames.len();
    if n == 0 {
        return Vec::new();
    }
    let ref_idx = ref_idx.min(n - 1);
    let ref_frame = &frames[ref_idx];
    let ref_ev = exif_evs.get(ref_idx).copied().flatten();
    let mut ratios = vec![1.0_f32; n];

    for (i, frame) in frames.iter().enumerate() {
        if i == ref_idx {
            ratios[i] = 1.0;
            continue;
        }
        let exif_seed = match (ref_ev, exif_evs.get(i).copied().flatten()) {
            (Some(er), Some(ei)) => {
                let r = 2.0_f32.powf((er - ei).clamp(-10.0, 10.0));
                r.is_finite().then_some(r)
            }
            _ => None,
        };

        if let Some(measured) = measure_median_ratio(ref_frame, frame) {
            ratios[i] = measured;
        } else if let Some(seed) = exif_seed {
            ratios[i] = seed;
        } else {
            ratios[i] = 1.0;
        }
    }
    ratios
}

fn measure_median_ratio(reference: &LinearRgbImage, other: &LinearRgbImage) -> Option<f32> {
    let pixel_count = reference.width * reference.height;
    if pixel_count == 0 || reference.width != other.width || reference.height != other.height {
        return None;
    }
    let stride = (pixel_count / 8192).max(1);
    let mut samples = Vec::with_capacity(8192.min(pixel_count));

    let mut p = 0usize;
    while p < pixel_count {
        let idx = p * 3;
        let yr = linear_luminance(
            reference.data[idx],
            reference.data[idx + 1],
            reference.data[idx + 2],
        );
        let yo = linear_luminance(other.data[idx], other.data[idx + 1], other.data[idx + 2]);
        if yr.is_finite()
            && yo.is_finite()
            && (0.04..=0.82).contains(&yr)
            && (0.04..=0.82).contains(&yo)
        {
            samples.push(yo / yr);
        }
        p += stride;
    }

    if samples.len() < 64 {
        return None;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let med = samples[samples.len() / 2];
    (med.is_finite() && med > 1e-4 && med < 1e4).then_some(med)
}

/// Streaming O(1)-RAM camera-linear HDR radiance accumulator with deghosting.
pub struct HdrAccumulator {
    width: usize,
    height: usize,
    deghost: DeghostStrength,
    ref_is_hdr_float: bool,
    ref_luma: Vec<f32>,
    ref_rgb: Vec<f32>,
    num: Vec<f32>,
    den: Vec<f32>,
    ghost_mask: Vec<u8>,
}

impl HdrAccumulator {
    pub fn new(reference: &LinearRgbImage, deghost: DeghostStrength) -> Self {
        let pixels = reference.width * reference.height;
        let mut ref_luma = Vec::with_capacity(pixels);
        let mut max_val = 0.0_f32;
        for px in reference.data.as_chunks::<3>().0 {
            let r = px[0].max(0.0);
            let g = px[1].max(0.0);
            let b = px[2].max(0.0);
            max_val = max_val.max(r).max(g).max(b);
            ref_luma.push(linear_luminance(r, g, b));
        }
        let ref_is_hdr_float = max_val > 1.05;

        Self {
            width: reference.width,
            height: reference.height,
            deghost,
            ref_is_hdr_float,
            ref_luma,
            ref_rgb: reference.data.clone(),
            num: vec![0.0_f32; pixels * 3],
            den: vec![0.0_f32; pixels],
            ghost_mask: vec![0u8; pixels],
        }
    }

    /// Accumulates one aligned camera-linear frame into the HDR merge.
    pub fn push_frame(
        &mut self,
        frame: &LinearRgbImage,
        exposure_ratio: f32,
        is_reference: bool,
    ) {
        if frame.width != self.width
            || frame.height != self.height
            || !exposure_ratio.is_finite()
            || exposure_ratio <= 0.0
        {
            return;
        }
        let inv_ratio = 1.0 / exposure_ratio;

        // Detect whether this input is already a floating-point HDR Linear DNG
        // (values > 1.05) so we do not discard its unclipped highlights.
        let frame_max = frame
            .data
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .fold(0.0_f32, f32::max);
        let frame_is_hdr_float = frame_max > 1.05;

        let deghost_thresh = self.deghost.log_threshold();
        let do_deghost = !is_reference && self.deghost != DeghostStrength::Off;
        let feather = 0.20_f32;

        // Photon-SNR bonus: longer exposures carry higher signal-to-noise in
        // shadows, clamped to avoid starving normal exposures.
        let snr_gain = exposure_ratio.clamp(0.1, 16.0);

        let pixels = self.width * self.height;
        for p in 0..pixels {
            let idx = p * 3;
            let r = frame.data[idx].max(0.0);
            let g = frame.data[idx + 1].max(0.0);
            let b = frame.data[idx + 2].max(0.0);
            if !r.is_finite() || !g.is_finite() || !b.is_finite() {
                continue;
            }
            let max_c = r.max(g).max(b);
            let y = linear_luminance(r, g, b);

            let mut w = hdr_confidence_weight(max_c, y, snr_gain, frame_is_hdr_float);
            if w <= 0.0 {
                continue;
            }

            let rad_r = r * inv_ratio;
            let rad_g = g * inv_ratio;
            let rad_b = b * inv_ratio;

            if do_deghost {
                let ref_y = self.ref_luma[p];
                let ref_reliable = ref_y > 0.005 && (self.ref_is_hdr_float || ref_y < 0.90);
                if ref_reliable {
                    let est_y = y * inv_ratio;
                    let diff = ((est_y + 0.015) / (ref_y + 0.015)).ln().abs();
                    if diff > deghost_thresh {
                        let t = ((diff - deghost_thresh) / feather).clamp(0.0, 1.0);
                        let keep = 1.0 - t * t * (3.0 - 2.0 * t);
                        w *= keep;
                        let mask_u8 = (t * 255.0 + 0.5) as u8;
                        if mask_u8 > self.ghost_mask[p] {
                            self.ghost_mask[p] = mask_u8;
                        }
                    }
                }
            }

            if w > 0.0 {
                self.num[idx] += w * rad_r;
                self.num[idx + 1] += w * rad_g;
                self.num[idx + 2] += w * rad_b;
                self.den[p] += w;
            }
        }
    }

    /// Finalizes the merged unbounded camera-linear `f32` HDR image and returns
    /// `(merged_image, ghost_mask_u8)`.
    pub fn finish(self) -> (LinearRgbImage, Vec<u8>) {
        let pixels = self.width * self.height;
        let mut out = vec![0.0_f32; pixels * 3];
        for p in 0..pixels {
            let idx = p * 3;
            let d = self.den[p];
            if d > 1e-8 {
                let inv = 1.0 / d;
                out[idx] = (self.num[idx] * inv).max(0.0);
                out[idx + 1] = (self.num[idx + 1] * inv).max(0.0);
                out[idx + 2] = (self.num[idx + 2] * inv).max(0.0);
            } else {
                // All brackets clipped or excluded at this pixel: fall back to
                // the reference frame cleanly.
                out[idx] = self.ref_rgb[idx].max(0.0);
                out[idx + 1] = self.ref_rgb[idx + 1].max(0.0);
                out[idx + 2] = self.ref_rgb[idx + 2].max(0.0);
            }
        }
        (
            LinearRgbImage {
                width: self.width,
                height: self.height,
                data: out,
            },
            self.ghost_mask,
        )
    }
}

#[inline]
fn hdr_confidence_weight(max_c: f32, luma: f32, snr_gain: f32, is_hdr_float: bool) -> f32 {
    // Smooth highlight saturation cutoff for standard [0, 1] camera RAWs.
    let hi = if is_hdr_float {
        1.0
    } else if max_c >= 0.96 {
        0.0
    } else if max_c > 0.80 {
        let t = (0.96 - max_c) / 0.16;
        t * t * (3.0 - 2.0 * t)
    } else {
        1.0
    };
    if hi <= 0.0 {
        return 0.0;
    }

    // Smooth dark-floor taper so noisy underexposed shadows defer to brighter
    // brackets while still contributing if every bracket is dark.
    let lo = (luma / 0.04).clamp(0.02, 1.0);
    hi * lo * snr_gain
}

/// Convenience helper for merging an in-memory slice of aligned preview frames.
pub fn merge_hdr_frames(
    frames: &[LinearRgbImage],
    ref_idx: usize,
    ratios: &[f32],
    deghost: DeghostStrength,
) -> Option<(LinearRgbImage, Vec<u8>)> {
    if frames.is_empty() || frames.len() != ratios.len() {
        return None;
    }
    let ref_idx = ref_idx.min(frames.len() - 1);
    let mut acc = HdrAccumulator::new(&frames[ref_idx], deghost);
    for (i, frame) in frames.iter().enumerate() {
        acc.push_frame(frame, ratios[i], i == ref_idx);
    }
    Some(acc.finish())
}

/// Renders an 8-bit sRGB preview for the Stack modal (never modifies the saved
/// Linear DNG): applies camera WB + color matrix, preview-only exposure offset,
/// and optional smooth HDR auto-tone rolloff so highlight headroom > 1.0 is
/// immediately visible.
pub fn render_stack_preview_srgb(
    image: &LinearRgbImage,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    preview_ev: f32,
    auto_tone: bool,
) -> Vec<u8> {
    let mut working = image.clone();
    let wb = normalize_white_balance_multipliers(camera_wb);
    apply_white_balance(&mut working, wb, None);
    apply_color_matrix(&mut working, color_matrix);

    let gain = if preview_ev.is_finite() && preview_ev != 0.0 {
        2.0_f32.powf(preview_ev.clamp(-5.0, 5.0))
    } else {
        1.0
    };

    if auto_tone || (gain - 1.0).abs() > 1e-5 {
        for_each_pixel_chunk_mut(&mut working.data, None, |pixels, _| {
            for px in pixels {
                let r = px[0].max(0.0) * gain;
                let g = px[1].max(0.0) * gain;
                let b = px[2].max(0.0) * gain;
                if auto_tone {
                    let y = linear_luminance(r, g, b);
                    if y > 0.72 {
                        let excess = y - 0.72;
                        let mapped = 0.72 + 0.28 * (excess / (excess + 0.85));
                        let scale = mapped / y;
                        px[0] = r * scale;
                        px[1] = g * scale;
                        px[2] = b * scale;
                    } else {
                        px[0] = r;
                        px[1] = g;
                        px[2] = b;
                    }
                } else {
                    px[0] = r;
                    px[1] = g;
                    px[2] = b;
                }
            }
        });
    }

    encode_srgb_preview(&working)
}

/// Overlays a translucent ruby-lith tint onto `base_rgb8` wherever `ghost_mask`
/// (`0..=255`) is non-zero (for the Stack modal's `Ghost Mask` view).
pub fn blend_ghost_mask_overlay(base_rgb8: &[u8], ghost_mask: &[u8]) -> Vec<u8> {
    let mut out = base_rgb8.to_vec();
    for (px, &m) in out.as_chunks_mut::<3>().0.iter_mut().zip(ghost_mask.iter()) {
        if m == 0 {
            continue;
        }
        let a = (f32::from(m) / 255.0) * 0.65;
        let inv = 1.0 - a;
        px[0] = (f32::from(px[0]) * inv + 235.0 * a) as u8;
        px[1] = (f32::from(px[1]) * inv + 45.0 * a) as u8;
        px[2] = (f32::from(px[2]) * inv + 65.0 * a) as u8;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_merge_recovers_unbounded_radiance_across_three_brackets() {
        // True scene spans 0.02 (shadow) through 6.0 (HDR highlight).
        let w = 24;
        let h = 8;
        let mut true_scene = Vec::with_capacity(w * h * 3);
        for _y in 0..h {
            for x in 0..w {
                let rad = 0.02 + (x as f32 / (w - 1) as f32) * 5.98;
                true_scene.extend_from_slice(&[rad, rad * 0.85, rad * 0.7]);
            }
        }
        // Brackets: -3 EV (0.125x), 0 EV (1.0x), +2 EV (4.0x), sensor-clipped at 1.0.
        let ratios = [0.125_f32, 1.0, 4.0];
        let frames: Vec<LinearRgbImage> = ratios
            .iter()
            .map(|&r| {
                let data = true_scene.iter().map(|&v| (v * r).min(1.0)).collect();
                LinearRgbImage::new(w, h, data).unwrap()
            })
            .collect();

        let (merged, _) = merge_hdr_frames(&frames, 1, &ratios, DeghostStrength::Off).unwrap();
        // Right-most highlight pixel (true radiance = 6.0) is recovered well above 1.0!
        let hi_idx = (w - 1) * 3;
        assert!(
            (merged.data[hi_idx] - 6.0).abs() < 0.15,
            "expected recovered HDR radiance ~6.0, got {}",
            merged.data[hi_idx]
        );
        // Shadow pixel (0.02) stays accurate.
        assert!((merged.data[0] - 0.02).abs() < 0.005);
    }

    #[test]
    fn deghosting_suppresses_moving_object_and_marks_ghost_mask() {
        let w = 16;
        let h = 16;
        let ref_frame = LinearRgbImage::new(w, h, vec![0.30; w * h * 3]).unwrap();
        let mut moving_frame = LinearRgbImage::new(w, h, vec![0.60; w * h * 3]).unwrap();
        // Inject a dark moving object into the center of the +1 EV frame.
        for y in 4..12 {
            for x in 4..12 {
                let idx = (y * w + x) * 3;
                moving_frame.data[idx] = 0.05;
                moving_frame.data[idx + 1] = 0.05;
                moving_frame.data[idx + 2] = 0.05;
            }
        }

        let (merged, mask) = merge_hdr_frames(
            &[ref_frame, moving_frame],
            0,
            &[1.0, 2.0],
            DeghostStrength::Medium,
        )
        .unwrap();

        let center = (8 * w + 8) * 3;
        assert!(
            (merged.data[center] - 0.30).abs() < 0.02,
            "moving object leaked into deghosted pixel: {}",
            merged.data[center]
        );
        assert!(mask[8 * w + 8] > 200, "expected ghost mask to flag moving region");
        assert_eq!(mask[0], 0, "static corner should not be flagged");
    }
}

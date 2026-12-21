//! Step 1d — Non-destructive scanned film negative optical-density inversion.
//!
//! Physics-based inversion (Beer-Lambert / Hurter-Driffield):
//!
//! 1. Normalize camera-linear transmittance `T` by the clear film base / orange
//!    mask `T_base` (`t_c = T_c / T_base_c`). Division in linear light cancels
//!    both the C-41 orange mask and the scanning backlight tint multiplicatively.
//! 2. Compute optical density above film base: `D_c = -log10(t_c)`.
//! 3. Map `[d_min, d_max]` into positive perceptual density
//!    `u_c = max((D_c - d_min) / (d_max - d_min), 0.0)` and apply contrast
//!    `gamma` (`u_c^gamma`), preserving HDR headroom above `1.0`.
//! 4. Convert perceptual density into working linear Rec.709/sRGB light via
//!    `srgb_to_linear_fast`, so Steps 2–5 (`Exposure & WB`, `Color Grading`,
//!    `Masks`, `Effects`) behave identically to a normal positive RAW.
//!
//! Color-space transition:
//! `camera-linear transmittance RGB (f32) -> positive working-linear RGB (f32)`.

use crate::core::sidecar::{
    FilmType, NegativeInversionState, NEGATIVE_BASE_MAX, NEGATIVE_BASE_MIN, NEGATIVE_D_MAX_MAX,
    NEGATIVE_D_MAX_MIN, NEGATIVE_D_MIN_MAX, NEGATIVE_D_MIN_MIN, NEGATIVE_GAMMA_MAX,
    NEGATIVE_GAMMA_MIN,
};
use crate::pipeline::color::linear_luminance;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::parallel::{for_each_pixel_chunk_mut, srgb_to_linear_fast};

/// Minimum relative transmittance floor to prevent `log10(0)` blow-up on
/// zero/dead pixels (`1e-4` corresponds to optical density `4.0`).
const MIN_RELATIVE_TRANSMITTANCE: f32 = 1e-4;

/// Maximum perceptual density before converting back to linear light so extreme
/// dead-black negative pixels stay finite while preserving HDR highlight room.
const MAX_POSITIVE_PERCEPTUAL: f32 = 2.5;

/// Result of automatic negative frame analysis (film base + density span).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NegativeAnalysis {
    pub film_base_rgb: [f32; 3],
    pub d_min: f32,
    pub d_max: f32,
}

/// Applies optical-density negative inversion in place when `state.enabled` is
/// true. Exact no-op when disabled.
pub fn apply_negative_inversion(image: &mut LinearRgbImage, state: &NegativeInversionState) {
    if !state.enabled || image.width == 0 || image.height == 0 {
        return;
    }

    let base = sanitize_film_base(state.film_base_rgb.unwrap_or([1.0, 1.0, 1.0]));
    let inv_base = [1.0 / base[0], 1.0 / base[1], 1.0 / base[2]];

    let d_min = if state.d_min.is_finite() {
        state.d_min.clamp(NEGATIVE_D_MIN_MIN, NEGATIVE_D_MIN_MAX)
    } else {
        0.0
    };
    let d_max = if state.d_max.is_finite() {
        state.d_max.clamp(NEGATIVE_D_MAX_MIN, NEGATIVE_D_MAX_MAX)
    } else {
        1.8
    };
    let span = (d_max - d_min).max(0.05);
    let inv_span = 1.0 / span;
    let gamma = if state.gamma.is_finite() {
        state.gamma.clamp(NEGATIVE_GAMMA_MIN, NEGATIVE_GAMMA_MAX)
    } else {
        1.0
    };
    let bw = state.film_type == FilmType::BlackAndWhite;

    for_each_pixel_chunk_mut(&mut image.data, None, |pixels, _| {
        if bw {
            for pixel in pixels {
                let r = finite_non_neg(pixel[0]) * inv_base[0];
                let g = finite_non_neg(pixel[1]) * inv_base[1];
                let b = finite_non_neg(pixel[2]) * inv_base[2];
                let t = linear_luminance(r, g, b).clamp(MIN_RELATIVE_TRANSMITTANCE, 1.0);
                let density = -t.log10();
                let positive = density_to_linear(density, d_min, inv_span, gamma);
                pixel[0] = positive;
                pixel[1] = positive;
                pixel[2] = positive;
            }
        } else {
            for pixel in pixels {
                let tr = (finite_non_neg(pixel[0]) * inv_base[0])
                    .clamp(MIN_RELATIVE_TRANSMITTANCE, 1.0);
                let tg = (finite_non_neg(pixel[1]) * inv_base[1])
                    .clamp(MIN_RELATIVE_TRANSMITTANCE, 1.0);
                let tb = (finite_non_neg(pixel[2]) * inv_base[2])
                    .clamp(MIN_RELATIVE_TRANSMITTANCE, 1.0);
                pixel[0] = density_to_linear(-tr.log10(), d_min, inv_span, gamma);
                pixel[1] = density_to_linear(-tg.log10(), d_min, inv_span, gamma);
                pixel[2] = density_to_linear(-tb.log10(), d_min, inv_span, gamma);
            }
        }
    });
}

#[inline]
fn density_to_linear(density: f32, d_min: f32, inv_span: f32, gamma: f32) -> f32 {
    let u = ((density - d_min) * inv_span).clamp(0.0, MAX_POSITIVE_PERCEPTUAL);
    if u <= 0.0 {
        return 0.0;
    }
    let shaped = if (gamma - 1.0).abs() <= 1e-5 {
        u
    } else {
        u.powf(gamma)
    };
    srgb_to_linear_fast(shaped)
}

#[inline]
fn finite_non_neg(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

fn sanitize_film_base(base: [f32; 3]) -> [f32; 3] {
    let sanitize = |v: f32| {
        if v.is_finite() && v > 0.0 {
            v.clamp(NEGATIVE_BASE_MIN, NEGATIVE_BASE_MAX)
        } else {
            1.0
        }
    };
    [sanitize(base[0]), sanitize(base[1]), sanitize(base[2])]
}

/// Samples a `(2 * half_window + 1)^2` pre-inversion camera-linear patch around
/// `(norm_x, norm_y)` using a 20% per-channel trimmed mean to reject dust and
/// hot pixels. Returns clamped `[R, G, B]` film-base transmittance.
pub fn sample_film_base_from_linear(
    image: &LinearRgbImage,
    norm_x: f32,
    norm_y: f32,
    half_window: usize,
) -> Option<[f32; 3]> {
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
    Some(sanitize_film_base(sampled))
}

/// Automatically estimates film base (`film_base_rgb`) and density dynamic
/// range (`d_min`, `d_max`) from a pre-inversion camera-linear negative scan.
///
/// Subsamples deterministically across the inner 90% of the frame (avoiding
/// black plastic film holders on the extreme outer edges) so analysis finishes
/// in `< 5 ms` even on `2048 px` preview buffers.
pub fn analyze_negative_from_linear(image: &LinearRgbImage) -> Option<NegativeAnalysis> {
    if image.width == 0 || image.height == 0 {
        return None;
    }

    let margin_x = if image.width >= 20 {
        image.width / 20
    } else {
        0
    };
    let margin_y = if image.height >= 20 {
        image.height / 20
    } else {
        0
    };
    let x0 = margin_x;
    let x1 = image.width.saturating_sub(margin_x).max(x0 + 1);
    let y0 = margin_y;
    let y1 = image.height.saturating_sub(margin_y).max(y0 + 1);

    let region_w = x1 - x0;
    let region_h = y1 - y0;
    let region_pixels = region_w * region_h;
    // Target ~16k deterministic samples for fast sorting & stable percentiles.
    let stride = ((region_pixels as f32 / 16_384.0).sqrt().floor() as usize).max(1);

    let cap = (region_w.div_ceil(stride)) * (region_h.div_ceil(stride));
    let mut rs = Vec::with_capacity(cap);
    let mut gs = Vec::with_capacity(cap);
    let mut bs = Vec::with_capacity(cap);

    let mut y = y0;
    while y < y1 {
        let row = y * image.width;
        let mut x = x0;
        while x < x1 {
            let idx = (row + x) * 3;
            let r = image.data[idx];
            let g = image.data[idx + 1];
            let b = image.data[idx + 2];
            if r.is_finite() && g.is_finite() && b.is_finite() {
                let r = r.max(0.0);
                let g = g.max(0.0);
                let b = b.max(0.0);
                // Ignore pure-black film holder masks / dead borders when
                // estimating film transmittance.
                if r + g + b > 1e-4 {
                    rs.push(r);
                    gs.push(g);
                    bs.push(b);
                }
            }
            x += stride;
        }
        y += stride;
    }

    if rs.is_empty() {
        return None;
    }

    // 98.5th percentile per channel estimates the clearest film-base
    // transmittance while rejecting specular pinholes / dust holes.
    let film_base_rgb = sanitize_film_base([
        percentile_value(&mut rs.clone(), 0.985),
        percentile_value(&mut gs.clone(), 0.985),
        percentile_value(&mut bs.clone(), 0.985),
    ]);

    let inv_base = [
        1.0 / film_base_rgb[0],
        1.0 / film_base_rgb[1],
        1.0 / film_base_rgb[2],
    ];
    let mut densities = Vec::with_capacity(rs.len());
    for i in 0..rs.len() {
        let tr = (rs[i] * inv_base[0]).clamp(MIN_RELATIVE_TRANSMITTANCE, 1.0);
        let tg = (gs[i] * inv_base[1]).clamp(MIN_RELATIVE_TRANSMITTANCE, 1.0);
        let tb = (bs[i] * inv_base[2]).clamp(MIN_RELATIVE_TRANSMITTANCE, 1.0);
        let lum_t = linear_luminance(tr, tg, tb).clamp(MIN_RELATIVE_TRANSMITTANCE, 1.0);
        densities.push(-lum_t.log10());
    }

    let d_min = percentile_value(&mut densities, 0.01)
        .clamp(NEGATIVE_D_MIN_MIN, NEGATIVE_D_MIN_MAX);
    let raw_d_max = percentile_value(&mut densities, 0.995);
    let d_max = raw_d_max
        .max(d_min + 0.35)
        .clamp(NEGATIVE_D_MAX_MIN, NEGATIVE_D_MAX_MAX);

    Some(NegativeAnalysis {
        film_base_rgb,
        d_min: (d_min * 100.0).round() / 100.0,
        d_max: (d_max * 100.0).round() / 100.0,
    })
}

fn trimmed_mean(values: &mut [f32]) -> f32 {
    values.sort_by(|a, b| a.total_cmp(b));
    let n = values.len();
    let trim = if n >= 5 { n / 5 } else { 0 };
    let slice = &values[trim..(n - trim)];
    let sum: f32 = slice.iter().copied().sum();
    sum / (slice.len().max(1) as f32)
}

fn percentile_value(values: &mut [f32], quantile: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let q = quantile.clamp(0.0, 1.0);
    let idx = ((values.len() - 1) as f32 * q).round() as usize;
    values[idx.min(values.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_negative_inversion_is_exact_noop() {
        let orig = LinearRgbImage::new(2, 1, vec![0.8, 0.4, 0.2, 0.1, 0.05, 0.02]).unwrap();
        let mut img = orig.clone();
        apply_negative_inversion(&mut img, &NegativeInversionState::default());
        assert_eq!(img.data, orig.data);
    }

    #[test]
    fn orange_mask_cancels_cleanly_to_neutral_positive_ramp() {
        // Synthetic C-41 orange film base: R=0.80, G=0.40, B=0.20.
        let base = [0.80_f32, 0.40, 0.20];
        // Four neutral exposures at densities D = 0.0, 0.6, 1.2, 1.8.
        let densities = [0.0_f32, 0.6, 1.2, 1.8];
        let mut data = Vec::with_capacity(densities.len() * 3);
        for d in densities {
            let factor = 10.0_f32.powf(-d);
            data.extend_from_slice(&[base[0] * factor, base[1] * factor, base[2] * factor]);
        }
        let mut img = LinearRgbImage::new(densities.len(), 1, data).unwrap();
        let state = NegativeInversionState {
            enabled: true,
            film_type: FilmType::ColorNegative,
            film_base_rgb: Some(base),
            d_min: 0.0,
            d_max: 1.8,
            gamma: 1.0,
        };
        apply_negative_inversion(&mut img, &state);

        // Clear film base (D=0) maps to pure black (0, 0, 0).
        assert!(img.data[0] < 1e-5 && img.data[1] < 1e-5 && img.data[2] < 1e-5);
        // Densest step (D=1.8) maps to pure white (1, 1, 1).
        let last = (densities.len() - 1) * 3;
        assert!((img.data[last] - 1.0).abs() < 1e-3);
        assert!((img.data[last + 1] - 1.0).abs() < 1e-3);
        assert!((img.data[last + 2] - 1.0).abs() < 1e-3);

        // Every step is strictly neutral (R == G == B) and strictly monotonic.
        let mut prev = -1.0_f32;
        for px in img.data.as_chunks::<3>().0 {
            assert!((px[0] - px[1]).abs() < 1e-4, "non-neutral R/G: {px:?}");
            assert!((px[1] - px[2]).abs() < 1e-4, "non-neutral G/B: {px:?}");
            assert!(px[0] > prev, "non-monotonic positive ramp: {} <= {prev}", px[0]);
            prev = px[0];
        }
    }

    #[test]
    fn bw_film_type_outputs_exact_monochrome_even_with_color_cast() {
        let mut img = LinearRgbImage::new(2, 1, vec![0.40, 0.25, 0.10, 0.08, 0.15, 0.04]).unwrap();
        let state = NegativeInversionState {
            enabled: true,
            film_type: FilmType::BlackAndWhite,
            film_base_rgb: Some([0.8, 0.75, 0.7]),
            d_min: 0.0,
            d_max: 1.5,
            gamma: 1.0,
        };
        apply_negative_inversion(&mut img, &state);
        for px in img.data.as_chunks::<3>().0 {
            assert_eq!(px[0], px[1]);
            assert_eq!(px[1], px[2]);
            assert!(px[0].is_finite() && px[0] >= 0.0);
        }
    }

    #[test]
    fn sample_film_base_rejects_dust_and_hot_pixel_outliers() {
        let mut data = Vec::with_capacity(25 * 3);
        for i in 0..25 {
            if i == 0 {
                data.extend_from_slice(&[0.0, 0.0, 0.0]); // dust speck
            } else if i == 24 {
                data.extend_from_slice(&[10.0, 10.0, 10.0]); // hot pixel
            } else {
                data.extend_from_slice(&[0.82, 0.41, 0.19]);
            }
        }
        let img = LinearRgbImage::new(5, 5, data).unwrap();
        let sampled = sample_film_base_from_linear(&img, 0.5, 0.5, 2).unwrap();
        assert!((sampled[0] - 0.82).abs() < 1e-4);
        assert!((sampled[1] - 0.41).abs() < 1e-4);
        assert!((sampled[2] - 0.19).abs() < 1e-4);
    }

    #[test]
    fn analyze_negative_recovers_orange_base_and_density_span() {
        let base = [0.80_f32, 0.40, 0.20];
        let w = 40;
        let h = 40;
        let mut data = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let t = ((x as f32 - 5.0) / (w - 6) as f32).clamp(0.0, 1.0);
                let d = t * 1.6;
                let factor = 10.0_f32.powf(-d);
                let _ = y;
                data.extend_from_slice(&[base[0] * factor, base[1] * factor, base[2] * factor]);
            }
        }
        let img = LinearRgbImage::new(w, h, data).unwrap();
        let analysis = analyze_negative_from_linear(&img).unwrap();
        assert!((analysis.film_base_rgb[0] - base[0]).abs() < 0.08);
        assert!((analysis.film_base_rgb[1] - base[1]).abs() < 0.05);
        assert!((analysis.film_base_rgb[2] - base[2]).abs() < 0.03);
        assert!(analysis.d_max > 1.2 && analysis.d_max < 2.0);
    }

    #[test]
    fn handles_zero_negative_and_non_finite_pixels_safely() {
        let mut img = LinearRgbImage::new(
            2,
            1,
            vec![0.0, -0.5, f32::NAN, f32::INFINITY, 0.2, 0.1],
        )
        .unwrap();
        let state = NegativeInversionState {
            enabled: true,
            film_type: FilmType::ColorNegative,
            film_base_rgb: Some([0.8, 0.5, 0.3]),
            d_min: 0.0,
            d_max: 1.8,
            gamma: 1.0,
        };
        apply_negative_inversion(&mut img, &state);
        assert!(img.data.iter().all(|v| v.is_finite() && *v >= 0.0));
    }
}

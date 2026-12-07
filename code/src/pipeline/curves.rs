//! Monotone cubic Hermite tone curves (Master/RGB + per-channel R/G/B) in
//! working linear Rec.709/sRGB (`f32`).
//!
//! Curves are evaluated in perceptual sRGB gamma space so control points feel
//! natural to photographers while values above `1.0` extend smoothly with a
//! bounded top slope to preserve HDR headroom.

use crate::core::sidecar::{CurvesState, ToneCurve, MAX_CURVE_POINTS};
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::mask::{blend_rgb, MaskView};
use crate::pipeline::parallel::{
    for_each_pixel_chunk_mut, linear_to_srgb_fast, srgb_to_linear_fast,
};

const CURVE_LUT_STEPS: usize = 1024;

/// Pre-baked 1024-step LUT for fast per-pixel curve evaluation.
#[derive(Clone, Debug)]
struct CompiledCurve {
    lut: [f32; CURVE_LUT_STEPS + 1],
    top_slope: f32,
}

impl CompiledCurve {
    fn from_tone_curve(curve: &ToneCurve) -> Option<Self> {
        if curve.is_identity() {
            return None;
        }
        let points = curve.effective_points();
        let tangents = compute_monotone_tangents(&points);
        let mut lut = [0.0f32; CURVE_LUT_STEPS + 1];
        for (i, slot) in lut.iter_mut().enumerate() {
            let x = i as f32 / CURVE_LUT_STEPS as f32;
            *slot = evaluate_with_tangents(&points, &tangents, x).clamp(0.0, 1.0);
        }
        let top_slope = tangents.last().copied().unwrap_or(1.0).clamp(0.1, 4.0);
        Some(Self { lut, top_slope })
    }

    /// Composes `user(preset(x))` into a single exact 1024-step LUT so live
    /// rendering evaluates preset + user curves in one lookup with zero
    /// control-point resampling error.
    fn from_layered(preset: Option<&ToneCurve>, user: &ToneCurve) -> Option<Self> {
        let p = preset.and_then(Self::from_tone_curve);
        let u = Self::from_tone_curve(user);
        match (p, u) {
            (None, None) => None,
            (Some(p), None) => Some(p),
            (None, Some(u)) => Some(u),
            (Some(p), Some(u)) => {
                let mut lut = [0.0f32; CURVE_LUT_STEPS + 1];
                for (i, slot) in lut.iter_mut().enumerate() {
                    let mid = p.lut[i];
                    *slot = u.sample(mid).clamp(0.0, 1.0);
                }
                let top_slope = (p.top_slope * u.top_slope).clamp(0.1, 4.0);
                Some(Self { lut, top_slope })
            }
        }
    }

    #[inline]
    fn sample(&self, x: f32) -> f32 {
        if !x.is_finite() || x <= 0.0 {
            return self.lut[0];
        }
        if x >= 1.0 {
            return (self.lut[CURVE_LUT_STEPS] + (x - 1.0) * self.top_slope).max(0.0);
        }
        let scaled = x * CURVE_LUT_STEPS as f32;
        let idx = (scaled as usize).min(CURVE_LUT_STEPS - 1);
        let frac = scaled - idx as f32;
        self.lut[idx] + frac * (self.lut[idx + 1] - self.lut[idx])
    }
}

/// Evaluates a Fritsch-Carlson monotone cubic Hermite spline defined by sorted
/// control points in `[0.0, 1.0]`. Shared by the pipeline, preset curve
/// composition, and the interactive curve UI widget for exact visual parity.
pub fn evaluate_curve_at(points: &[[f32; 2]], x: f32) -> f32 {
    if points.len() < 2 {
        return x.clamp(0.0, 1.0);
    }
    let tangents = compute_monotone_tangents(points);
    evaluate_with_tangents(points, &tangents, x).clamp(0.0, 1.0)
}

/// Composes two tone curves (`f_effective(x) = f_user(f_preset(x))`) into a
/// compact `ToneCurve` (at most `MAX_CURVE_POINTS` knots) for snapshotting the
/// effective look when saving a user preset.
pub fn compose_curves(preset: &ToneCurve, user: &ToneCurve) -> ToneCurve {
    if preset.is_identity() {
        return user.clone();
    }
    if user.is_identity() {
        return preset.clone();
    }

    let p_pts = preset.effective_points();
    let u_pts = user.effective_points();
    let p_tan = compute_monotone_tangents(&p_pts);
    let u_tan = compute_monotone_tangents(&u_pts);

    // Gather knots from both curves plus quarter-step anchors so S-curves stay
    // faithful even when preset and user knots don't align.
    let mut xs: Vec<f32> = Vec::with_capacity(p_pts.len() + u_pts.len() + 5);
    xs.extend([0.0, 0.25, 0.5, 0.75, 1.0]);
    for pt in &p_pts {
        xs.push(pt[0].clamp(0.0, 1.0));
    }
    for pt in &u_pts {
        xs.push(pt[0].clamp(0.0, 1.0));
    }
    xs.sort_by(|a, b| a.total_cmp(b));

    let mut unique_xs: Vec<f32> = Vec::with_capacity(xs.len());
    for x in xs {
        if unique_xs.last().is_none_or(|&prev| (x - prev) > 1e-3) {
            unique_xs.push(x);
        }
    }
    if let Some(first) = unique_xs.first_mut() {
        *first = 0.0;
    }
    if let Some(last) = unique_xs.last_mut() {
        *last = 1.0;
    }

    // Thin to at most MAX_CURVE_POINTS if merged knots exceed the limit by
    // greedily dropping the interior point closest to its linear chord.
    let mut pts: Vec<[f32; 2]> = unique_xs
        .into_iter()
        .map(|x| {
            let mid = evaluate_with_tangents(&p_pts, &p_tan, x).clamp(0.0, 1.0);
            let y = evaluate_with_tangents(&u_pts, &u_tan, mid).clamp(0.0, 1.0);
            [x, y]
        })
        .collect();

    while pts.len() > MAX_CURVE_POINTS {
        let mut best_idx = 1usize;
        let mut smallest_err = f32::INFINITY;
        for i in 1..(pts.len() - 1) {
            let [x0, y0] = pts[i - 1];
            let [x1, y1] = pts[i];
            let [x2, y2] = pts[i + 1];
            let t = ((x1 - x0) / (x2 - x0).max(1e-6)).clamp(0.0, 1.0);
            let linear_y = y0 + t * (y2 - y0);
            let err = (y1 - linear_y).abs();
            if err < smallest_err {
                smallest_err = err;
                best_idx = i;
            }
        }
        pts.remove(best_idx);
    }

    let mut curve = ToneCurve { points: pts };
    curve.normalize_if_identity();
    curve
}

/// Applies layered preset + user tone curves (`f_user(f_preset(x))`) in working
/// linear Rec.709/sRGB with exact single-LUT lookup per active channel.
pub fn apply_layered_curves(
    image: &mut LinearRgbImage,
    preset_curves: Option<&CurvesState>,
    user_curves: &CurvesState,
    mask: Option<MaskView<'_>>,
) {
    let master = CompiledCurve::from_layered(
        preset_curves.map(|c| &c.master),
        &user_curves.master,
    );
    let red = CompiledCurve::from_layered(preset_curves.map(|c| &c.red), &user_curves.red);
    let green = CompiledCurve::from_layered(preset_curves.map(|c| &c.green), &user_curves.green);
    let blue = CompiledCurve::from_layered(preset_curves.map(|c| &c.blue), &user_curves.blue);

    if master.is_none() && red.is_none() && green.is_none() && blue.is_none() {
        return;
    }

    let valid_mask = mask
        .filter(|m| m.matches_dimensions(image.width, image.height))
        .map(MaskView::weights);
    let master_ref = master.as_ref();
    let red_ref = red.as_ref();
    let green_ref = green.as_ref();
    let blue_ref = blue.as_ref();

    for_each_pixel_chunk_mut(&mut image.data, valid_mask, |pixels, mask_chunk| {
        match mask_chunk {
            None => {
                for pixel in pixels {
                    *pixel = apply_compiled_to_pixel(
                        *pixel, master_ref, red_ref, green_ref, blue_ref,
                    );
                }
            }
            Some(weights) => {
                for (pixel, &weight) in pixels.iter_mut().zip(weights) {
                    let orig = *pixel;
                    let modified =
                        apply_compiled_to_pixel(orig, master_ref, red_ref, green_ref, blue_ref);
                    *pixel = blend_rgb(orig, modified, weight);
                }
            }
        }
    });
}

/// Convenience entry point for a single `CurvesState` (no preset layer).
#[allow(dead_code)]
pub fn apply_curves(image: &mut LinearRgbImage, curves: &CurvesState, mask: Option<MaskView<'_>>) {
    apply_layered_curves(image, None, curves, mask);
}

#[inline]
fn apply_compiled_to_pixel(
    rgb: [f32; 3],
    master: Option<&CompiledCurve>,
    red: Option<&CompiledCurve>,
    green: Option<&CompiledCurve>,
    blue: Option<&CompiledCurve>,
) -> [f32; 3] {
    let mut pr = linear_to_srgb_fast(rgb[0]);
    let mut pg = linear_to_srgb_fast(rgb[1]);
    let mut pb = linear_to_srgb_fast(rgb[2]);

    if let Some(m) = master {
        pr = m.sample(pr);
        pg = m.sample(pg);
        pb = m.sample(pb);
    }
    if let Some(rc) = red {
        pr = rc.sample(pr);
    }
    if let Some(gc) = green {
        pg = gc.sample(pg);
    }
    if let Some(bc) = blue {
        pb = bc.sample(pb);
    }

    [
        srgb_to_linear_fast(pr),
        srgb_to_linear_fast(pg),
        srgb_to_linear_fast(pb),
    ]
}

/// Fritsch-Carlson monotone cubic Hermite tangent computation.
fn compute_monotone_tangents(points: &[[f32; 2]]) -> Vec<f32> {
    let n = points.len();
    if n < 2 {
        return vec![1.0; n];
    }

    let mut secants = Vec::with_capacity(n - 1);
    for i in 0..(n - 1) {
        let dx = (points[i + 1][0] - points[i][0]).max(1e-6);
        secants.push((points[i + 1][1] - points[i][1]) / dx);
    }

    let mut m = vec![0.0f32; n];
    m[0] = secants[0];
    m[n - 1] = secants[n - 2];
    for i in 1..(n - 1) {
        if secants[i - 1] * secants[i] <= 0.0 {
            m[i] = 0.0;
        } else {
            m[i] = 0.5 * (secants[i - 1] + secants[i]);
        }
    }

    for i in 0..(n - 1) {
        let d = secants[i];
        if d.abs() < 1e-6 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
        } else {
            let alpha = m[i] / d;
            let beta = m[i + 1] / d;
            let norm_sq = alpha * alpha + beta * beta;
            if norm_sq > 9.0 {
                let tau = 3.0 / norm_sq.sqrt();
                m[i] = tau * alpha * d;
                m[i + 1] = tau * beta * d;
            }
        }
    }

    m
}

fn evaluate_with_tangents(points: &[[f32; 2]], tangents: &[f32], x: f32) -> f32 {
    let n = points.len();
    if x <= points[0][0] {
        return points[0][1];
    }
    if x >= points[n - 1][0] {
        return points[n - 1][1];
    }

    let mut lo = 0usize;
    let mut hi = n - 1;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if points[mid][0] <= x {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    let x0 = points[lo][0];
    let x1 = points[hi][0];
    let h = (x1 - x0).max(1e-6);
    let t = ((x - x0) / h).clamp(0.0, 1.0);
    let t2 = t * t;
    let t3 = t2 * t;

    let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
    let h10 = t3 - 2.0 * t2 + t;
    let h01 = -2.0 * t3 + 3.0 * t2;
    let h11 = t3 - t2;

    h00 * points[lo][1]
        + h10 * h * tangents[lo]
        + h01 * points[hi][1]
        + h11 * h * tangents[hi]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_curves_are_exact_noop() {
        let mut img = LinearRgbImage::new(2, 1, vec![0.1, 0.4, 0.8, 1.5, 0.2, 0.0]).unwrap();
        let before = img.data.clone();
        apply_curves(&mut img, &CurvesState::default(), None);
        assert_eq!(img.data, before);
    }

    #[test]
    fn monotone_spline_has_no_overshoot_on_s_curve() {
        let pts = vec![[0.0, 0.0], [0.25, 0.15], [0.75, 0.88], [1.0, 1.0]];
        let mut prev = -1.0f32;
        for i in 0..=200 {
            let x = i as f32 / 200.0;
            let y = evaluate_curve_at(&pts, x);
            assert!(y >= prev - 1e-5, "non-monotonic at x={x}: {y} < {prev}");
            assert!((0.0..=1.0).contains(&y));
            prev = y;
        }
    }

    #[test]
    fn hdr_values_above_one_stay_above_one_and_monotonic() {
        let mut img = LinearRgbImage::new(2, 1, vec![1.2, 1.2, 1.2, 2.5, 2.5, 2.5]).unwrap();
        let curves = CurvesState {
            master: ToneCurve {
                points: vec![[0.0, 0.0], [0.5, 0.6], [1.0, 1.0]],
            },
            ..CurvesState::default()
        };
        apply_curves(&mut img, &curves, None);
        assert!(img.data[0] > 1.0);
        assert!(img.data[3] > img.data[0]);
    }

    #[test]
    fn layered_curves_match_sequential_preset_then_user_application() {
        let preset = CurvesState {
            master: ToneCurve {
                points: vec![[0.0, 0.04], [0.5, 0.45], [1.0, 0.96]],
            },
            ..CurvesState::default()
        };
        let user = CurvesState {
            master: ToneCurve {
                points: vec![[0.0, 0.0], [0.5, 0.6], [1.0, 1.0]],
            },
            ..CurvesState::default()
        };

        let mut layered = LinearRgbImage::new(2, 1, vec![0.1, 0.3, 0.7, 0.5, 0.2, 0.9]).unwrap();
        let mut sequential = layered.clone();

        apply_layered_curves(&mut layered, Some(&preset), &user, None);
        apply_curves(&mut sequential, &preset, None);
        apply_curves(&mut sequential, &user, None);

        for (a, b) in layered.data.iter().zip(sequential.data.iter()) {
            assert!((a - b).abs() < 2e-3, "layered {a} vs sequential {b}");
        }

        // Resampled composed curve matches closely too.
        let composed = compose_curves(&preset.master, &user.master);
        let composed_pts = composed.effective_points();
        let x = 0.5;
        let expected = evaluate_curve_at(
            &user.master.effective_points(),
            evaluate_curve_at(&preset.master.effective_points(), x),
        );
        let actual = evaluate_curve_at(&composed_pts, x);
        assert!((actual - expected).abs() < 5e-3);
    }

    #[test]
    fn curves_respect_mask_weights() {
        let mut img = LinearRgbImage::new(2, 1, vec![0.25, 0.25, 0.25, 0.25, 0.25, 0.25]).unwrap();
        let curves = CurvesState {
            master: ToneCurve {
                points: vec![[0.0, 0.0], [0.5, 0.75], [1.0, 1.0]],
            },
            ..CurvesState::default()
        };
        let weights = [0.0, 1.0];
        apply_curves(&mut img, &curves, MaskView::new(2, 1, &weights));
        assert!((img.data[0] - 0.25).abs() < 1e-6);
        assert!(img.data[3] > 0.35);
    }
}

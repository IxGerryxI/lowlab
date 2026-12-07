//! Step 1b — Sensor dust & blemish removal in camera-linear RGB (`f32`).
//!
//! Color-space ownership (AGENTS.md):
//! - Input: camera-linear RGB (`f32`, post-lens, pre-crop)
//! - Output: camera-linear RGB (`f32`, modified in place)
//!
//! Spots are stored in pre-crop, post-lens normalized coordinates (`[0.0, 1.0]`)
//! with long-edge-relative radii so preview edits scale identically to full-res
//! exports.
//!
//! Two deterministic modes:
//! - `Heal`: seamless gradient-domain (Poisson / Laplace boundary residual)
//!   patch transfer via fast SOR relaxation, preserving donor grain/texture
//!   while matching target illumination and color gradients seamlessly.
//! - `Clone`: direct feathered patch transfer from donor to target.

use std::f32::consts::TAU;

use crate::core::sidecar::{BlemishMode, BlemishSpot};
use crate::pipeline::image::LinearRgbImage;

/// Applies all blemish / dust removal spots sequentially in place.
pub fn apply_blemish_removal(image: &mut LinearRgbImage, spots: &[BlemishSpot]) {
    if spots.is_empty() || image.width < 4 || image.height < 4 {
        return;
    }

    for (index, spot) in spots.iter().enumerate() {
        apply_single_spot(image, spot, index, spots);
    }
}

/// Deterministically resolves the donor center in normalized `[0.0, 1.0]`
/// coordinates for `spot` (either its explicit `(source_x, source_y)` or an
/// automatically chosen clean nearby patch).
#[allow(dead_code)]
pub fn resolve_donor_center_norm(
    image: &LinearRgbImage,
    spot: &BlemishSpot,
    spot_index: usize,
    all_spots: &[BlemishSpot],
) -> (f32, f32) {
    if let (Some(sx), Some(sy)) = (spot.source_x, spot.source_y) {
        return (sx.clamp(0.0, 1.0), sy.clamp(0.0, 1.0));
    }

    let w = image.width.max(1) as f32;
    let h = image.height.max(1) as f32;
    let max_x = (w - 1.0).max(1.0);
    let max_y = (h - 1.0).max(1.0);
    let long_edge = w.max(h);

    let tx = spot.x.clamp(0.0, 1.0) * max_x;
    let ty = spot.y.clamp(0.0, 1.0) * max_y;
    let radius_px = (spot.radius * long_edge).max(1.5);

    let (sx, sy) = find_auto_donor_px(image, tx, ty, radius_px, spot_index, all_spots);
    ((sx / max_x).clamp(0.0, 1.0), (sy / max_y).clamp(0.0, 1.0))
}

fn apply_single_spot(
    image: &mut LinearRgbImage,
    spot: &BlemishSpot,
    spot_index: usize,
    all_spots: &[BlemishSpot],
) {
    if !spot.opacity.is_finite() || spot.opacity <= 0.0 {
        return;
    }
    let w = image.width;
    let h = image.height;
    let max_x = (w - 1) as f32;
    let max_y = (h - 1) as f32;
    let long_edge = w.max(h) as f32;

    let tx = spot.x.clamp(0.0, 1.0) * max_x;
    let ty = spot.y.clamp(0.0, 1.0) * max_y;
    let radius_px = (spot.radius * long_edge).max(1.5);
    let feather = spot.feather.clamp(0.0, 1.0);
    let opacity = spot.opacity.clamp(0.0, 1.0);

    let (sx, sy) = match (spot.source_x, spot.source_y) {
        (Some(nx), Some(ny)) => (nx.clamp(0.0, 1.0) * max_x, ny.clamp(0.0, 1.0) * max_y),
        _ => find_auto_donor_px(image, tx, ty, radius_px, spot_index, all_spots),
    };

    let dx = (sx - tx).round() as isize;
    let dy = (sy - ty).round() as isize;
    if dx == 0 && dy == 0 {
        return;
    }

    let pad = (radius_px.ceil() as isize) + 2;
    let cx = tx.round() as isize;
    let cy = ty.round() as isize;
    let x0 = (cx - pad).max(0) as usize;
    let y0 = (cy - pad).max(0) as usize;
    let x1 = (cx + pad).min(w as isize - 1) as usize;
    let y1 = (cy + pad).min(h as isize - 1) as usize;
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    let bw = x1 - x0 + 1;
    let bh = y1 - y0 + 1;
    let count = bw * bh;

    // Snapshot target and donor bounding boxes so overlapping source/target
    // regions never feedback-corrupt during writes.
    let mut target_box = vec![[0.0f32; 3]; count];
    let mut donor_box = vec![[0.0f32; 3]; count];
    let mut interior = vec![false; count];
    let r_sq = radius_px * radius_px;

    for by in 0..bh {
        let py = y0 + by;
        let py_src = (py as isize + dy).clamp(0, h as isize - 1) as usize;
        let dy_f = py as f32 - ty;
        for bx in 0..bw {
            let px = x0 + bx;
            let px_src = (px as isize + dx).clamp(0, w as isize - 1) as usize;
            let dx_f = px as f32 - tx;
            let idx = by * bw + bx;
            let t_base = (py * w + px) * 3;
            let s_base = (py_src * w + px_src) * 3;
            target_box[idx] = [
                image.data[t_base],
                image.data[t_base + 1],
                image.data[t_base + 2],
            ];
            donor_box[idx] = [
                image.data[s_base],
                image.data[s_base + 1],
                image.data[s_base + 2],
            ];
            // Keep outer 1-pixel frame of the bounding box as Dirichlet boundary.
            let on_box_edge = bx == 0 || by == 0 || bx + 1 == bw || by + 1 == bh;
            interior[idx] = !on_box_edge && (dx_f * dx_f + dy_f * dy_f) <= r_sq;
        }
    }

    let residual = match spot.mode {
        BlemishMode::Clone => None,
        BlemishMode::Heal => Some(solve_laplace_residual(
            &target_box,
            &donor_box,
            &interior,
            bw,
            bh,
            radius_px,
        )),
    };

    let inner_r = radius_px * (1.0 - feather);
    let feather_span = (radius_px - inner_r).max(1e-4);

    for by in 0..bh {
        let py = y0 + by;
        let dy_f = py as f32 - ty;
        for bx in 0..bw {
            let idx = by * bw + bx;
            if !interior[idx] {
                continue;
            }
            let px = x0 + bx;
            let dx_f = px as f32 - tx;
            let dist = dx_f.hypot(dy_f);
            let radial_weight = if feather <= 1e-4 || dist <= inner_r {
                1.0
            } else {
                let t = ((dist - inner_r) / feather_span).clamp(0.0, 1.0);
                // Smoothstep falloff: 1 at inner_r -> 0 at radius_px.
                1.0 - t * t * (3.0 - 2.0 * t)
            };
            let alpha = radial_weight * opacity;
            if alpha <= 0.0 {
                continue;
            }

            let donor = donor_box[idx];
            let patched = match residual.as_ref() {
                Some(u) => [
                    (donor[0] + u[idx][0]).max(0.0),
                    (donor[1] + u[idx][1]).max(0.0),
                    (donor[2] + u[idx][2]).max(0.0),
                ],
                None => donor,
            };
            let orig = target_box[idx];
            let base = (py * w + px) * 3;
            image.data[base] = (orig[0] + (patched[0] - orig[0]) * alpha).max(0.0);
            image.data[base + 1] = (orig[1] + (patched[1] - orig[1]) * alpha).max(0.0);
            image.data[base + 2] = (orig[2] + (patched[2] - orig[2]) * alpha).max(0.0);
        }
    }
}

/// Solves `∇²u = 0` inside `interior` with Dirichlet boundary
/// `u|_∂Ω = target - donor` via Successive Over-Relaxation (SOR).
///
/// Adding `u` to `donor` produces exact gradient-domain (Poisson) seamless
/// healing: fine texture comes from `donor` while illumination/color smoothly
/// matches `target` across the entire spot boundary.
fn solve_laplace_residual(
    target: &[[f32; 3]],
    donor: &[[f32; 3]],
    interior: &[bool],
    bw: usize,
    bh: usize,
    radius_px: f32,
) -> Vec<[f32; 3]> {
    let count = bw * bh;
    let mut u = vec![[0.0f32; 3]; count];
    let mut boundary_sum = [0.0f64; 3];
    let mut boundary_count = 0usize;

    for i in 0..count {
        if !interior[i] {
            let diff = [
                target[i][0] - donor[i][0],
                target[i][1] - donor[i][1],
                target[i][2] - donor[i][2],
            ];
            u[i] = diff;
            boundary_sum[0] += f64::from(diff[0]);
            boundary_sum[1] += f64::from(diff[1]);
            boundary_sum[2] += f64::from(diff[2]);
            boundary_count += 1;
        }
    }

    if boundary_count > 0 {
        let inv = 1.0 / boundary_count as f64;
        let mean = [
            (boundary_sum[0] * inv) as f32,
            (boundary_sum[1] * inv) as f32,
            (boundary_sum[2] * inv) as f32,
        ];
        for i in 0..count {
            if interior[i] {
                u[i] = mean;
            }
        }
    }

    // Optimal SOR relaxation parameter on a small 2D disk grid.
    let omega = 1.72f32;
    let iterations = ((radius_px * 2.5) as usize).clamp(24, 96);

    for _ in 0..iterations {
        for y in 1..bh - 1 {
            let row = y * bw;
            for x in 1..bw - 1 {
                let idx = row + x;
                if !interior[idx] {
                    continue;
                }
                let left = u[idx - 1];
                let right = u[idx + 1];
                let up = u[idx - bw];
                let down = u[idx + bw];
                let cur = u[idx];
                u[idx] = [
                    cur[0] + omega * (0.25 * (left[0] + right[0] + up[0] + down[0]) - cur[0]),
                    cur[1] + omega * (0.25 * (left[1] + right[1] + up[1] + down[1]) - cur[1]),
                    cur[2] + omega * (0.25 * (left[2] + right[2] + up[2] + down[2]) - cur[2]),
                ];
            }
        }
    }

    u
}

/// Deterministic auto-donor search on two concentric rings around `(tx, ty)`.
/// Scores candidates by annular collar RGB similarity to the target ring plus
/// a small internal variance penalty, rejecting candidates overlapping other
/// dust spots.
fn find_auto_donor_px(
    image: &LinearRgbImage,
    tx: f32,
    ty: f32,
    radius_px: f32,
    spot_index: usize,
    all_spots: &[BlemishSpot],
) -> (f32, f32) {
    let w = image.width as f32;
    let h = image.height as f32;
    let max_x = (w - 1.0).max(1.0);
    let max_y = (h - 1.0).max(1.0);
    let long_edge = w.max(h);

    const ANGLES: usize = 16;
    let ring_r = radius_px * 1.25;

    // Sample 12 points around the target spot's outer collar.
    const COLLAR_SAMPLES: usize = 12;
    let mut target_collar = [[0.0f32; 3]; COLLAR_SAMPLES];
    let mut collar_offsets = [(0.0f32, 0.0f32); COLLAR_SAMPLES];
    for i in 0..COLLAR_SAMPLES {
        let a = (i as f32 / COLLAR_SAMPLES as f32) * TAU;
        let ox = a.cos() * ring_r;
        let oy = a.sin() * ring_r;
        collar_offsets[i] = (ox, oy);
        target_collar[i] = sample_nearest_rgb(image, tx + ox, ty + oy);
    }

    let margin = (radius_px + 2.0).min(w.min(h) * 0.45);
    let mut best_pos = (
        (tx + radius_px * 2.4).clamp(margin, (max_x - margin).max(margin)),
        ty.clamp(margin, (max_y - margin).max(margin)),
    );
    let mut best_score = f32::INFINITY;

    for ring_mult in [2.3f32, 3.2f32] {
        let dist = (radius_px * ring_mult).max(4.0);
        for a_idx in 0..ANGLES {
            let angle = (a_idx as f32 / ANGLES as f32) * TAU;
            let cx = tx + angle.cos() * dist;
            let cy = ty + angle.sin() * dist;

            if cx < margin || cx > max_x - margin || cy < margin || cy > max_y - margin {
                continue;
            }

            // Avoid sampling on top of another blemish spot.
            let overlaps_other = all_spots.iter().enumerate().any(|(idx, other)| {
                if idx == spot_index {
                    return false;
                }
                let ox = other.x * max_x;
                let oy = other.y * max_y;
                let orad = (other.radius * long_edge).max(1.5);
                cx.hypot(cy).is_finite()
                    && (cx - ox).hypot(cy - oy) < (radius_px + orad) * 1.1
            });
            if overlaps_other {
                continue;
            }

            // Score 1: collar RGB match (log-compressed so highlights don't dominate).
            let mut collar_err = 0.0f32;
            let mut sum = [0.0f32; 3];
            let mut sum_sq = [0.0f32; 3];
            for i in 0..COLLAR_SAMPLES {
                let (ox, oy) = collar_offsets[i];
                let sample = sample_nearest_rgb(image, cx + ox, cy + oy);
                let target_s = target_collar[i];
                for c in 0..3 {
                    let d = (sample[c].max(0.0) + 1e-4).ln() - (target_s[c].max(0.0) + 1e-4).ln();
                    collar_err += d * d;
                }
            }

            // Score 2: internal patch smoothness (center + 4 inner points) to
            // prefer clean sky/background over high-contrast edges or dust.
            let inner_offsets = [
                (0.0, 0.0),
                (radius_px * 0.5, 0.0),
                (-radius_px * 0.5, 0.0),
                (0.0, radius_px * 0.5),
                (0.0, -radius_px * 0.5),
            ];
            for (ox, oy) in inner_offsets {
                let s = sample_nearest_rgb(image, cx + ox, cy + oy);
                for c in 0..3 {
                    let v = (s[c].max(0.0) + 1e-4).ln();
                    sum[c] += v;
                    sum_sq[c] += v * v;
                }
            }
            let n = inner_offsets.len() as f32;
            let mut variance = 0.0f32;
            for c in 0..3 {
                let mean = sum[c] / n;
                variance += (sum_sq[c] / n - mean * mean).max(0.0);
            }

            let score = collar_err / COLLAR_SAMPLES as f32 + 0.35 * variance;
            if score < best_score {
                best_score = score;
                best_pos = (cx, cy);
            }
        }
    }

    best_pos
}

#[inline]
fn sample_nearest_rgb(image: &LinearRgbImage, x: f32, y: f32) -> [f32; 3] {
    let ix = x.round().clamp(0.0, (image.width - 1) as f32) as usize;
    let iy = y.round().clamp(0.0, (image.height - 1) as f32) as usize;
    let base = (iy * image.width + ix) * 3;
    [image.data[base], image.data[base + 1], image.data[base + 2]]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient_image(w: usize, h: usize) -> LinearRgbImage {
        let mut data = vec![0.0f32; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let base = (y * w + x) * 3;
                data[base] = 0.2 + 0.5 * (x as f32 / (w - 1) as f32);
                data[base + 1] = 0.3 + 0.4 * (y as f32 / (h - 1) as f32);
                data[base + 2] = 0.6;
            }
        }
        LinearRgbImage::new(w, h, data).unwrap()
    }

    #[test]
    fn heal_removes_dust_speck_on_smooth_gradient_seamlessly() {
        let clean = gradient_image(96, 64);
        let mut dusty = clean.clone();

        // Stamp a dark circular dust blotch at center (48, 32), radius 4 px.
        let cx = 48.0f32;
        let cy = 32.0f32;
        for y in 26..=38 {
            for x in 42..=54 {
                let dist = (x as f32 - cx).hypot(y as f32 - cy);
                if dist <= 4.0 {
                    let base = (y * 96 + x) * 3;
                    dusty.data[base] *= 0.15;
                    dusty.data[base + 1] *= 0.15;
                    dusty.data[base + 2] *= 0.15;
                }
            }
        }

        let err_before: f32 = dusty
            .data
            .iter()
            .zip(clean.data.iter())
            .map(|(a, b)| (a - b).abs())
            .sum();

        let spot = BlemishSpot {
            x: cx / 95.0,
            y: cy / 63.0,
            radius: 6.0 / 96.0,
            feather: 0.2,
            opacity: 1.0,
            mode: BlemishMode::Heal,
            source_x: None,
            source_y: None,
        };
        apply_blemish_removal(&mut dusty, &[spot]);

        let err_after: f32 = dusty
            .data
            .iter()
            .zip(clean.data.iter())
            .map(|(a, b)| (a - b).abs())
            .sum();

        assert!(
            err_after < err_before * 0.1,
            "expected >90% error reduction: before={err_before}, after={err_after}"
        );
    }

    #[test]
    fn clone_transfers_explicit_donor_and_is_deterministic() {
        let mut a = LinearRgbImage::new(40, 40, vec![0.1; 40 * 40 * 3]).unwrap();
        // Bright patch around (10, 10).
        for y in 4..=16 {
            for x in 4..=16 {
                let base = (y * 40 + x) * 3;
                a.data[base] = 0.8;
                a.data[base + 1] = 0.8;
                a.data[base + 2] = 0.8;
            }
        }
        let mut b = a.clone();
        let spot = BlemishSpot {
            x: 28.0 / 39.0,
            y: 28.0 / 39.0,
            radius: 4.0 / 40.0,
            feather: 0.0,
            opacity: 1.0,
            mode: BlemishMode::Clone,
            source_x: Some(10.0 / 39.0),
            source_y: Some(10.0 / 39.0),
        };
        apply_blemish_removal(&mut a, std::slice::from_ref(&spot));
        apply_blemish_removal(&mut b, std::slice::from_ref(&spot));

        assert_eq!(a.data, b.data);
        let target_center = (28 * 40 + 28) * 3;
        assert!((a.data[target_center] - 0.8).abs() < 1e-5);
    }
}

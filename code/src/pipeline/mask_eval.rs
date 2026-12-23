//! Step 4 — Pure-Rust mask generation, Add/Subtract/Intersect composition,
//! overlay alpha packing, and local-adjustment stage execution.
//!
//! Architectural rules (AGENTS.md):
//! - Mask evaluation runs strictly in `/src/pipeline/` on worker threads using
//!   caller-owned reusable `Vec<f32>` buffers (zero per-drag heap churn).
//! - Downstream pipeline stages consume only abstract `MaskView<'_>` weights in
//!   `[0.0, 1.0]` without knowing how the mask was created.
//! - Coordinates live in post-crop normalized `[0.0, 1.0]` space, with radial
//!   and brush radii normalized to `long_edge` for resolution independence
//!   between `<=2048 px` previews and full-resolution exports.

use uuid::Uuid;

use crate::core::sidecar::{
    BrushMask, LinearGradientMask, LocalAdjustments, LocalMask, LuminanceRangeMask, MaskCombineOp,
    MaskShape, MasksState, RadialGradientMask, SharpeningState, WbRange,
};
use crate::pipeline::color::{
    apply_saturation, apply_vibrance, apply_white_balance, compute_white_balance_multipliers,
    linear_luminance,
};
use crate::pipeline::detail::{apply_clarity, apply_dehaze, apply_texture};
use crate::pipeline::effects::apply_sharpening;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::mask::MaskView;
use crate::pipeline::parallel::{for_each_row_band_mut, linear_to_srgb_fast};
use crate::pipeline::tone::{apply_exposure_compensation, apply_global_tone_fused};

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = edge1 - edge0;
    if span <= 1e-6 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / span).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Evaluates `mask` into `mask_buf` (reusing allocation in-place), using
/// `comp_buf` as scratch for each enabled component.
///
/// Luminance-range components sample `source_image` (the working linear RGB
/// entering this mask) so adjusting local Exposure does not shift the mask.
pub fn evaluate_mask_into(
    source_image: &LinearRgbImage,
    mask: &LocalMask,
    mask_buf: &mut Vec<f32>,
    comp_buf: &mut Vec<f32>,
) {
    let width = source_image.width;
    let height = source_image.height;
    let n = width * height;

    mask_buf.clear();
    mask_buf.resize(n, 0.0);
    if n == 0 {
        return;
    }

    let mut has_any_component = false;
    for comp in &mask.components {
        if !comp.enabled {
            continue;
        }
        evaluate_shape_into(source_image, &comp.shape, comp_buf);
        if comp.invert {
            for w in comp_buf.iter_mut() {
                *w = 1.0 - *w;
            }
        }

        if !has_any_component {
            match comp.op {
                MaskCombineOp::Add | MaskCombineOp::Intersect => {
                    mask_buf.copy_from_slice(comp_buf);
                }
                MaskCombineOp::Subtract => {
                    // Subtracting from an empty mask leaves 0.0.
                }
            }
            has_any_component = true;
        } else {
            combine_weights_in_place(mask_buf, comp_buf, comp.op);
        }
    }

    let opacity = if mask.opacity.is_finite() {
        (mask.opacity / 100.0).clamp(0.0, 1.0)
    } else {
        1.0
    };

    if mask.invert || (opacity - 1.0).abs() > f32::EPSILON {
        let invert = mask.invert;
        for_each_row_band_mut(mask_buf, height, width, |_start_row, band| {
            for w in band.iter_mut() {
                let mut v = w.clamp(0.0, 1.0);
                if invert {
                    v = 1.0 - v;
                }
                *w = v * opacity;
            }
        });
    }
}

fn combine_weights_in_place(acc: &mut [f32], src: &[f32], op: MaskCombineOp) {
    match op {
        MaskCombineOp::Add => {
            for (a, &b) in acc.iter_mut().zip(src.iter()) {
                *a = (*a + b).clamp(0.0, 1.0);
            }
        }
        MaskCombineOp::Subtract => {
            for (a, &b) in acc.iter_mut().zip(src.iter()) {
                *a = (*a - b).clamp(0.0, 1.0);
            }
        }
        MaskCombineOp::Intersect => {
            for (a, &b) in acc.iter_mut().zip(src.iter()) {
                *a = (*a * b).clamp(0.0, 1.0);
            }
        }
    }
}

fn evaluate_shape_into(image: &LinearRgbImage, shape: &MaskShape, out: &mut Vec<f32>) {
    let n = image.width * image.height;
    out.clear();
    out.resize(n, 0.0);
    if n == 0 {
        return;
    }

    match shape {
        MaskShape::LinearGradient(g) => evaluate_linear_gradient(image.width, image.height, g, out),
        MaskShape::RadialGradient(g) => evaluate_radial_gradient(image.width, image.height, g, out),
        MaskShape::Brush(b) => evaluate_brush(image.width, image.height, b, out),
        MaskShape::LuminanceRange(l) => evaluate_luminance_range(image, l, out),
    }
}

fn evaluate_linear_gradient(
    width: usize,
    height: usize,
    grad: &LinearGradientMask,
    out: &mut [f32],
) {
    let w_f = width as f32;
    let h_f = height as f32;
    // Evaluate in isotropic pixel-space coordinates so tilted gradients have
    // perpendicular isolines regardless of image aspect ratio.
    let sx = grad.start_x * w_f;
    let sy = grad.start_y * h_f;
    let dx = (grad.end_x - grad.start_x) * w_f;
    let dy = (grad.end_y - grad.start_y) * h_f;
    let len_sq = dx * dx + dy * dy;

    if len_sq <= 1e-6 {
        out.fill(0.5);
        return;
    }
    let inv_len_sq = 1.0 / len_sq;

    for_each_row_band_mut(out, height, width, |start_row, band| {
        for (local_y, row) in band.chunks_exact_mut(width).enumerate() {
            let py = (start_row + local_y) as f32 + 0.5;
            let ry = py - sy;
            let base_dot = ry * dy;
            for (x, slot) in row.iter_mut().enumerate() {
                let px = x as f32 + 0.5;
                let t = ((px - sx) * dx + base_dot) * inv_len_sq;
                *slot = 1.0 - smoothstep(0.0, 1.0, t);
            }
        }
    });
}

fn evaluate_radial_gradient(
    width: usize,
    height: usize,
    radial: &RadialGradientMask,
    out: &mut [f32],
) {
    let w_f = width as f32;
    let h_f = height as f32;
    let long_edge = w_f.max(h_f).max(1.0);

    let cx = radial.center_x * w_f;
    let cy = radial.center_y * h_f;
    let rx = (radial.radius_x * long_edge).max(1.0);
    let ry = (radial.radius_y * long_edge).max(1.0);
    let inv_rx = 1.0 / rx;
    let inv_ry = 1.0 / ry;

    let theta = radial.angle_deg.to_radians();
    let cos_t = theta.cos();
    let sin_t = theta.sin();

    let feather_frac = (radial.feather / 100.0).clamp(0.0, 1.0);
    let inner = (1.0 - feather_frac).clamp(0.0, 1.0);

    for_each_row_band_mut(out, height, width, |start_row, band| {
        for (local_y, row) in band.chunks_exact_mut(width).enumerate() {
            let py = (start_row + local_y) as f32 + 0.5;
            let dy = py - cy;
            for (x, slot) in row.iter_mut().enumerate() {
                let px = x as f32 + 0.5;
                let dx = px - cx;
                // Rotate into ellipse local frame.
                let ux = (dx * cos_t + dy * sin_t) * inv_rx;
                let uy = (-dx * sin_t + dy * cos_t) * inv_ry;
                let dist = (ux * ux + uy * uy).sqrt();
                *slot = if dist <= inner {
                    1.0
                } else if dist >= 1.0 {
                    0.0
                } else {
                    1.0 - smoothstep(inner, 1.0, dist)
                };
            }
        }
    });
}

fn evaluate_brush(width: usize, height: usize, brush: &BrushMask, out: &mut [f32]) {
    if brush.strokes.is_empty() {
        return;
    }
    let w_f = width as f32;
    let h_f = height as f32;
    let long_edge = w_f.max(h_f).max(1.0);

    for stroke in &brush.strokes {
        if stroke.points.is_empty() {
            continue;
        }
        let radius_px = (stroke.radius * long_edge).max(1.0);
        let radius_sq = radius_px * radius_px;
        let inv_radius = 1.0 / radius_px;
        let inner = (1.0 - (stroke.feather / 100.0).clamp(0.0, 1.0)).clamp(0.0, 1.0);
        let flow = (stroke.flow / 100.0).clamp(0.01, 1.0);
        let erase = stroke.erase;

        // Convert stroke points to pixel coordinates and build AABB.
        let mut pts_px: Vec<[f32; 2]> = Vec::with_capacity(stroke.points.len());
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for pt in &stroke.points {
            let px = pt[0] * w_f;
            let py = pt[1] * h_f;
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
            pts_px.push([px, py]);
        }

        let pad = radius_px + 1.0;
        let x0 = ((min_x - pad).floor().max(0.0) as usize).min(width);
        let x1 = ((max_x + pad).ceil().max(0.0) as usize).min(width);
        let y0 = ((min_y - pad).floor().max(0.0) as usize).min(height);
        let y1 = ((max_y + pad).ceil().max(0.0) as usize).min(height);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }

        // Precompute segment descriptors + per-segment Y bounds for fast culling.
        struct Seg {
            ax: f32,
            ay: f32,
            dx: f32,
            dy: f32,
            inv_len_sq: f32,
            min_x: f32,
            max_x: f32,
            min_y: f32,
            max_y: f32,
        }
        let segments: Vec<Seg> = if pts_px.len() == 1 {
            let p = pts_px[0];
            vec![Seg {
                ax: p[0],
                ay: p[1],
                dx: 0.0,
                dy: 0.0,
                inv_len_sq: 0.0,
                min_x: p[0] - radius_px,
                max_x: p[0] + radius_px,
                min_y: p[1] - radius_px,
                max_y: p[1] + radius_px,
            }]
        } else {
            pts_px
                .windows(2)
                .map(|pair| {
                    let a = pair[0];
                    let b = pair[1];
                    let dx = b[0] - a[0];
                    let dy = b[1] - a[1];
                    let len_sq = dx * dx + dy * dy;
                    let inv_len_sq = if len_sq > 1e-6 { 1.0 / len_sq } else { 0.0 };
                    Seg {
                        ax: a[0],
                        ay: a[1],
                        dx,
                        dy,
                        inv_len_sq,
                        min_x: a[0].min(b[0]) - radius_px,
                        max_x: a[0].max(b[0]) + radius_px,
                        min_y: a[1].min(b[1]) - radius_px,
                        max_y: a[1].max(b[1]) + radius_px,
                    }
                })
                .collect()
        };

        let band_rows = y1 - y0;
        let slice_start = y0 * width;
        let slice_end = y1 * width;
        let segs_ref = &segments;

        for_each_row_band_mut(
            &mut out[slice_start..slice_end],
            band_rows,
            width,
            |local_band_row, band| {
                for (row_offset, row) in band.chunks_exact_mut(width).enumerate() {
                    let py = (y0 + local_band_row + row_offset) as f32 + 0.5;
                    for (x, slot) in row[x0..x1].iter_mut().enumerate() {
                        let px = (x0 + x) as f32 + 0.5;
                        let mut best_sq = radius_sq;
                        for seg in segs_ref {
                            if py < seg.min_y
                                || py > seg.max_y
                                || px < seg.min_x
                                || px > seg.max_x
                            {
                                continue;
                            }
                            let rx = px - seg.ax;
                            let ry = py - seg.ay;
                            let d_sq = if seg.inv_len_sq == 0.0 {
                                rx * rx + ry * ry
                            } else {
                                let t = ((rx * seg.dx + ry * seg.dy) * seg.inv_len_sq)
                                    .clamp(0.0, 1.0);
                                let cx = rx - seg.dx * t;
                                let cy = ry - seg.dy * t;
                                cx * cx + cy * cy
                            };
                            if d_sq < best_sq {
                                best_sq = d_sq;
                            }
                        }
                        if best_sq < radius_sq {
                            let norm_d = best_sq.sqrt() * inv_radius;
                            let falloff = if norm_d <= inner {
                                1.0
                            } else {
                                1.0 - smoothstep(inner, 1.0, norm_d)
                            };
                            let cov = falloff * flow;
                            if erase {
                                *slot = (*slot - cov).max(0.0);
                            } else {
                                *slot = (*slot + cov).min(1.0);
                            }
                        }
                    }
                }
            },
        );
    }
}

fn evaluate_luminance_range(
    image: &LinearRgbImage,
    luma_mask: &LuminanceRangeMask,
    out: &mut [f32],
) {
    let width = image.width;
    let height = image.height;
    let min_v = luma_mask.min.clamp(0.0, 1.0);
    let max_v = luma_mask.max.clamp(min_v, 1.0);
    let feather_w = (luma_mask.feather / 100.0).clamp(0.0, 1.0) * 0.35;
    let src_data = &image.data;

    for_each_row_band_mut(out, height, width, |start_row, band| {
        let src_start = start_row * width * 3;
        let src_pixels = src_data[src_start..src_start + band.len() * 3]
            .as_chunks::<3>()
            .0;
        for (dst, pixel) in band.iter_mut().zip(src_pixels.iter()) {
            let y_lin = linear_luminance(pixel[0].max(0.0), pixel[1].max(0.0), pixel[2].max(0.0));
            let l = linear_to_srgb_fast(y_lin);

            let low_gate = if min_v <= 0.0 {
                1.0
            } else if feather_w <= 1e-6 {
                if l >= min_v {
                    1.0
                } else {
                    0.0
                }
            } else {
                smoothstep(min_v - feather_w, min_v, l)
            };

            let high_gate = if max_v >= 1.0 {
                1.0
            } else if feather_w <= 1e-6 {
                if l <= max_v {
                    1.0
                } else {
                    0.0
                }
            } else {
                1.0 - smoothstep(max_v, max_v + feather_w, l)
            };

            *dst = (low_gate * high_gate).clamp(0.0, 1.0);
        }
    });
}

/// Packs evaluated `[0.0, 1.0]` mask weights into compact `u8` alpha bytes for
/// the viewport ruby-lith overlay texture.
pub fn pack_mask_overlay_alpha(weights: &[f32], width: usize, height: usize) -> Vec<u8> {
    let mut alpha = vec![0u8; weights.len()];
    for_each_row_band_mut(&mut alpha, height, width, |start_row, band| {
        let src_start = start_row * width;
        let src = &weights[src_start..src_start + band.len()];
        for (dst, &w) in band.iter_mut().zip(src.iter()) {
            let clamped = if w.is_finite() {
                w.clamp(0.0, 1.0)
            } else {
                0.0
            };
            *dst = (clamped * 255.0 + 0.5) as u8;
        }
    });
    alpha
}

/// Applies local adjustments of one mask through `MaskView`.
/// When `effective_monochrome` is true, local White Balance (`wb_temperature`,
/// `wb_tint`), `vibrance`, and `saturation` are skipped non-destructively so
/// local dodging & burning stays pure monochrome.
fn apply_local_adjustments(
    image: &mut LinearRgbImage,
    adj: &LocalAdjustments,
    mask: MaskView<'_>,
    effective_monochrome: bool,
) {
    if adj.is_neutral() {
        return;
    }

    // 1. Local White Balance in working linear Rec.709/sRGB (gated in Monochrome).
    if !effective_monochrome && (adj.wb_temperature != 0.0 || adj.wb_tint != 0.0) {
        let mul = compute_white_balance_multipliers(
            [1.0, 1.0, 1.0],
            None,
            adj.wb_temperature,
            adj.wb_tint,
            WbRange::Standard,
        );
        apply_white_balance(image, mul, Some(mask));
    }

    // 2. Local Exposure.
    apply_exposure_compensation(image, adj.exposure_ev, Some(mask));

    // 3. Local Dehaze.
    apply_dehaze(image, adj.dehaze, Some(mask));

    // 4. Local Tone Shaping (fused single-pass LUT: Blacks -> Whites -> Shadows -> Highlights -> Contrast).
    apply_global_tone_fused(
        image,
        adj.blacks,
        adj.whites,
        adj.shadows,
        adj.highlights,
        adj.contrast,
        Some(mask),
    );

    // 5. Local Presence (Clarity, Texture).
    apply_clarity(image, adj.clarity, Some(mask));
    apply_texture(image, adj.texture, Some(mask));

    // 6. Local Color (Vibrance, Saturation — gated in Monochrome).
    if !effective_monochrome {
        apply_vibrance(image, adj.vibrance, Some(mask));
        apply_saturation(image, adj.saturation, Some(mask));
    }

    // 7. Local Sharpening (default radius 1.0, edge masking 0.0).
    if adj.sharpening > 0.0 {
        let sharp = SharpeningState {
            amount: adj.sharpening,
            ..SharpeningState::default()
        };
        apply_sharpening(image, &sharp, Some(mask));
    }
}

/// Step 4 pipeline stage: evaluates each local mask sequentially into reusable
/// worker buffers and applies its local adjustments through `MaskView`.
///
/// When `overlay_mask_id` matches a mask in `masks`, also returns its packed
/// `u8` alpha overlay bytes (even if its local adjustments are still neutral or
/// the mask is temporarily toggled off so the user can inspect geometry).
pub fn apply_masks_stage(
    image: &mut LinearRgbImage,
    masks: &MasksState,
    mask_buf: &mut Vec<f32>,
    comp_buf: &mut Vec<f32>,
    overlay_mask_id: Option<Uuid>,
    effective_monochrome: bool,
) -> Option<Vec<u8>> {
    if masks.is_neutral() {
        return None;
    }

    let width = image.width;
    let height = image.height;
    let mut overlay_alpha: Option<Vec<u8>> = None;

    for mask in &masks.items {
        let wants_overlay = overlay_mask_id == Some(mask.id);
        let should_apply = mask.enabled && !mask.adjustments.is_neutral();
        if !wants_overlay && !should_apply {
            continue;
        }

        evaluate_mask_into(image, mask, mask_buf, comp_buf);

        if wants_overlay {
            overlay_alpha = Some(pack_mask_overlay_alpha(mask_buf, width, height));
        }

        if should_apply {
            if let Some(view) = MaskView::new(width, height, mask_buf) {
                apply_local_adjustments(image, &mask.adjustments, view, effective_monochrome);
            }
        }
    }

    overlay_alpha
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::sidecar::{BrushStroke, MaskComponent};

    fn solid_image(width: usize, height: usize, rgb: [f32; 3]) -> LinearRgbImage {
        let mut data = Vec::with_capacity(width * height * 3);
        for _ in 0..(width * height) {
            data.extend_from_slice(&rgb);
        }
        LinearRgbImage::new(width, height, data).unwrap()
    }

    #[test]
    fn linear_gradient_transitions_smoothly_from_start_to_end() {
        let img = solid_image(100, 100, [0.2, 0.2, 0.2]);
        let mask = LocalMask::new(
            "Top",
            MaskShape::LinearGradient(LinearGradientMask {
                start_x: 0.5,
                start_y: 0.2,
                end_x: 0.5,
                end_y: 0.8,
            }),
        );
        let mut buf = Vec::new();
        let mut comp = Vec::new();
        evaluate_mask_into(&img, &mask, &mut buf, &mut comp);

        // Above start_y (row 5) -> 1.0; midpoint (row 50) -> ~0.5; below end_y (row 95) -> 0.0.
        assert!((buf[5 * 100 + 50] - 1.0).abs() < 1e-4);
        assert!((buf[50 * 100 + 50] - 0.5).abs() < 0.03);
        assert!(buf[95 * 100 + 50].abs() < 1e-4);
    }

    #[test]
    fn radial_gradient_stays_circular_on_non_square_images() {
        let img = solid_image(200, 100, [0.2, 0.2, 0.2]);
        let mask = LocalMask::new(
            "Center",
            MaskShape::RadialGradient(RadialGradientMask {
                center_x: 0.5,
                center_y: 0.5,
                radius_x: 0.2, // 40 px on 200 px long edge
                radius_y: 0.2, // 40 px on 200 px long edge
                angle_deg: 45.0,
                feather: 50.0,
            }),
        );
        let mut buf = Vec::new();
        let mut comp = Vec::new();
        evaluate_mask_into(&img, &mask, &mut buf, &mut comp);

        // Center is 1.0.
        assert!((buf[50 * 200 + 100] - 1.0).abs() < 1e-4);
        // 30 px right vs 30 px down must have equal weight because circle is aspect-correct.
        let right_w = buf[50 * 200 + 130];
        let down_w = buf[80 * 200 + 100];
        assert!(right_w > 0.1 && right_w < 0.95);
        assert!((right_w - down_w).abs() < 0.05);
        // Far corner is 0.0.
        assert_eq!(buf[0], 0.0);
    }

    #[test]
    fn brush_paint_and_erase_work_without_beading() {
        let img = solid_image(100, 100, [0.2, 0.2, 0.2]);
        let mask = LocalMask::new(
            "Brush",
            MaskShape::Brush(BrushMask {
                strokes: vec![
                    BrushStroke {
                        erase: false,
                        radius: 0.1, // 10 px
                        feather: 20.0,
                        flow: 100.0,
                        points: vec![[0.2, 0.5], [0.8, 0.5]],
                    },
                    BrushStroke {
                        erase: true,
                        radius: 0.06,
                        feather: 0.0,
                        flow: 100.0,
                        points: vec![[0.5, 0.5]],
                    },
                ],
            }),
        );
        let mut buf = Vec::new();
        let mut comp = Vec::new();
        evaluate_mask_into(&img, &mask, &mut buf, &mut comp);

        // Along painted stroke at x=30, y=50 -> 1.0.
        assert!((buf[50 * 100 + 30] - 1.0).abs() < 1e-4);
        // Erased center at x=50, y=50 -> 0.0.
        assert!(buf[50 * 100 + 50].abs() < 1e-4);
        // Far away at x=50, y=10 -> 0.0.
        assert_eq!(buf[10 * 100 + 50], 0.0);
    }

    #[test]
    fn luminance_range_preserves_black_and_hdr_boundaries() {
        // 4 pixels: pure black, dark gray, bright gray, HDR highlight (>1.0).
        let img = LinearRgbImage::new(
            4,
            1,
            vec![
                0.0, 0.0, 0.0, // luma_srgb = 0.0
                0.05, 0.05, 0.05, // luma_srgb ~ 0.25
                0.6, 0.6, 0.6, // luma_srgb ~ 0.80
                2.5, 2.5, 2.5, // HDR > 1.0
            ],
        )
        .unwrap();

        let mut buf = Vec::new();
        let mut comp = Vec::new();

        // Shadows mask (min=0.0, max=0.4) must keep pure black at 1.0.
        let shadows = LocalMask::new(
            "Shadows",
            MaskShape::LuminanceRange(LuminanceRangeMask {
                min: 0.0,
                max: 0.4,
                feather: 20.0,
            }),
        );
        evaluate_mask_into(&img, &shadows, &mut buf, &mut comp);
        assert!((buf[0] - 1.0).abs() < 1e-5);
        assert!((buf[1] - 1.0).abs() < 1e-5);
        assert!(buf[2] < 0.05);
        assert_eq!(buf[3], 0.0);

        // Highlights mask (min=0.6, max=1.0) must keep HDR pixel at 1.0.
        let highlights = LocalMask::new(
            "Highlights",
            MaskShape::LuminanceRange(LuminanceRangeMask {
                min: 0.6,
                max: 1.0,
                feather: 20.0,
            }),
        );
        evaluate_mask_into(&img, &highlights, &mut buf, &mut comp);
        assert_eq!(buf[0], 0.0);
        assert!((buf[2] - 1.0).abs() < 1e-5);
        assert!((buf[3] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn compound_add_subtract_intersect_and_local_stage_application() {
        let mut img = solid_image(64, 64, [0.2, 0.2, 0.2]);
        let mut mask = LocalMask::new(
            "Compound",
            MaskShape::LinearGradient(LinearGradientMask {
                start_x: 0.5,
                start_y: 0.0,
                end_x: 0.5,
                end_y: 1.0,
            }),
        );
        // Subtract center circle.
        mask.components.push(MaskComponent::new(
            MaskCombineOp::Subtract,
            MaskShape::RadialGradient(RadialGradientMask {
                center_x: 0.5,
                center_y: 0.2,
                radius_x: 0.15,
                radius_y: 0.15,
                angle_deg: 0.0,
                feather: 0.0,
            }),
        ));
        mask.adjustments.exposure_ev = 1.0;

        let mask_id = mask.id;
        let state = MasksState { items: vec![mask] };
        let mut mask_buf = Vec::new();
        let mut comp_buf = Vec::new();

        let overlay =
            apply_masks_stage(&mut img, &state, &mut mask_buf, &mut comp_buf, Some(mask_id), false);
        assert!(overlay.is_some());
        let alpha = overlay.unwrap();
        assert_eq!(alpha.len(), 64 * 64);

        // Top-left (row 2, col 2) is bright (+1 EV -> ~0.4).
        assert!(img.data[(2 * 64 + 2) * 3] > 0.36);
        assert!(alpha[2 * 64 + 2] > 230);

        // Subtracted circle center (row 13, col 32) remains untouched (~0.2).
        assert!((img.data[(13 * 64 + 32) * 3] - 0.2).abs() < 1e-4);
        assert_eq!(alpha[13 * 64 + 32], 0);

        // Bottom row (row 63) remains untouched (~0.2).
        assert!((img.data[(63 * 64 + 32) * 3] - 0.2).abs() < 0.01);
    }

    #[test]
    fn monochrome_masks_gate_local_wb_vibrance_and_saturation_while_keeping_tone() {
        let mut img = solid_image(16, 16, [0.25, 0.25, 0.25]);
        let mut mask = LocalMask::new(
            "Full",
            MaskShape::LuminanceRange(LuminanceRangeMask {
                min: 0.0,
                max: 1.0,
                feather: 0.0,
            }),
        );
        mask.adjustments.exposure_ev = 1.0;
        mask.adjustments.wb_temperature = 80.0;
        mask.adjustments.wb_tint = 60.0;
        mask.adjustments.vibrance = 80.0;
        mask.adjustments.saturation = 80.0;

        let state = MasksState { items: vec![mask] };
        let mut mask_buf = Vec::new();
        let mut comp_buf = Vec::new();
        apply_masks_stage(&mut img, &state, &mut mask_buf, &mut comp_buf, None, true);

        // Local exposure +1 EV doubled neutral gray to 0.5 while staying strictly neutral (R == G == B).
        assert!((img.data[0] - 0.5).abs() < 1e-4);
        assert!((img.data[0] - img.data[1]).abs() < 1e-5);
        assert!((img.data[1] - img.data[2]).abs() < 1e-5);
    }
}

//! Step 1c — Non-destructive Crop, Straighten, 90° Rotation, and Flip in
//! camera-linear RGB (`f32`), plus exact normalized coordinate transforms
//! shared between the pipeline and Step 1 viewport overlays.
//!
//! Color-space ownership (AGENTS.md):
//! - Input: camera-linear RGB (`f32`, post-lens, post-dust)
//! - Output: camera-linear RGB (`f32`)

use crate::core::sidecar::{CropState, MIN_CROP_SPAN};
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::lens::sample_bicubic_rgb;
use crate::pipeline::parallel::for_each_row_band_mut;

/// Returns `(width, height)` after applying `quarter_turns` (clockwise 90° steps).
pub fn oriented_dimensions(width: usize, height: usize, quarter_turns: u8) -> (usize, usize) {
    if quarter_turns % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    }
}

/// Computes the largest axis-aligned centered crop rectangle `[left, top, right, bottom]`
/// in normalized `[0, 1]` coordinates that fits strictly inside a frame of
/// `aspect_image = w / h` rotated clockwise by `angle_deg`.
pub fn max_inscribed_crop(
    aspect_image: f32,
    angle_deg: f32,
    target_aspect: Option<f32>,
) -> [f32; 4] {
    let a = aspect_image.max(1e-3);
    let r = target_aspect.unwrap_or(a).max(1e-3);
    let theta = angle_deg.to_radians();
    let c = theta.cos().abs();
    let s = theta.sin().abs();

    let hh_from_w = (0.5 * a) / (r * c + s).max(1e-6);
    let hh_from_h = 0.5 / (r * s + c).max(1e-6);
    let hh = hh_from_w.min(hh_from_h);
    let hw = r * hh;

    let half_w = (hw / a).clamp(MIN_CROP_SPAN * 0.5, 0.5);
    let half_h = hh.clamp(MIN_CROP_SPAN * 0.5, 0.5);

    [
        (0.5 - half_w).clamp(0.0, 1.0 - MIN_CROP_SPAN),
        (0.5 - half_h).clamp(0.0, 1.0 - MIN_CROP_SPAN),
        (0.5 + half_w).clamp(MIN_CROP_SPAN, 1.0),
        (0.5 + half_h).clamp(MIN_CROP_SPAN, 1.0),
    ]
}

/// Returns `true` when normalized point `(nx, ny)` in the straightened frame
/// lies inside the valid rotated source image bounds.
pub fn point_inside_rotated_image(nx: f32, ny: f32, aspect_image: f32, angle_deg: f32) -> bool {
    let a = aspect_image.max(1e-3);
    let (ux, uy) = inverse_rotate_centered(nx, ny, a, angle_deg);
    ux.abs() <= a * 0.5 + 1e-4 && uy.abs() <= 0.5 + 1e-4
}

/// Clamps `crop`'s normalized rectangle so all 4 corners lie strictly inside
/// the rotated image bounds (preventing black corner wedges when straightening
/// or dragging handles).
pub fn clamp_crop_to_rotated_bounds(crop: &mut CropState, aspect_image: f32) {
    let a = aspect_image.max(1e-3);
    crop.left = crop.left.clamp(0.0, 1.0 - MIN_CROP_SPAN);
    crop.top = crop.top.clamp(0.0, 1.0 - MIN_CROP_SPAN);
    crop.right = crop.right.clamp(crop.left + MIN_CROP_SPAN, 1.0);
    crop.bottom = crop.bottom.clamp(crop.top + MIN_CROP_SPAN, 1.0);

    if crop.angle_deg.abs() <= 1e-4 {
        return;
    }

    let corners = [
        (crop.left, crop.top),
        (crop.right, crop.top),
        (crop.left, crop.bottom),
        (crop.right, crop.bottom),
    ];
    if corners
        .iter()
        .all(|&(x, y)| point_inside_rotated_image(x, y, a, crop.angle_deg))
    {
        return;
    }

    // Ensure center is inside first by pulling it radially toward (0.5, 0.5).
    let mut cx = 0.5 * (crop.left + crop.right);
    let mut cy = 0.5 * (crop.top + crop.bottom);
    let (cux, cuy) = inverse_rotate_centered(cx, cy, a, crop.angle_deg);
    let center_t = max_scale_for_point(0.0, 0.0, cux, cuy, a * 0.5, 0.5);
    if center_t < 1.0 {
        let s = center_t * 0.99;
        cx = 0.5 + (cx - 0.5) * s;
        cy = 0.5 + (cy - 0.5) * s;
    }

    let (cux, cuy) = inverse_rotate_centered(cx, cy, a, crop.angle_deg);
    let hw = 0.5 * (crop.right - crop.left);
    let hh = 0.5 * (crop.bottom - crop.top);

    let mut scale = 1.0f32;
    for &(sx, sy) in &[(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let (pux, puy) = inverse_rotate_centered(cx + sx * hw, cy + sy * hh, a, crop.angle_deg);
        let t = max_scale_for_point(cux, cuy, pux - cux, puy - cuy, a * 0.5, 0.5);
        scale = scale.min(t);
    }

    let new_hw = hw * scale;
    let new_hh = hh * scale;
    if new_hw * 2.0 < MIN_CROP_SPAN || new_hh * 2.0 < MIN_CROP_SPAN {
        let current_aspect = ((crop.right - crop.left) * a) / (crop.bottom - crop.top).max(1e-4);
        let inscribed = max_inscribed_crop(a, crop.angle_deg, Some(current_aspect));
        crop.left = inscribed[0];
        crop.top = inscribed[1];
        crop.right = inscribed[2];
        crop.bottom = inscribed[3];
    } else {
        crop.left = (cx - new_hw).clamp(0.0, 1.0 - MIN_CROP_SPAN);
        crop.top = (cy - new_hh).clamp(0.0, 1.0 - MIN_CROP_SPAN);
        crop.right = (cx + new_hw).clamp(crop.left + MIN_CROP_SPAN, 1.0);
        crop.bottom = (cy + new_hh).clamp(crop.top + MIN_CROP_SPAN, 1.0);
    }
}

/// Maps a point in pre-crop normalized `[0, 1]^2` coordinates into the
/// post-crop (or `CropPreview` when `apply_crop_rect == false`) normalized
/// `[0, 1]^2` coordinate space.
pub fn pre_crop_to_post_crop(
    point: [f32; 2],
    crop: &CropState,
    pre_dims: [usize; 2],
    apply_crop_rect: bool,
) -> [f32; 2] {
    let (ox, oy) = apply_orientation_norm(
        point[0],
        point[1],
        crop.quarter_turns,
        crop.flip_horizontal,
        crop.flip_vertical,
    );
    let (wo, ho) = oriented_dimensions(pre_dims[0].max(1), pre_dims[1].max(1), crop.quarter_turns);
    let aspect = wo as f32 / ho as f32;
    let (rx, ry) = forward_rotate_norm(ox, oy, aspect, crop.angle_deg);

    if apply_crop_rect {
        let cw = (crop.right - crop.left).max(MIN_CROP_SPAN);
        let ch = (crop.bottom - crop.top).max(MIN_CROP_SPAN);
        [(rx - crop.left) / cw, (ry - crop.top) / ch]
    } else {
        [rx, ry]
    }
}

/// Inverse of [`pre_crop_to_post_crop`]: maps a point from post-crop (or
/// `CropPreview`) normalized `[0, 1]^2` back to pre-crop normalized `[0, 1]^2`.
pub fn post_crop_to_pre_crop(
    point: [f32; 2],
    crop: &CropState,
    pre_dims: [usize; 2],
    apply_crop_rect: bool,
) -> [f32; 2] {
    let (rx, ry) = if apply_crop_rect {
        let cw = (crop.right - crop.left).max(MIN_CROP_SPAN);
        let ch = (crop.bottom - crop.top).max(MIN_CROP_SPAN);
        (crop.left + point[0] * cw, crop.top + point[1] * ch)
    } else {
        (point[0], point[1])
    };

    let (wo, ho) = oriented_dimensions(pre_dims[0].max(1), pre_dims[1].max(1), crop.quarter_turns);
    let aspect = wo as f32 / ho as f32;
    let (ox, oy) = inverse_rotate_norm(rx, ry, aspect, crop.angle_deg);
    let (px, py) = undo_orientation_norm(
        ox,
        oy,
        crop.quarter_turns,
        crop.flip_horizontal,
        crop.flip_vertical,
    );
    [px, py]
}

/// Applies Step 1c Crop, Straighten, 90° Rotation, and Flip in camera-linear RGB.
///
/// Returns `None` when no geometric operation is needed (caller reuses `source`
/// with zero copy).
///
/// - When `apply_crop_rect == true` (`RenderMode::Final`), slices to the crop
///   rectangle using exact pixel mapping for `angle_deg == 0.0` or Catmull-Rom
///   bicubic resampling for non-zero straighten angles.
/// - When `apply_crop_rect == false` (`RenderMode::CropPreview`), renders the
///   full oriented + straightened canvas (using fast bilinear resampling when
///   rotated) so the viewport can render a 60 FPS interactive crop overlay.
pub fn apply_crop_and_straighten(
    source: &LinearRgbImage,
    crop: &CropState,
    apply_crop_rect: bool,
    high_quality: bool,
) -> Option<LinearRgbImage> {
    if apply_crop_rect && crop.is_neutral() {
        return None;
    }
    if !apply_crop_rect && !crop.has_orientation_or_straighten() {
        return None;
    }

    let (wo, ho) = oriented_dimensions(source.width, source.height, crop.quarter_turns);
    let (crop_left, crop_top, crop_right, crop_bottom) = if apply_crop_rect {
        (crop.left, crop.top, crop.right, crop.bottom)
    } else {
        (0.0, 0.0, 1.0, 1.0)
    };

    // Fast exact-pixel path when no arbitrary-angle rotation is active.
    if crop.angle_deg.abs() <= 1e-4 {
        let x0 = (crop_left * wo as f32).round().clamp(0.0, (wo - 1) as f32) as usize;
        let y0 = (crop_top * ho as f32).round().clamp(0.0, (ho - 1) as f32) as usize;
        let x1 = (crop_right * wo as f32)
            .round()
            .clamp((x0 + 1) as f32, wo as f32) as usize;
        let y1 = (crop_bottom * ho as f32)
            .round()
            .clamp((y0 + 1) as f32, ho as f32) as usize;
        let out_w = (x1 - x0).max(1);
        let out_h = (y1 - y0).max(1);
        let mut data = vec![0.0f32; out_w * out_h * 3];

        for oy in 0..out_h {
            let oriented_y = y0 + oy;
            let dst_row = oy * out_w * 3;
            for ox in 0..out_w {
                let oriented_x = x0 + ox;
                let (sx, sy) = undo_orientation_px(
                    oriented_x,
                    oriented_y,
                    wo,
                    ho,
                    crop.quarter_turns,
                    crop.flip_horizontal,
                    crop.flip_vertical,
                );
                let src = (sy * source.width + sx) * 3;
                let dst = dst_row + ox * 3;
                data[dst] = source.data[src];
                data[dst + 1] = source.data[src + 1];
                data[dst + 2] = source.data[src + 2];
            }
        }
        return Some(LinearRgbImage {
            width: out_w,
            height: out_h,
            data,
        });
    }

    // General rotated backward-mapping pass.
    let out_w = ((crop_right - crop_left) * wo as f32).round().max(1.0) as usize;
    let out_h = ((crop_bottom - crop_top) * ho as f32).round().max(1.0) as usize;
    let mut data = vec![0.0f32; out_w * out_h * 3];

    let theta = crop.angle_deg.to_radians();
    let cos_t = theta.cos();
    let sin_t = theta.sin();

    let wo_f = wo as f32;
    let ho_f = ho as f32;
    let cx_o = (wo_f - 1.0) * 0.5;
    let cy_o = (ho_f - 1.0) * 0.5;

    let origin_x = crop_left * wo_f;
    let origin_y = crop_top * ho_f;
    let step_x = ((crop_right - crop_left) * wo_f) / out_w as f32;
    let step_y = ((crop_bottom - crop_top) * ho_f) / out_h as f32;

    let src_max_x = (source.width - 1) as f32;
    let src_max_y = (source.height - 1) as f32;
    let ori_max_x = (wo - 1) as f32;
    let ori_max_y = (ho - 1) as f32;

    for_each_row_band_mut(&mut data, out_h, out_w * 3, |start_row, band| {
        let row_stride = out_w * 3;
        for (local_y, row_rgb) in band.chunks_exact_mut(row_stride).enumerate() {
            let oy = start_row + local_y;
            let dy = (origin_y + (oy as f32 + 0.5) * step_y - 0.5) - cy_o;
            let row_pixels = row_rgb.as_chunks_mut::<3>().0;
            for (ox, pixel) in row_pixels.iter_mut().enumerate() {
                let dx = (origin_x + (ox as f32 + 0.5) * step_x - 0.5) - cx_o;

                // Inverse clockwise rotation in pixel space.
                let ux = cx_o + dx * cos_t + dy * sin_t;
                let uy = cy_o - dx * sin_t + dy * cos_t;

                if ux < -0.5 || ux > ori_max_x + 0.5 || uy < -0.5 || uy > ori_max_y + 0.5 {
                    continue;
                }

                let nx_o = if ori_max_x > 0.0 { ux / ori_max_x } else { 0.0 };
                let ny_o = if ori_max_y > 0.0 { uy / ori_max_y } else { 0.0 };
                let (nx_s, ny_s) = undo_orientation_norm(
                    nx_o,
                    ny_o,
                    crop.quarter_turns,
                    crop.flip_horizontal,
                    crop.flip_vertical,
                );
                let sx = (nx_s * src_max_x).clamp(0.0, src_max_x);
                let sy = (ny_s * src_max_y).clamp(0.0, src_max_y);

                *pixel = if high_quality {
                    sample_bicubic_rgb(source, sx, sy)
                } else {
                    sample_bilinear_rgb(source, sx, sy)
                };
            }
        }
    });

    Some(LinearRgbImage {
        width: out_w,
        height: out_h,
        data,
    })
}

fn apply_orientation_norm(
    x: f32,
    y: f32,
    quarter_turns: u8,
    flip_h: bool,
    flip_v: bool,
) -> (f32, f32) {
    let (mut rx, mut ry) = match quarter_turns % 4 {
        0 => (x, y),
        1 => (1.0 - y, x),
        2 => (1.0 - x, 1.0 - y),
        _ => (y, 1.0 - x),
    };
    if flip_h {
        rx = 1.0 - rx;
    }
    if flip_v {
        ry = 1.0 - ry;
    }
    (rx, ry)
}

fn undo_orientation_norm(
    mut x: f32,
    mut y: f32,
    quarter_turns: u8,
    flip_h: bool,
    flip_v: bool,
) -> (f32, f32) {
    if flip_h {
        x = 1.0 - x;
    }
    if flip_v {
        y = 1.0 - y;
    }
    match quarter_turns % 4 {
        0 => (x, y),
        1 => (y, 1.0 - x),
        2 => (1.0 - x, 1.0 - y),
        _ => (1.0 - y, x),
    }
}

#[inline]
fn undo_orientation_px(
    mut x: usize,
    mut y: usize,
    wo: usize,
    ho: usize,
    quarter_turns: u8,
    flip_h: bool,
    flip_v: bool,
) -> (usize, usize) {
    if flip_h {
        x = wo - 1 - x;
    }
    if flip_v {
        y = ho - 1 - y;
    }
    match quarter_turns % 4 {
        0 => (x, y),
        1 => (y, wo - 1 - x),
        2 => (wo - 1 - x, ho - 1 - y),
        _ => (ho - 1 - y, x),
    }
}

#[inline]
fn forward_rotate_norm(nx: f32, ny: f32, aspect: f32, angle_deg: f32) -> (f32, f32) {
    if angle_deg.abs() <= 1e-5 {
        return (nx, ny);
    }
    let theta = angle_deg.to_radians();
    let c = theta.cos();
    let s = theta.sin();
    let dx = (nx - 0.5) * aspect;
    let dy = ny - 0.5;
    let rx = dx * c - dy * s;
    let ry = dx * s + dy * c;
    (0.5 + rx / aspect, 0.5 + ry)
}

#[inline]
fn inverse_rotate_centered(nx: f32, ny: f32, aspect: f32, angle_deg: f32) -> (f32, f32) {
    let theta = angle_deg.to_radians();
    let c = theta.cos();
    let s = theta.sin();
    let dx = (nx - 0.5) * aspect;
    let dy = ny - 0.5;
    (dx * c + dy * s, -dx * s + dy * c)
}

#[inline]
fn inverse_rotate_norm(nx: f32, ny: f32, aspect: f32, angle_deg: f32) -> (f32, f32) {
    if angle_deg.abs() <= 1e-5 {
        return (nx, ny);
    }
    let (ux, uy) = inverse_rotate_centered(nx, ny, aspect, angle_deg);
    (0.5 + ux / aspect, 0.5 + uy)
}

fn max_scale_for_point(ox: f32, oy: f32, dx: f32, dy: f32, limit_x: f32, limit_y: f32) -> f32 {
    let mut t = 1.0f32;
    if dx.abs() > 1e-6 {
        let bound = if dx > 0.0 {
            (limit_x - ox) / dx
        } else {
            (-limit_x - ox) / dx
        };
        t = t.min(bound.max(0.0));
    }
    if dy.abs() > 1e-6 {
        let bound = if dy > 0.0 {
            (limit_y - oy) / dy
        } else {
            (-limit_y - oy) / dy
        };
        t = t.min(bound.max(0.0));
    }
    t.clamp(0.0, 1.0)
}

#[inline]
fn sample_bilinear_rgb(image: &LinearRgbImage, x: f32, y: f32) -> [f32; 3] {
    let w = image.width;
    let h = image.height;
    let x0 = (x.floor() as isize).clamp(0, (w - 1) as isize) as usize;
    let y0 = (y.floor() as isize).clamp(0, (h - 1) as isize) as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = (x - x0 as f32).clamp(0.0, 1.0);
    let fy = (y - y0 as f32).clamp(0.0, 1.0);
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;

    let p00 = (y0 * w + x0) * 3;
    let p10 = (y0 * w + x1) * 3;
    let p01 = (y1 * w + x0) * 3;
    let p11 = (y1 * w + x1) * 3;

    [
        image.data[p00] * w00
            + image.data[p10] * w10
            + image.data[p01] * w01
            + image.data[p11] * w11,
        image.data[p00 + 1] * w00
            + image.data[p10 + 1] * w10
            + image.data[p01 + 1] * w01
            + image.data[p11 + 1] * w11,
        image.data[p00 + 2] * w00
            + image.data[p10 + 2] * w10
            + image.data[p01 + 2] * w01
            + image.data[p11 + 2] * w11,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_crop_returns_none() {
        let img = LinearRgbImage::new(8, 6, vec![0.5; 8 * 6 * 3]).unwrap();
        assert!(apply_crop_and_straighten(&img, &CropState::default(), true, true).is_none());
        assert!(apply_crop_and_straighten(&img, &CropState::default(), false, false).is_none());
    }

    #[test]
    fn quarter_turn_and_flip_preserve_exact_pixels() {
        // 2x3 image with unique pixel values.
        let mut data = Vec::new();
        for i in 0..6 {
            let v = (i + 1) as f32 / 10.0;
            data.extend_from_slice(&[v, v, v]);
        }
        let img = LinearRgbImage::new(2, 3, data).unwrap();
        let crop = CropState {
            quarter_turns: 1,
            ..CropState::default()
        };
        let rotated = apply_crop_and_straighten(&img, &crop, true, true).unwrap();
        assert_eq!(rotated.width, 3);
        assert_eq!(rotated.height, 2);
        // Original top-left (0, 0) = 0.1 moves to top-right (2, 0) after 90° CW.
        assert!((rotated.data[2 * 3] - 0.1).abs() < 1e-6);
        // Original bottom-left (0, 2) = 0.5 moves to top-left (0, 0).
        assert!((rotated.data[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn max_inscribed_crop_keeps_all_four_corners_inside_rotated_bounds() {
        for angle in [-45.0, -15.0, -3.5, 0.0, 7.2, 30.0, 45.0] {
            let rect = max_inscribed_crop(1.5, angle, Some(1.5));
            for &(x, y) in &[
                (rect[0], rect[1]),
                (rect[2], rect[1]),
                (rect[0], rect[3]),
                (rect[2], rect[3]),
            ] {
                assert!(
                    point_inside_rotated_image(x, y, 1.5, angle),
                    "corner ({x}, {y}) outside at angle={angle}"
                );
            }
        }
    }

    #[test]
    fn coordinate_round_trip_matches_across_turns_flips_angle_and_crop() {
        let crop = CropState {
            left: 0.15,
            top: 0.12,
            right: 0.85,
            bottom: 0.88,
            angle_deg: 6.5,
            quarter_turns: 1,
            flip_horizontal: true,
            flip_vertical: false,
            ..CropState::default()
        };
        let dims = [1200, 800];
        let p = [0.42, 0.63];
        let forward = pre_crop_to_post_crop(p, &crop, dims, true);
        let back = post_crop_to_pre_crop(forward, &crop, dims, true);
        assert!((back[0] - p[0]).abs() < 1e-5, "x mismatch: {back:?}");
        assert!((back[1] - p[1]).abs() < 1e-5, "y mismatch: {back:?}");
    }
}

//! Pure-Rust Multi-Scale Laplacian Pyramid Focus Stacking in camera-linear
//! `f32` RGB.
//!
//! - **Streaming O(1) peak RAM:** [`FocusAccumulator`] stores only the running
//!   fused Burt-Adelson Laplacian pyramid + weight pyramid (~1.33× a single
//!   image), ingesting one aligned full-resolution frame at a time.
//! - **HDR-safe chained re-stacking (`HDR -> Focus`):** Computes focus
//!   sharpness energy on **log-compressed luminance**
//!   `ln(1 + 4 * max(Y, 0))` so bright HDR highlights (`Y > 1.0`) never drown
//!   out midtone detail during focus selection, while fusing the unbounded
//!   `f32` linear RGB pixels directly.
//! - **Diagnostic Depth Map:** Records the winning frame index per pixel so the
//!   Stack modal can render a false-color `Depth Map` overlay.

use crate::pipeline::color::linear_luminance;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::parallel::for_each_row_band_mut;

/// Smoothing strength applied to the per-frame sharpness weight map.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusSmoothness {
    Low,
    #[default]
    Medium,
    High,
}

impl FocusSmoothness {
    pub const ALL: [Self; 3] = [Self::Low, Self::Medium, Self::High];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
        }
    }

    fn base_radius_at_2048(self) -> f32 {
        match self {
            Self::Low => 2.0,
            Self::Medium => 5.0,
            Self::High => 10.0,
        }
    }
}

struct RgbLevel {
    width: usize,
    height: usize,
    data: Vec<f32>,
}

struct WeightLevel {
    width: usize,
    height: usize,
    data: Vec<f32>,
}

/// Streaming O(1)-RAM Burt-Adelson Laplacian pyramid focus stacker.
pub struct FocusAccumulator {
    width: usize,
    height: usize,
    smoothness: FocusSmoothness,
    fused_lap: Vec<RgbLevel>,
    weight_sum: Vec<WeightLevel>,
    best_energy: Vec<f32>,
    depth_index: Vec<u8>,
    frame_count: usize,
}

impl FocusAccumulator {
    pub fn new(width: usize, height: usize, smoothness: FocusSmoothness) -> Self {
        let levels = pyramid_level_count(width, height);
        let mut fused_lap = Vec::with_capacity(levels);
        let mut weight_sum = Vec::with_capacity(levels);
        let mut w = width;
        let mut h = height;
        for _ in 0..levels {
            fused_lap.push(RgbLevel {
                width: w,
                height: h,
                data: vec![0.0_f32; w * h * 3],
            });
            weight_sum.push(WeightLevel {
                width: w,
                height: h,
                data: vec![0.0_f32; w * h],
            });
            w = w.div_ceil(2);
            h = h.div_ceil(2);
        }
        Self {
            width,
            height,
            smoothness,
            fused_lap,
            weight_sum,
            best_energy: vec![-1.0_f32; width * height],
            depth_index: vec![0u8; width * height],
            frame_count: 0,
        }
    }

    /// Streams one aligned camera-linear frame into the running Laplacian
    /// pyramid and immediately drops all per-frame temporaries.
    pub fn push_frame(&mut self, frame: &LinearRgbImage, frame_idx: usize) {
        if frame.width != self.width || frame.height != self.height || self.width == 0 || self.height == 0 {
            return;
        }
        let levels = self.fused_lap.len();

        // 1. Log-compressed luminance focus sharpness energy (HDR-balanced).
        let log_luma = compute_log_luma(frame);
        let raw_energy = compute_focus_energy(&log_luma, self.width, self.height);
        let long_edge = self.width.max(self.height) as f32;
        let blur_radius = ((long_edge / 2048.0) * self.smoothness.base_radius_at_2048())
            .round()
            .clamp(1.0, 24.0) as usize;
        let energy = separable_box_blur(&raw_energy, self.width, self.height, blur_radius);

        // Record winning frame per pixel for diagnostic Depth Map.
        let idx_u8 = frame_idx.min(255) as u8;
        for (i, &e) in energy.iter().enumerate() {
            if e > self.best_energy[i] {
                self.best_energy[i] = e;
                self.depth_index[i] = idx_u8;
            }
        }

        // 2. Build sharpness weight pyramid (sharper frames strongly win fine
        //    Laplacian bands; coarse bands blend smoothly to avoid halos).
        let mut w_base = Vec::with_capacity(energy.len());
        for &e in &energy {
            let v = e.max(0.0) + 1e-6;
            w_base.push(v * v);
        }
        let weight_pyr = build_weight_pyramid(w_base, self.width, self.height, levels);

        // 3. Build RGB Laplacian pyramid of this frame (preserving HDR > 1.0).
        let lap_pyr = build_rgb_laplacian_pyramid(frame, levels);

        // 4. Accumulate into running pyramid.
        let last_level = levels.saturating_sub(1);
        for lvl in 0..levels {
            let dst_rgb = &mut self.fused_lap[lvl].data;
            let dst_w = &mut self.weight_sum[lvl].data;
            let src_rgb = &lap_pyr[lvl].data;
            let src_w = &weight_pyr[lvl].data;
            let is_base = lvl == last_level;

            for (p, &w_raw) in src_w.iter().enumerate() {
                // Coarsest residual level uses softer square-root weighting so
                // global illumination transitions remain completely seamless.
                let w = if is_base { w_raw.sqrt() } else { w_raw };
                let idx = p * 3;
                dst_rgb[idx] += w * src_rgb[idx];
                dst_rgb[idx + 1] += w * src_rgb[idx + 1];
                dst_rgb[idx + 2] += w * src_rgb[idx + 2];
                dst_w[p] += w;
            }
        }
        self.frame_count += 1;
    }

    /// Collapses the fused Laplacian pyramid back into a camera-linear `f32`
    /// `LinearRgbImage` (preserving unbounded HDR values `> 1.0`) and returns
    /// `(fused_image, depth_index_u8)`.
    pub fn finish(mut self) -> (LinearRgbImage, Vec<u8>) {
        if self.fused_lap.is_empty() {
            return (
                LinearRgbImage {
                    width: self.width,
                    height: self.height,
                    data: Vec::new(),
                },
                self.depth_index,
            );
        }

        // Normalize every level by accumulated weights.
        for (rgb_lvl, w_lvl) in self.fused_lap.iter_mut().zip(self.weight_sum.iter()) {
            for (p, &w) in w_lvl.data.iter().enumerate() {
                if w > 1e-12 {
                    let inv = 1.0 / w;
                    let idx = p * 3;
                    rgb_lvl.data[idx] *= inv;
                    rgb_lvl.data[idx + 1] *= inv;
                    rgb_lvl.data[idx + 2] *= inv;
                }
            }
        }

        // Collapse coarse -> fine.
        let mut current = self.fused_lap.pop().expect("non-empty pyramid");
        while let Some(mut finer) = self.fused_lap.pop() {
            let up = upsample_rgb(&current, finer.width, finer.height);
            for (dst, &u) in finer.data.iter_mut().zip(up.iter()) {
                *dst += u;
            }
            current = finer;
        }

        // Clamp negative pyramid ringing at 0.0 while preserving HDR headroom > 1.0.
        for v in &mut current.data {
            if !v.is_finite() || *v < 0.0 {
                *v = 0.0;
            }
        }

        (
            LinearRgbImage {
                width: current.width,
                height: current.height,
                data: current.data,
            },
            self.depth_index,
        )
    }
}

/// Convenience helper for fusing an in-memory slice of aligned preview frames.
pub fn merge_focus_frames(
    frames: &[LinearRgbImage],
    smoothness: FocusSmoothness,
) -> Option<(LinearRgbImage, Vec<u8>)> {
    let first = frames.first()?;
    let mut acc = FocusAccumulator::new(first.width, first.height, smoothness);
    for (i, frame) in frames.iter().enumerate() {
        acc.push_frame(frame, i);
    }
    Some(acc.finish())
}

/// Maps per-pixel winning frame index (`0..frame_count`) into a clean
/// perceptual false-color RGB8 map for the Stack modal's `Depth Map` view.
pub fn render_depth_map_rgb8(depth_index: &[u8], frame_count: usize) -> Vec<u8> {
    let denom = frame_count.saturating_sub(1).max(1) as f32;
    let mut rgb8 = vec![0u8; depth_index.len() * 3];
    for (dst, &idx) in rgb8.as_chunks_mut::<3>().0.iter_mut().zip(depth_index.iter()) {
        let t = (f32::from(idx) / denom).clamp(0.0, 1.0);
        let c = viridis_stop(t);
        dst[0] = c[0];
        dst[1] = c[1];
        dst[2] = c[2];
    }
    rgb8
}

fn viridis_stop(t: f32) -> [u8; 3] {
    const STOPS: [[f32; 3]; 5] = [
        [68.0, 1.0, 84.0],
        [59.0, 82.0, 139.0],
        [33.0, 145.0, 140.0],
        [94.0, 201.0, 98.0],
        [253.0, 231.0, 37.0],
    ];
    let scaled = t * (STOPS.len() - 1) as f32;
    let i = (scaled.floor() as usize).min(STOPS.len() - 2);
    let f = scaled - i as f32;
    [
        (STOPS[i][0] + f * (STOPS[i + 1][0] - STOPS[i][0])) as u8,
        (STOPS[i][1] + f * (STOPS[i + 1][1] - STOPS[i][1])) as u8,
        (STOPS[i][2] + f * (STOPS[i + 1][2] - STOPS[i][2])) as u8,
    ]
}

fn pyramid_level_count(width: usize, height: usize) -> usize {
    let min_dim = width.min(height);
    if min_dim < 16 {
        return 1;
    }
    let mut levels = 1usize;
    let mut d = min_dim;
    while d >= 32 && levels < 7 {
        d = d.div_ceil(2);
        levels += 1;
    }
    levels
}

fn compute_log_luma(image: &LinearRgbImage) -> Vec<f32> {
    let mut out = Vec::with_capacity(image.width * image.height);
    for px in image.data.as_chunks::<3>().0 {
        let y = linear_luminance(px[0], px[1], px[2]);
        let clean = if y.is_finite() && y > 0.0 { y } else { 0.0 };
        out.push((1.0 + 4.0 * clean).ln());
    }
    out
}

/// Combined modified-Laplacian + Tenengrad (Sobel) focus sharpness measure.
fn compute_focus_energy(luma: &[f32], w: usize, h: usize) -> Vec<f32> {
    let mut energy = vec![0.0_f32; w * h];
    if w < 3 || h < 3 {
        return energy;
    }

    for_each_row_band_mut(&mut energy, h, w, |start_row, band| {
        for (local_y, row_out) in band.chunks_exact_mut(w).enumerate() {
            let y = start_row + local_y;
            let ym = y.saturating_sub(1) * w;
            let y0 = y * w;
            let yp = (y + 1).min(h - 1) * w;

            for (x, slot) in row_out.iter_mut().enumerate() {
                let xm = x.saturating_sub(1);
                let xp = (x + 1).min(w - 1);

                let c = luma[y0 + x];
                let ml = (2.0 * c - luma[y0 + xm] - luma[y0 + xp]).abs()
                    + (2.0 * c - luma[ym + x] - luma[yp + x]).abs();

                let gx = (luma[ym + xp] + 2.0 * luma[y0 + xp] + luma[yp + xp])
                    - (luma[ym + xm] + 2.0 * luma[y0 + xm] + luma[yp + xm]);
                let gy = (luma[yp + xm] + 2.0 * luma[yp + x] + luma[yp + xp])
                    - (luma[ym + xm] + 2.0 * luma[ym + x] + luma[ym + xp]);

                *slot = ml * ml + 0.0625 * (gx * gx + gy * gy);
            }
        }
    });
    energy
}

fn separable_box_blur(src: &[f32], w: usize, h: usize, radius: usize) -> Vec<f32> {
    if radius == 0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let window = (2 * radius + 1) as f32;
    let inv_w = 1.0 / window;
    let mut temp = vec![0.0_f32; w * h];

    // Horizontal pass.
    for_each_row_band_mut(&mut temp, h, w, |start_row, band| {
        for (local_y, dst_row) in band.chunks_exact_mut(w).enumerate() {
            let src_row = &src[(start_row + local_y) * w..(start_row + local_y + 1) * w];
            let mut acc = src_row[0] * (radius as f32 + 1.0);
            for dx in 1..=radius {
                acc += src_row[dx.min(w - 1)];
            }
            for x in 0..w {
                dst_row[x] = acc * inv_w;
                let remove = src_row[x.saturating_sub(radius)];
                let add = src_row[(x + radius + 1).min(w - 1)];
                acc += add - remove;
            }
        }
    });

    // Vertical pass.
    let mut out = vec![0.0_f32; w * h];
    for x in 0..w {
        let mut acc = temp[x] * (radius as f32 + 1.0);
        for dy in 1..=radius {
            acc += temp[dy.min(h - 1) * w + x];
        }
        for y in 0..h {
            out[y * w + x] = acc * inv_w;
            let remove = temp[y.saturating_sub(radius) * w + x];
            let add = temp[(y + radius + 1).min(h - 1) * w + x];
            acc += add - remove;
        }
    }
    out
}

fn build_weight_pyramid(base: Vec<f32>, w: usize, h: usize, levels: usize) -> Vec<WeightLevel> {
    let mut pyr = Vec::with_capacity(levels);
    pyr.push(WeightLevel {
        width: w,
        height: h,
        data: base,
    });
    for _ in 1..levels {
        let prev = pyr.last().expect("non-empty weight pyramid");
        pyr.push(downsample_weight(prev));
    }
    pyr
}

fn downsample_weight(src: &WeightLevel) -> WeightLevel {
    let dw = src.width.div_ceil(2);
    let dh = src.height.div_ceil(2);
    let mut out = vec![0.0_f32; dw * dh];
    const K: [f32; 5] = [0.0625, 0.25, 0.375, 0.25, 0.0625];

    // Separable 5-tap Burt-Adelson horizontal blur -> vertical decimate.
    let mut horiz = vec![0.0_f32; dw * src.height];
    for y in 0..src.height {
        let srow = y * src.width;
        let hrow = y * dw;
        for dx in 0..dw {
            let cx = (dx * 2) as isize;
            let mut sum = 0.0_f32;
            for (ki, &kw) in K.iter().enumerate() {
                let sx = (cx + ki as isize - 2).clamp(0, (src.width - 1) as isize) as usize;
                sum += kw * src.data[srow + sx];
            }
            horiz[hrow + dx] = sum;
        }
    }
    for dy in 0..dh {
        let cy = (dy * 2) as isize;
        let drow = dy * dw;
        for dx in 0..dw {
            let mut sum = 0.0_f32;
            for (ki, &kw) in K.iter().enumerate() {
                let sy = (cy + ki as isize - 2).clamp(0, (src.height - 1) as isize) as usize;
                sum += kw * horiz[sy * dw + dx];
            }
            out[drow + dx] = sum;
        }
    }
    WeightLevel {
        width: dw,
        height: dh,
        data: out,
    }
}

fn build_rgb_laplacian_pyramid(frame: &LinearRgbImage, levels: usize) -> Vec<RgbLevel> {
    let mut gaussian = Vec::with_capacity(levels);
    gaussian.push(RgbLevel {
        width: frame.width,
        height: frame.height,
        data: frame.data.clone(),
    });
    for _ in 1..levels {
        let prev = gaussian.last().expect("non-empty gaussian pyramid");
        gaussian.push(downsample_rgb(prev));
    }

    let mut laplacian = Vec::with_capacity(levels);
    for i in 0..(levels - 1) {
        let fine = &gaussian[i];
        let coarse = &gaussian[i + 1];
        let up = upsample_rgb(coarse, fine.width, fine.height);
        let mut band = vec![0.0_f32; fine.data.len()];
        for ((dst, &f), &u) in band.iter_mut().zip(fine.data.iter()).zip(up.iter()) {
            *dst = f - u;
        }
        laplacian.push(RgbLevel {
            width: fine.width,
            height: fine.height,
            data: band,
        });
    }
    laplacian.push(gaussian.pop().expect("non-empty gaussian pyramid"));
    laplacian
}

fn downsample_rgb(src: &RgbLevel) -> RgbLevel {
    let dw = src.width.div_ceil(2);
    let dh = src.height.div_ceil(2);
    const K: [f32; 5] = [0.0625, 0.25, 0.375, 0.25, 0.0625];

    let mut horiz = vec![0.0_f32; dw * src.height * 3];
    let h_stride = dw * 3;
    for_each_row_band_mut(&mut horiz, src.height, h_stride, |start_row, band| {
        let max_x = (src.width - 1) as isize;
        for (local_y, dst_row) in band.chunks_exact_mut(h_stride).enumerate() {
            let srow = (start_row + local_y) * src.width;
            for (dx, px) in dst_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let cx = (dx * 2) as isize;
                let mut acc = [0.0_f32; 3];
                for (ki, &kw) in K.iter().enumerate() {
                    let sx = (cx + ki as isize - 2).clamp(0, max_x) as usize;
                    let idx = (srow + sx) * 3;
                    acc[0] += kw * src.data[idx];
                    acc[1] += kw * src.data[idx + 1];
                    acc[2] += kw * src.data[idx + 2];
                }
                px[0] = acc[0];
                px[1] = acc[1];
                px[2] = acc[2];
            }
        }
    });

    let mut out = vec![0.0_f32; dw * dh * 3];
    for_each_row_band_mut(&mut out, dh, h_stride, |start_row, band| {
        let max_y = (src.height - 1) as isize;
        for (local_y, dst_row) in band.chunks_exact_mut(h_stride).enumerate() {
            let cy = ((start_row + local_y) * 2) as isize;
            for (dx, px) in dst_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let mut acc = [0.0_f32; 3];
                for (ki, &kw) in K.iter().enumerate() {
                    let sy = (cy + ki as isize - 2).clamp(0, max_y) as usize;
                    let idx = (sy * dw + dx) * 3;
                    acc[0] += kw * horiz[idx];
                    acc[1] += kw * horiz[idx + 1];
                    acc[2] += kw * horiz[idx + 2];
                }
                px[0] = acc[0];
                px[1] = acc[1];
                px[2] = acc[2];
            }
        }
    });

    RgbLevel {
        width: dw,
        height: dh,
        data: out,
    }
}

fn upsample_rgb(src: &RgbLevel, dst_w: usize, dst_h: usize) -> Vec<f32> {
    let mut out = vec![0.0_f32; dst_w * dst_h * 3];
    let row_stride = dst_w * 3;
    let sw = src.width;
    let sh = src.height;
    let src_data = &src.data;

    for_each_row_band_mut(&mut out, dst_h, row_stride, |start_row, band| {
        for (local_y, dst_row) in band.chunks_exact_mut(row_stride).enumerate() {
            let y = start_row + local_y;
            let sy = (y as f32) * 0.5;
            let y0 = (sy.floor() as usize).min(sh - 1);
            let y1 = (y0 + 1).min(sh - 1);
            let fy = (sy - y0 as f32).clamp(0.0, 1.0);
            let r0 = y0 * sw;
            let r1 = y1 * sw;

            for (x, px) in dst_row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let sx = (x as f32) * 0.5;
                let x0 = (sx.floor() as usize).min(sw - 1);
                let x1 = (x0 + 1).min(sw - 1);
                let fx = (sx - x0 as f32).clamp(0.0, 1.0);

                let i00 = (r0 + x0) * 3;
                let i10 = (r0 + x1) * 3;
                let i01 = (r1 + x0) * 3;
                let i11 = (r1 + x1) * 3;

                let w00 = (1.0 - fx) * (1.0 - fy);
                let w10 = fx * (1.0 - fy);
                let w01 = (1.0 - fx) * fy;
                let w11 = fx * fy;

                px[0] = src_data[i00] * w00
                    + src_data[i10] * w10
                    + src_data[i01] * w01
                    + src_data[i11] * w11;
                px[1] = src_data[i00 + 1] * w00
                    + src_data[i10 + 1] * w10
                    + src_data[i01 + 1] * w01
                    + src_data[i11 + 1] * w11;
                px[2] = src_data[i00 + 2] * w00
                    + src_data[i10 + 2] * w10
                    + src_data[i01 + 2] * w01
                    + src_data[i11 + 2] * w11;
            }
        }
    });

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_stack_fuses_two_half_sharp_frames_and_builds_accurate_depth_map() {
        let w = 64;
        let h = 48;
        let mut frame_left_sharp = vec![0.25_f32; w * h * 3];
        let mut frame_right_sharp = vec![0.25_f32; w * h * 3];

        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 3;
                let checker = if ((x / 2) + (y / 2)) % 2 == 0 {
                    0.75
                } else {
                    0.15
                };
                if x < w / 2 {
                    frame_left_sharp[idx..idx + 3].copy_from_slice(&[checker, checker, checker]);
                    frame_right_sharp[idx..idx + 3].copy_from_slice(&[0.45, 0.45, 0.45]);
                } else {
                    frame_left_sharp[idx..idx + 3].copy_from_slice(&[0.45, 0.45, 0.45]);
                    frame_right_sharp[idx..idx + 3].copy_from_slice(&[checker, checker, checker]);
                }
            }
        }

        let f0 = LinearRgbImage::new(w, h, frame_left_sharp).unwrap();
        let f1 = LinearRgbImage::new(w, h, frame_right_sharp).unwrap();
        let (fused, depth) = merge_focus_frames(&[f0, f1], FocusSmoothness::Low).unwrap();

        // Depth map selects frame 0 on left half and frame 1 on right half.
        assert_eq!(depth[24 * w + 10], 0);
        assert_eq!(depth[24 * w + (w - 10)], 1);

        // Both halves in the fused result retain strong high-frequency contrast.
        let left_hi = fused.data[(24 * w + 8) * 3];
        let left_lo = fused.data[(24 * w + 10) * 3];
        let right_hi = fused.data[(24 * w + (w - 12)) * 3];
        let right_lo = fused.data[(24 * w + (w - 10)) * 3];
        assert!((left_hi - left_lo).abs() > 0.35);
        assert!((right_hi - right_lo).abs() > 0.35);
    }

    #[test]
    fn focus_stack_preserves_hdr_headroom_for_chained_hdr_to_focus_merges() {
        let w = 32;
        let h = 32;
        let mut f0 = vec![0.2_f32; w * h * 3];
        let mut f1 = vec![0.2_f32; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 3;
                // Bright HDR highlight (10.0) in both frames, sharp texture in f1.
                let v = if x < w / 2 {
                    10.0
                } else if ((x / 2) + (y / 2)) % 2 == 0 {
                    12.0
                } else {
                    4.0
                };
                f0[idx..idx + 3].copy_from_slice(&[8.0, 8.0, 8.0]);
                f1[idx..idx + 3].copy_from_slice(&[v, v, v]);
            }
        }
        let img0 = LinearRgbImage::new(w, h, f0).unwrap();
        let img1 = LinearRgbImage::new(w, h, f1).unwrap();
        let (fused, _) = merge_focus_frames(&[img0, img1], FocusSmoothness::Low).unwrap();
        let peak = fused.data.iter().copied().fold(0.0_f32, f32::max);
        assert!(peak > 9.0, "expected HDR headroom > 9.0 preserved, got {peak}");
        assert!(fused.data.iter().all(|v| v.is_finite() && *v >= 0.0));
    }
}

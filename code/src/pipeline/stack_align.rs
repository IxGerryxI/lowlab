//! Pure-Rust image alignment & resampling for HDR and Focus Stacking.
//!
//! - **Exposure / HDR alignment:** Exposure-invariant 5-level **Ward Median
//!   Threshold Bitmap (MTB)** pyramid for robust coarse translation across ±4 EV
//!   brackets, followed by sub-pixel 3-DOF rigid (`tx, ty, θ`) Gauss-Newton
//!   refinement on normalized log-luminance.
//! - **Focus-stack alignment:** Sequential coarse-to-fine 4-DOF similarity
//!   (`tx, ty, θ, scale`) Gauss-Newton alignment over 5-level pyramids, handling
//!   handheld drift and lens **focus breathing** cleanly, chained toward the
//!   reference frame.
//! - **Warping:** Parallel Catmull-Rom (full-res) / bilinear (preview)
//!   resampling plus inscribed valid-region rectangle calculation for auto-crop.

use crate::pipeline::color::linear_luminance;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::parallel::for_each_row_band_mut;

/// 2D similarity transform mapping reference (destination) pixel coordinates
/// `(x, y)` into source pixel coordinates `(sx, sy)` around the image center
/// `(cx, cy)`:
///
/// ```text
/// dx = x - cx, dy = y - cy
/// sx = cx + scale * (cos(angle)*dx - sin(angle)*dy) + tx
/// sy = cy + scale * (sin(angle)*dx + cos(angle)*dy) + ty
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AlignTransform {
    pub tx: f32,
    pub ty: f32,
    pub angle_rad: f32,
    pub scale: f32,
}

impl Default for AlignTransform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl AlignTransform {
    pub const IDENTITY: Self = Self {
        tx: 0.0,
        ty: 0.0,
        angle_rad: 0.0,
        scale: 1.0,
    };

    pub fn is_identity(self) -> bool {
        self.tx.abs() < 1e-4
            && self.ty.abs() < 1e-4
            && self.angle_rad.abs() < 1e-5
            && (self.scale - 1.0).abs() < 1e-5
    }

    /// Scales translation offsets when transferring a transform solved at
    /// preview resolution (`prev_w × prev_h`) onto full sensor resolution
    /// (`full_w × full_h`). Rotation and focus-breathing scale are invariant.
    pub fn rescale_for_dimensions(
        self,
        from_w: usize,
        from_h: usize,
        to_w: usize,
        to_h: usize,
    ) -> Self {
        let sx = to_w.max(1) as f32 / from_w.max(1) as f32;
        let sy = to_h.max(1) as f32 / from_h.max(1) as f32;
        Self {
            tx: self.tx * sx,
            ty: self.ty * sy,
            angle_rad: self.angle_rad,
            scale: self.scale,
        }
    }

    /// Composes `self` (maps `dst -> mid`) followed by `next` (maps `mid -> src`),
    /// returning the direct transform `dst -> src`.
    pub fn then(self, next: Self) -> Self {
        let (s2, c2) = next.angle_rad.sin_cos();
        let tx = next.scale * (c2 * self.tx - s2 * self.ty) + next.tx;
        let ty = next.scale * (s2 * self.tx + c2 * self.ty) + next.ty;
        Self {
            tx,
            ty,
            angle_rad: self.angle_rad + next.angle_rad,
            scale: self.scale * next.scale,
        }
    }

    #[inline]
    pub fn map_point(self, x: f32, y: f32, cx: f32, cy: f32) -> (f32, f32) {
        let dx = x - cx;
        let dy = y - cy;
        let (sin_a, cos_a) = self.angle_rad.sin_cos();
        let sx = cx + self.scale * (cos_a * dx - sin_a * dy) + self.tx;
        let sy = cy + self.scale * (sin_a * dx + cos_a * dy) + self.ty;
        (sx, sy)
    }
}

/// Grayscale single-channel plane used internally for fast pyramid alignment.
struct GrayPlane {
    width: usize,
    height: usize,
    data: Vec<f32>,
}

impl GrayPlane {
    fn from_linear_log_luma(image: &LinearRgbImage) -> Self {
        let mut data = Vec::with_capacity(image.width * image.height);
        for px in image.data.as_chunks::<3>().0 {
            let y = linear_luminance(px[0], px[1], px[2]);
            let y_clean = if y.is_finite() && y > 0.0 { y } else { 0.0 };
            data.push((1.0 + 16.0 * y_clean).ln());
        }
        Self {
            width: image.width,
            height: image.height,
            data,
        }
    }

    fn downscale_half(&self) -> Self {
        let dst_w = (self.width / 2).max(1);
        let dst_h = (self.height / 2).max(1);
        let mut data = vec![0.0_f32; dst_w * dst_h];
        for y in 0..dst_h {
            let sy0 = y * 2;
            let sy1 = (sy0 + 1).min(self.height - 1);
            let r0 = sy0 * self.width;
            let r1 = sy1 * self.width;
            for x in 0..dst_w {
                let sx0 = x * 2;
                let sx1 = (sx0 + 1).min(self.width - 1);
                data[y * dst_w + x] = 0.25
                    * (self.data[r0 + sx0]
                        + self.data[r0 + sx1]
                        + self.data[r1 + sx0]
                        + self.data[r1 + sx1]);
            }
        }
        Self {
            width: dst_w,
            height: dst_h,
            data,
        }
    }

    #[inline]
    fn sample_bilinear(&self, x: f32, y: f32) -> Option<f32> {
        if x < 0.0 || y < 0.0 || x > (self.width - 1) as f32 || y > (self.height - 1) as f32 {
            return None;
        }
        let x0 = x.floor() as usize;
        let y0 = y.floor() as usize;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let fx = x - x0 as f32;
        let fy = y - y0 as f32;
        let r0 = y0 * self.width;
        let r1 = y1 * self.width;
        let top = self.data[r0 + x0] * (1.0 - fx) + self.data[r0 + x1] * fx;
        let bot = self.data[r1 + x0] * (1.0 - fx) + self.data[r1 + x1] * fx;
        Some(top * (1.0 - fy) + bot * fy)
    }

    /// Standardizes values to zero mean and unit variance so intensity-based
    /// refinement stays invariant across moderate exposure differences.
    fn normalize_zero_mean_unit_var(&mut self) {
        if self.data.is_empty() {
            return;
        }
        let n = self.data.len() as f64;
        let mean = self.data.iter().map(|&v| f64::from(v)).sum::<f64>() / n;
        let var = self
            .data
            .iter()
            .map(|&v| {
                let d = f64::from(v) - mean;
                d * d
            })
            .sum::<f64>()
            / n;
        let inv_std = if var > 1e-10 { 1.0 / var.sqrt() } else { 1.0 };
        for v in &mut self.data {
            *v = ((f64::from(*v) - mean) * inv_std) as f32;
        }
    }
}

fn build_gray_pyramid(base: GrayPlane, max_levels: usize) -> Vec<GrayPlane> {
    let mut levels = Vec::with_capacity(max_levels);
    levels.push(base);
    while levels.len() < max_levels {
        let last = levels.last().expect("pyramid non-empty");
        if last.width < 32 || last.height < 32 {
            break;
        }
        levels.push(last.downscale_half());
    }
    levels
}

/// Aligns a single exposure-bracketed `source` frame onto `reference` using
/// exposure-invariant Ward MTB pyramid search followed by sub-pixel rigid
/// (`tx, ty, θ`) Gauss-Newton refinement.
pub fn align_hdr_pair(reference: &LinearRgbImage, source: &LinearRgbImage) -> AlignTransform {
    if reference.width != source.width
        || reference.height != source.height
        || reference.width < 8
        || reference.height < 8
    {
        return AlignTransform::IDENTITY;
    }

    let ref_pyr = build_gray_pyramid(GrayPlane::from_linear_log_luma(reference), 5);
    let src_pyr = build_gray_pyramid(GrayPlane::from_linear_log_luma(source), 5);
    let levels = ref_pyr.len().min(src_pyr.len());

    // 1. Coarse-to-fine Ward Median Threshold Bitmap (exposure-invariant).
    let mut shift_x: i32 = 0;
    let mut shift_y: i32 = 0;
    for lvl in (0..levels).rev() {
        shift_x *= 2;
        shift_y *= 2;
        let (dx, dy) = ward_mtb_search(&ref_pyr[lvl], &src_pyr[lvl], shift_x, shift_y, 2);
        shift_x += dx;
        shift_y += dy;
    }

    // 2. Sub-pixel rigid refinement (tx, ty, angle) on normalized log-luma.
    let mut ref_norm = ref_pyr;
    let mut src_norm = src_pyr;
    for p in &mut ref_norm {
        p.normalize_zero_mean_unit_var();
    }
    for p in &mut src_norm {
        p.normalize_zero_mean_unit_var();
    }

    let initial = AlignTransform {
        tx: shift_x as f32,
        ty: shift_y as f32,
        angle_rad: 0.0,
        scale: 1.0,
    };
    let refined = refine_gauss_newton_level(&ref_norm[0], &src_norm[0], initial, false, 10);
    // Reject pathological divergence (> 15% of image dimension or > 8° rotation).
    let max_shift = (reference.width.max(reference.height) as f32) * 0.15;
    if refined.tx.abs() > max_shift
        || refined.ty.abs() > max_shift
        || refined.angle_rad.abs() > 0.14
    {
        initial
    } else {
        refined
    }
}

/// Aligns a single focus-stack `source` frame onto `reference` solving full
/// 4-DOF similarity (`tx, ty, θ, scale`) to compensate for both camera drift
/// and lens focus breathing.
pub fn align_focus_pair(reference: &LinearRgbImage, source: &LinearRgbImage) -> AlignTransform {
    if reference.width != source.width
        || reference.height != source.height
        || reference.width < 8
        || reference.height < 8
    {
        return AlignTransform::IDENTITY;
    }

    let mut ref_pyr = build_gray_pyramid(GrayPlane::from_linear_log_luma(reference), 5);
    let mut src_pyr = build_gray_pyramid(GrayPlane::from_linear_log_luma(source), 5);
    let levels = ref_pyr.len().min(src_pyr.len());
    for i in 0..levels {
        ref_pyr[i].normalize_zero_mean_unit_var();
        src_pyr[i].normalize_zero_mean_unit_var();
    }

    let mut transform = AlignTransform::IDENTITY;
    for lvl in (0..levels).rev() {
        if lvl < levels - 1 {
            transform.tx *= 2.0;
            transform.ty *= 2.0;
        }
        transform = refine_gauss_newton_level(&ref_pyr[lvl], &src_pyr[lvl], transform, true, 12);
    }

    let max_shift = (reference.width.max(reference.height) as f32) * 0.15;
    if !transform.tx.is_finite()
        || !transform.ty.is_finite()
        || !transform.scale.is_finite()
        || !transform.angle_rad.is_finite()
        || transform.tx.abs() > max_shift
        || transform.ty.abs() > max_shift
        || transform.angle_rad.abs() > 0.14
        || !(0.85..=1.15).contains(&transform.scale)
    {
        AlignTransform::IDENTITY
    } else {
        transform
    }
}

/// Aligns an ordered sequence of focus-stack frames relative to `ref_idx` by
/// aligning adjacent pairs and chaining transforms outward from `ref_idx` (so
/// consecutive frames with overlapping sharp zones align accurately even across
/// large focus sweeps).
pub fn align_focus_sequence(frames: &[LinearRgbImage], ref_idx: usize) -> Vec<AlignTransform> {
    let n = frames.len();
    if n == 0 {
        return Vec::new();
    }
    let ref_idx = ref_idx.min(n - 1);
    let mut transforms = vec![AlignTransform::IDENTITY; n];

    // Chain forward from ref_idx -> n - 1.
    for i in (ref_idx + 1)..n {
        let step = align_focus_pair(&frames[i - 1], &frames[i]);
        transforms[i] = transforms[i - 1].then(step);
    }
    // Chain backward from ref_idx -> 0.
    for i in (0..ref_idx).rev() {
        let step = align_focus_pair(&frames[i + 1], &frames[i]);
        transforms[i] = transforms[i + 1].then(step);
    }
    transforms
}

/// Aligns all HDR frames directly onto `frames[ref_idx]`.
pub fn align_hdr_sequence(frames: &[LinearRgbImage], ref_idx: usize) -> Vec<AlignTransform> {
    let n = frames.len();
    if n == 0 {
        return Vec::new();
    }
    let ref_idx = ref_idx.min(n - 1);
    let reference = &frames[ref_idx];
    let mut transforms = vec![AlignTransform::IDENTITY; n];
    for (i, frame) in frames.iter().enumerate() {
        if i != ref_idx {
            transforms[i] = align_hdr_pair(reference, frame);
        }
    }
    transforms
}

fn ward_mtb_search(
    reference: &GrayPlane,
    source: &GrayPlane,
    base_x: i32,
    base_y: i32,
    radius: i32,
) -> (i32, i32) {
    let (ref_mtb, ref_excl) = compute_mtb_and_exclusion(reference);
    let (src_mtb, src_excl) = compute_mtb_and_exclusion(source);
    let w = reference.width as i32;
    let h = reference.height as i32;

    let mut best_dx = 0;
    let mut best_dy = 0;
    let mut best_err = u64::MAX;

    for dy in -radius..=radius {
        for dx in -radius..=radius {
            let sx_off = base_x + dx;
            let sy_off = base_y + dy;

            let y_start = (-sy_off).max(0);
            let y_end = (h - sy_off).min(h);
            let x_start = (-sx_off).max(0);
            let x_end = (w - sx_off).min(w);
            if x_start >= x_end || y_start >= y_end {
                continue;
            }

            let mut diff_count: u64 = 0;
            let mut valid_count: u64 = 0;
            for y in y_start..y_end {
                let r_row = (y as usize) * reference.width;
                let s_row = ((y + sy_off) as usize) * source.width;
                for x in x_start..x_end {
                    let ri = r_row + x as usize;
                    let si = s_row + (x + sx_off) as usize;
                    if ref_excl[ri] && src_excl[si] {
                        valid_count += 1;
                        if ref_mtb[ri] != src_mtb[si] {
                            diff_count += 1;
                        }
                    }
                }
            }
            if valid_count == 0 {
                continue;
            }
            // Scale error rate to fixed-point so shifts with different overlap
            // sizes compare fairly.
            let norm_err = (diff_count * 1_000_000) / valid_count;
            if norm_err < best_err {
                best_err = norm_err;
                best_dx = dx;
                best_dy = dy;
            }
        }
    }

    (best_dx, best_dy)
}

fn compute_mtb_and_exclusion(plane: &GrayPlane) -> (Vec<bool>, Vec<bool>) {
    let n = plane.data.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut sample: Vec<f32> = if n <= 4096 {
        plane.data.clone()
    } else {
        let step = (n / 4096).max(1);
        plane.data.iter().step_by(step).copied().collect()
    };
    sample.sort_by(|a, b| a.total_cmp(b));
    let median = sample[sample.len() / 2];
    let p25 = sample[sample.len() / 4];
    let p75 = sample[(sample.len() * 3) / 4];
    let tol = ((p75 - p25) * 0.08).max(1e-4);

    let mut mtb = vec![false; n];
    let mut valid = vec![false; n];
    for (i, &v) in plane.data.iter().enumerate() {
        mtb[i] = v > median;
        valid[i] = (v - median).abs() > tol;
    }
    (mtb, valid)
}

/// Solves 4-DOF similarity (`allow_scale = true`) or 3-DOF rigid
/// (`allow_scale = false`) Gauss-Newton refinement with Huber robust weighting.
fn refine_gauss_newton_level(
    reference: &GrayPlane,
    source: &GrayPlane,
    initial: AlignTransform,
    allow_scale: bool,
    iterations: usize,
) -> AlignTransform {
    let w = reference.width;
    let h = reference.height;
    if w < 8 || h < 8 {
        return initial;
    }
    let cx = (w as f32 - 1.0) * 0.5;
    let cy = (h as f32 - 1.0) * 0.5;
    let norm_r = (w.max(h) as f32 * 0.5).max(1.0);

    // Parameterize linearly as (tx, ty, a, b) where:
    //   sx = cx + (1 + a)*dx - b*dy + tx
    //   sy = cy + b*dx + (1 + a)*dy + ty
    let (sin0, cos0) = initial.angle_rad.sin_cos();
    let mut tx = initial.tx;
    let mut ty = initial.ty;
    let mut a = initial.scale * cos0 - 1.0;
    let mut b = initial.scale * sin0;

    // Deterministic subsample stride keeping <= ~25k pixels per iteration.
    let stride = (((w * h) as f32 / 24_000.0).sqrt().floor() as usize).max(1);
    let margin = 2usize;

    for _ in 0..iterations {
        let mut h_mat = [[0.0_f64; 4]; 4];
        let mut g_vec = [0.0_f64; 4];
        let mut count = 0usize;

        let mut y = margin;
        while y + margin < h {
            let dy = y as f32 - cy;
            let row = y * w;
            let mut x = margin;
            while x + margin < w {
                let dx = x as f32 - cx;
                let sx = cx + (1.0 + a) * dx - b * dy + tx;
                let sy = cy + b * dx + (1.0 + a) * dy + ty;

                if let (Some(sv), Some(sx_p), Some(sx_m), Some(sy_p), Some(sy_m)) = (
                    source.sample_bilinear(sx, sy),
                    source.sample_bilinear(sx + 1.0, sy),
                    source.sample_bilinear(sx - 1.0, sy),
                    source.sample_bilinear(sx, sy + 1.0),
                    source.sample_bilinear(sx, sy - 1.0),
                ) {
                    let rv = reference.data[row + x];
                    let residual = f64::from(rv - sv);
                    let gx = f64::from(0.5 * (sx_p - sx_m));
                    let gy = f64::from(0.5 * (sy_p - sy_m));

                    // Huber-like Cauchy robust weight resists moving objects & blur.
                    let w_rob = 1.0 / (1.0 + (residual * residual) / 0.25);
                    let ndx = f64::from(dx / norm_r);
                    let ndy = f64::from(dy / norm_r);

                    let j = if allow_scale {
                        [gx, gy, gx * ndx + gy * ndy, -gx * ndy + gy * ndx]
                    } else {
                        [gx, gy, 0.0, -gx * ndy + gy * ndx]
                    };

                    for r in 0..4 {
                        let wj = w_rob * j[r];
                        g_vec[r] += wj * residual;
                        for c in r..4 {
                            h_mat[r][c] += wj * j[c];
                        }
                    }
                    count += 1;
                }
                x += stride;
            }
            y += stride;
        }

        if count < 32 {
            break;
        }

        for r in 0..4 {
            for c in 0..r {
                h_mat[r][c] = h_mat[c][r];
            }
            // Levenberg-Marquardt damping for stability.
            h_mat[r][r] += 1e-3;
        }
        if !allow_scale {
            h_mat[2] = [0.0, 0.0, 1.0, 0.0];
            g_vec[2] = 0.0;
        }

        let Some(delta) = solve_4x4(h_mat, g_vec) else {
            break;
        };

        let d_tx = delta[0] as f32;
        let d_ty = delta[1] as f32;
        let d_a = if allow_scale {
            (delta[2] as f32) / norm_r
        } else {
            0.0
        };
        let d_b = (delta[3] as f32) / norm_r;

        tx += d_tx;
        ty += d_ty;
        if allow_scale {
            a += d_a;
            b += d_b;
        } else {
            let new_angle = b.atan2(1.0 + a) + d_b;
            let (s, c) = new_angle.sin_cos();
            a = c - 1.0;
            b = s;
        }

        if d_tx.abs() < 1e-3 && d_ty.abs() < 1e-3 && d_a.abs() < 1e-5 && d_b.abs() < 1e-5 {
            break;
        }
    }

    let scale = if allow_scale {
        ((1.0 + a).hypot(b)).clamp(0.85, 1.15)
    } else {
        1.0
    };
    let angle_rad = b.atan2(1.0 + a);
    AlignTransform {
        tx,
        ty,
        angle_rad,
        scale,
    }
}

fn solve_4x4(mut a: [[f64; 4]; 4], mut b: [f64; 4]) -> Option<[f64; 4]> {
    for col in 0..4 {
        let mut pivot_row = col;
        let mut max_abs = a[col][col].abs();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            if row[col].abs() > max_abs {
                max_abs = row[col].abs();
                pivot_row = r;
            }
        }
        if max_abs < 1e-12 || !max_abs.is_finite() {
            return None;
        }
        if pivot_row != col {
            a.swap(col, pivot_row);
            b.swap(col, pivot_row);
        }
        let piv = a[col][col];
        for r in (col + 1)..4 {
            let factor = a[r][col] / piv;
            for c in col..4 {
                a[r][c] -= factor * a[col][c];
            }
            b[r] -= factor * b[col];
        }
    }
    let mut x = [0.0_f64; 4];
    for r in (0..4).rev() {
        let mut sum = b[r];
        for c in (r + 1)..4 {
            sum -= a[r][c] * x[c];
        }
        x[r] = sum / a[r][r];
        if !x[r].is_finite() {
            return None;
        }
    }
    Some(x)
}

/// Resamples `source` into reference coordinates using `transform`.
/// Uses parallel Catmull-Rom bicubic when `high_quality == true`, or bilinear
/// for fast modal previews. Exact clone/bypass when `transform.is_identity()`.
pub fn warp_linear_image(
    source: &LinearRgbImage,
    transform: AlignTransform,
    high_quality: bool,
) -> LinearRgbImage {
    if transform.is_identity() || source.width == 0 || source.height == 0 {
        return source.clone();
    }

    let w = source.width;
    let h = source.height;
    let cx = (w as f32 - 1.0) * 0.5;
    let cy = (h as f32 - 1.0) * 0.5;
    let (sin_a, cos_a) = transform.angle_rad.sin_cos();
    let sc_cos = transform.scale * cos_a;
    let sc_sin = transform.scale * sin_a;
    let tx = transform.tx;
    let ty = transform.ty;

    let mut dst = vec![0.0_f32; w * h * 3];
    let row_stride = w * 3;
    let src_data = &source.data;

    for_each_row_band_mut(&mut dst, h, row_stride, |start_row, band| {
        for (local_y, row_slice) in band.chunks_exact_mut(row_stride).enumerate() {
            let y = start_row + local_y;
            let dy = y as f32 - cy;
            let base_sx = cx - sc_sin * dy + tx;
            let base_sy = cy + sc_cos * dy + ty;
            for (x, pixel) in row_slice.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let dx = x as f32 - cx;
                let sx = base_sx + sc_cos * dx;
                let sy = base_sy + sc_sin * dx;
                let rgb = if high_quality {
                    sample_catmull_rom_rgb(src_data, w, h, sx, sy)
                } else {
                    sample_bilinear_rgb(src_data, w, h, sx, sy)
                };
                pixel[0] = rgb[0];
                pixel[1] = rgb[1];
                pixel[2] = rgb[2];
            }
        }
    });

    LinearRgbImage {
        width: w,
        height: h,
        data: dst,
    }
}

#[inline]
fn sample_bilinear_rgb(data: &[f32], w: usize, h: usize, sx: f32, sy: f32) -> [f32; 3] {
    let x = sx.clamp(0.0, (w - 1) as f32);
    let y = sy.clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let i00 = (y0 * w + x0) * 3;
    let i10 = (y0 * w + x1) * 3;
    let i01 = (y1 * w + x0) * 3;
    let i11 = (y1 * w + x1) * 3;

    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;

    [
        data[i00] * w00 + data[i10] * w10 + data[i01] * w01 + data[i11] * w11,
        data[i00 + 1] * w00 + data[i10 + 1] * w10 + data[i01 + 1] * w01 + data[i11 + 1] * w11,
        data[i00 + 2] * w00 + data[i10 + 2] * w10 + data[i01 + 2] * w01 + data[i11 + 2] * w11,
    ]
}

#[inline]
fn catmull_rom_weights(t: f32) -> [f32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    [
        -0.5 * t3 + t2 - 0.5 * t,
        1.5 * t3 - 2.5 * t2 + 1.0,
        -1.5 * t3 + 2.0 * t2 + 0.5 * t,
        0.5 * t3 - 0.5 * t2,
    ]
}

#[inline]
fn sample_catmull_rom_rgb(data: &[f32], w: usize, h: usize, sx: f32, sy: f32) -> [f32; 3] {
    let x = sx.clamp(0.0, (w - 1) as f32);
    let y = sy.clamp(0.0, (h - 1) as f32);
    let xi = x.floor() as isize;
    let yi = y.floor() as isize;
    let wx = catmull_rom_weights(x - xi as f32);
    let wy = catmull_rom_weights(y - yi as f32);
    let max_x = (w - 1) as isize;
    let max_y = (h - 1) as isize;

    let mut out = [0.0_f32; 3];
    for (ky, &w_y) in wy.iter().enumerate() {
        let py = (yi + ky as isize - 1).clamp(0, max_y) as usize;
        let row = py * w;
        for (kx, &w_x) in wx.iter().enumerate() {
            let px = (xi + kx as isize - 1).clamp(0, max_x) as usize;
            let idx = (row + px) * 3;
            let weight = w_x * w_y;
            out[0] += data[idx] * weight;
            out[1] += data[idx + 1] * weight;
            out[2] += data[idx + 2] * weight;
        }
    }
    [out[0].max(0.0), out[1].max(0.0), out[2].max(0.0)]
}

/// Computes the largest axis-aligned crop rectangle `(x0, y0, w, h)` whose
/// pixels map strictly inside `[0, width-1] × [0, height-1]` under every
/// transform in `transforms`. Returns `None` if no cropping is needed.
pub fn common_valid_crop_rect(
    width: usize,
    height: usize,
    transforms: &[AlignTransform],
) -> Option<(usize, usize, usize, usize)> {
    if width < 8 || height < 8 || transforms.is_empty() {
        return None;
    }
    if transforms.iter().all(|t| t.is_identity()) {
        return None;
    }

    let cx = (width as f32 - 1.0) * 0.5;
    let cy = (height as f32 - 1.0) * 0.5;
    let max_x = (width - 1) as f32;
    let max_y = (height - 1) as f32;

    let mut left: usize = 0;
    let mut right: usize = width;
    let mut top: usize = 0;
    let mut bottom: usize = height;

    // Iteratively shrink any edge whose corners fall outside any source frame.
    for _ in 0..width.max(height) / 4 {
        if right <= left + 4 || bottom <= top + 4 {
            return None;
        }
        let corners = [
            (left as f32, top as f32),
            ((right - 1) as f32, top as f32),
            (left as f32, (bottom - 1) as f32),
            ((right - 1) as f32, (bottom - 1) as f32),
        ];
        let mut shrink_l = false;
        let mut shrink_r = false;
        let mut shrink_t = false;
        let mut shrink_b = false;

        for &tr in transforms {
            for (ci, &(x, y)) in corners.iter().enumerate() {
                let (sx, sy) = tr.map_point(x, y, cx, cy);
                if sx < 0.0 || sx > max_x {
                    if ci == 0 || ci == 2 {
                        shrink_l = true;
                    } else {
                        shrink_r = true;
                    }
                }
                if sy < 0.0 || sy > max_y {
                    if ci == 0 || ci == 1 {
                        shrink_t = true;
                    } else {
                        shrink_b = true;
                    }
                }
            }
        }
        if !shrink_l && !shrink_r && !shrink_t && !shrink_b {
            break;
        }
        if shrink_l {
            left += 1;
        }
        if shrink_r {
            right -= 1;
        }
        if shrink_t {
            top += 1;
        }
        if shrink_b {
            bottom -= 1;
        }
    }

    if left == 0 && top == 0 && right == width && bottom == height {
        None
    } else if right > left + 4 && bottom > top + 4 {
        Some((left, top, right - left, bottom - top))
    } else {
        None
    }
}

/// Extracts a sub-rectangle `(x0, y0, w, h)` from `image`.
pub fn crop_linear_subrect(
    image: &LinearRgbImage,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> LinearRgbImage {
    let mut data = Vec::with_capacity(w * h * 3);
    for y in y0..(y0 + h) {
        let start = (y * image.width + x0) * 3;
        data.extend_from_slice(&image.data[start..start + w * 3]);
    }
    LinearRgbImage {
        width: w,
        height: h,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_textured_scene(w: usize, h: usize, exposure: f32) -> LinearRgbImage {
        let mut data = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let fx = x as f32 / w as f32;
                let fy = y as f32 / h as f32;
                let pattern = 0.25
                    + 0.15 * (fx * 19.0).sin() * (fy * 17.0).cos()
                    + 0.10 * ((fx - 0.5).hypot(fy - 0.5) * 28.0).sin()
                    + if ((x / 12) + (y / 12)) % 2 == 0 {
                        0.12
                    } else {
                        0.0
                    };
                let r = (pattern * 1.1 * exposure).clamp(0.0, 1.0);
                let g = (pattern * 0.95 * exposure).clamp(0.0, 1.0);
                let b = (pattern * 0.8 * exposure).clamp(0.0, 1.0);
                data.extend_from_slice(&[r, g, b]);
            }
        }
        LinearRgbImage::new(w, h, data).unwrap()
    }

    #[test]
    fn hdr_alignment_recovers_shift_across_exposure_bracket() {
        let w = 160;
        let h = 120;
        let base = synthetic_textured_scene(w, h, 1.0);
        // Simulate a -2 EV darker frame shifted by (+4.0, -3.0) px.
        let darker = synthetic_textured_scene(w, h, 0.25);
        // Apply inverse shift to create a source where dst -> src requires (+4, -3).
        let shifted = warp_linear_image(
            &darker,
            AlignTransform {
                tx: -4.0,
                ty: 3.0,
                angle_rad: 0.0,
                scale: 1.0,
            },
            true,
        );

        let est = align_hdr_pair(&base, &shifted);
        assert!(
            (est.tx - 4.0).abs() < 0.6 && (est.ty - (-3.0)).abs() < 0.6,
            "expected (~4, ~-3), got ({:.2}, {:.2})",
            est.tx,
            est.ty
        );
    }

    #[test]
    fn focus_alignment_recovers_translation_and_focus_breathing_scale() {
        let w = 160;
        let h = 120;
        let base = synthetic_textured_scene(w, h, 1.0);
        // Create source with 2.5% focus breathing scale + (2.5, -1.5) px drift.
        let true_inv = AlignTransform {
            tx: -2.5,
            ty: 1.5,
            angle_rad: 0.0,
            scale: 1.0 / 1.025,
        };
        let breathed = warp_linear_image(&base, true_inv, true);

        let est = align_focus_pair(&base, &breathed);
        assert!(
            (est.scale - 1.025).abs() < 0.005,
            "expected scale ~1.025, got {:.4}",
            est.scale
        );
        assert!(
            (est.tx - 2.5).abs() < 0.5 && (est.ty - (-1.5)).abs() < 0.5,
            "expected tx~2.5 ty~-1.5, got tx={:.2} ty={:.2}",
            est.tx,
            est.ty
        );
    }

    #[test]
    fn common_valid_crop_rect_trims_shifted_borders() {
        let rect = common_valid_crop_rect(
            100,
            80,
            &[
                AlignTransform::IDENTITY,
                AlignTransform {
                    tx: 4.0,
                    ty: -3.0,
                    angle_rad: 0.0,
                    scale: 1.0,
                },
            ],
        )
        .expect("should require border crop");
        assert!(rect.0 == 0 && rect.1 >= 3 && rect.2 <= 96 && rect.3 <= 77);
    }
}

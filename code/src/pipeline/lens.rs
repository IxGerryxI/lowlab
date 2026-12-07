//! Pure-Rust Lensfun optical correction models, calibration interpolation, and
//! camera-linear RGB (`f32`) lens correction stage.
//!
//! Color-space ownership (AGENTS.md):
//! - Input: camera-linear RGB (`f32`, pre-WB, pre-ColorMatrix)
//! - Output: camera-linear RGB (`f32`)
//!
//! Vignetting runs first in-place in linear light (where optical falloff is
//! physically multiplicative). Geometric distortion and transverse chromatic
//! aberration (TCA) execute together in a single backward-mapped Catmull-Rom
//! bicubic pass to avoid double resampling blur.

use crate::core::sidecar::LensCorrectionState;
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::parallel::for_each_row_band_mut;

/// Full-frame 35mm sensor diagonal in millimeters (`sqrt(36^2 + 24^2)`).
const FULL_FRAME_DIAGONAL_MM: f32 = 43.266_615;

/// Minimum vignetting falloff divisor to guard against extreme/malformed
/// polynomials producing negative or unbounded gains.
const MIN_VIGNETTING_FALLOFF: f32 = 0.05;

/// Lensfun geometric distortion model (`r_distorted = f(r_undistorted)`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DistortionModel {
    /// `r_d = r_u * (1 - k1 + k1 * r_u^2)`
    Poly3 { k1: f32 },
    /// `r_d = r_u * (1 + k1 * r_u^2 + k2 * r_u^4)`
    Poly5 { k1: f32, k2: f32 },
    /// `r_d = r_u * (a * r_u^3 + b * r_u^2 + c * r_u + (1 - a - b - c))`
    Ptlens { a: f32, b: f32, c: f32 },
    /// Adobe Camera Model (focal-length-normalized coordinates, radial + tangential).
    Acm {
        k1: f32,
        k2: f32,
        k3: f32,
        k4: f32,
        k5: f32,
    },
}

/// Lensfun transverse chromatic aberration (TCA) model (R/B scaling relative to G).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TcaModel {
    /// `r_R = kr * r`, `r_B = kb * r`
    Linear { kr: f32, kb: f32 },
    /// `r_R = r * (vr + cr * r + br * r^2)` (and `vb, cb, bb` for B)
    Poly3 {
        br: f32,
        cr: f32,
        vr: f32,
        bb: f32,
        cb: f32,
        vb: f32,
    },
    /// Adobe Camera Model TCA in focal-length-normalized coordinates.
    Acm { alpha: [f32; 4], beta: [f32; 4] },
}

/// Lensfun optical vignetting model (`V(r) = 1 + k1*r^2 + k2*r^4 + k3*r^6`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VignettingModel {
    Pa { k1: f32, k2: f32, k3: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DistortionCalib {
    pub focal: f32,
    pub model: DistortionModel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TcaCalib {
    pub focal: f32,
    pub model: TcaModel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VignettingCalib {
    pub focal: f32,
    pub aperture: f32,
    pub distance: f32,
    pub model: VignettingModel,
}

/// Ready-to-apply optical parameters resolved for a specific shot's focal
/// length, aperture, focus distance, and camera crop factor.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedLensProfile {
    pub label: String,
    pub focal_len: f32,
    pub aperture: f32,
    pub distance: f32,
    pub camera_cropfactor: f32,
    pub lens_cropfactor: f32,
    pub aspect_ratio: f32,
    pub center_x: f32,
    pub center_y: f32,
    pub distortion: Option<DistortionModel>,
    pub tca: Option<TcaModel>,
    pub vignetting: Option<VignettingModel>,
}

/// Interpolates distortion calibration entries for `focal_len` (clamping at
/// calibration range endpoints).
pub fn interpolate_distortion(
    entries: &[DistortionCalib],
    focal_len: f32,
) -> Option<DistortionModel> {
    if entries.is_empty() {
        return None;
    }
    let focal = sanitize_positive(focal_len, entries[0].focal);
    let mut sorted: Vec<DistortionCalib> = entries
        .iter()
        .copied()
        .filter(|e| e.focal.is_finite() && e.focal > 0.0)
        .collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(|a, b| a.focal.total_cmp(&b.focal));

    if sorted.len() == 1 || focal <= sorted[0].focal {
        return Some(sorted[0].model);
    }
    let last = sorted.len() - 1;
    if focal >= sorted[last].focal {
        return Some(sorted[last].model);
    }

    let upper_idx = sorted.partition_point(|e| e.focal < focal);
    let lo = sorted[upper_idx - 1];
    let hi = sorted[upper_idx];
    let span = hi.focal - lo.focal;
    if span <= 1e-6 {
        return Some(lo.model);
    }
    let t = ((focal - lo.focal) / span).clamp(0.0, 1.0);
    lerp_distortion(lo.model, hi.model, t).or(Some(if t < 0.5 { lo.model } else { hi.model }))
}

/// Interpolates TCA calibration entries for `focal_len` (clamping at endpoints).
pub fn interpolate_tca(entries: &[TcaCalib], focal_len: f32) -> Option<TcaModel> {
    if entries.is_empty() {
        return None;
    }
    let focal = sanitize_positive(focal_len, entries[0].focal);
    let mut sorted: Vec<TcaCalib> = entries
        .iter()
        .copied()
        .filter(|e| e.focal.is_finite() && e.focal > 0.0)
        .collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(|a, b| a.focal.total_cmp(&b.focal));

    if sorted.len() == 1 || focal <= sorted[0].focal {
        return Some(sorted[0].model);
    }
    let last = sorted.len() - 1;
    if focal >= sorted[last].focal {
        return Some(sorted[last].model);
    }

    let upper_idx = sorted.partition_point(|e| e.focal < focal);
    let lo = sorted[upper_idx - 1];
    let hi = sorted[upper_idx];
    let span = hi.focal - lo.focal;
    if span <= 1e-6 {
        return Some(lo.model);
    }
    let t = ((focal - lo.focal) / span).clamp(0.0, 1.0);
    lerp_tca(lo.model, hi.model, t).or(Some(if t < 0.5 { lo.model } else { hi.model }))
}

/// Hierarchical 3D interpolation of vignetting entries across
/// `(focal_len, aperture, 1/distance)` matching Lensfun's convention.
pub fn interpolate_vignetting(
    entries: &[VignettingCalib],
    focal_len: f32,
    aperture: f32,
    distance: f32,
) -> Option<VignettingModel> {
    let valid: Vec<VignettingCalib> = entries
        .iter()
        .copied()
        .filter(|e| {
            e.focal.is_finite()
                && e.focal > 0.0
                && e.aperture.is_finite()
                && e.aperture > 0.0
                && e.distance.is_finite()
                && e.distance > 0.0
        })
        .collect();
    if valid.is_empty() {
        return None;
    }
    let focal = sanitize_positive(focal_len, valid[0].focal);
    let aperture = sanitize_positive(aperture, valid[0].aperture);
    let distance = sanitize_positive(distance, 1000.0);

    // Group unique focal lengths (within 1e-3 mm tolerance).
    let mut focals: Vec<f32> = Vec::new();
    for entry in &valid {
        if !focals.iter().any(|&f| (f - entry.focal).abs() < 1e-3) {
            focals.push(entry.focal);
        }
    }
    focals.sort_by(|a, b| a.total_cmp(b));

    let eval_at_focal = |target_f: f32| -> Option<VignettingModel> {
        let slice: Vec<VignettingCalib> = valid
            .iter()
            .copied()
            .filter(|e| (e.focal - target_f).abs() < 1e-3)
            .collect();
        interpolate_vignetting_aperture(&slice, aperture, distance)
    };

    if focals.len() == 1 || focal <= focals[0] {
        return eval_at_focal(focals[0]);
    }
    let last = focals.len() - 1;
    if focal >= focals[last] {
        return eval_at_focal(focals[last]);
    }
    let idx = focals.partition_point(|&f| f < focal);
    let f0 = focals[idx - 1];
    let f1 = focals[idx];
    let m0 = eval_at_focal(f0)?;
    let m1 = eval_at_focal(f1)?;
    let t = ((focal - f0) / (f1 - f0)).clamp(0.0, 1.0);
    Some(lerp_vignetting(m0, m1, t))
}

fn interpolate_vignetting_aperture(
    entries: &[VignettingCalib],
    aperture: f32,
    distance: f32,
) -> Option<VignettingModel> {
    let mut apertures: Vec<f32> = Vec::new();
    for entry in entries {
        if !apertures.iter().any(|&a| (a - entry.aperture).abs() < 1e-3) {
            apertures.push(entry.aperture);
        }
    }
    apertures.sort_by(|a, b| a.total_cmp(b));
    if apertures.is_empty() {
        return None;
    }

    let eval_at_aperture = |target_a: f32| -> Option<VignettingModel> {
        let mut by_dist: Vec<VignettingCalib> = entries
            .iter()
            .copied()
            .filter(|e| (e.aperture - target_a).abs() < 1e-3)
            .collect();
        // Interpolate linearly in inverse distance (1 / distance) like Lensfun.
        by_dist.sort_by(|a, b| (1.0 / a.distance).total_cmp(&(1.0 / b.distance)));
        if by_dist.is_empty() {
            return None;
        }
        let inv_d = 1.0 / distance;
        if by_dist.len() == 1 || inv_d <= 1.0 / by_dist[0].distance {
            return Some(by_dist[0].model);
        }
        let last = by_dist.len() - 1;
        if inv_d >= 1.0 / by_dist[last].distance {
            return Some(by_dist[last].model);
        }
        let idx = by_dist.partition_point(|e| (1.0 / e.distance) < inv_d);
        let d0 = 1.0 / by_dist[idx - 1].distance;
        let d1 = 1.0 / by_dist[idx].distance;
        let span = d1 - d0;
        let t = if span > 1e-8 {
            ((inv_d - d0) / span).clamp(0.0, 1.0)
        } else {
            0.0
        };
        Some(lerp_vignetting(by_dist[idx - 1].model, by_dist[idx].model, t))
    };

    if apertures.len() == 1 || aperture <= apertures[0] {
        return eval_at_aperture(apertures[0]);
    }
    let last = apertures.len() - 1;
    if aperture >= apertures[last] {
        return eval_at_aperture(apertures[last]);
    }
    let idx = apertures.partition_point(|&a| a < aperture);
    let a0 = apertures[idx - 1];
    let a1 = apertures[idx];
    let m0 = eval_at_aperture(a0)?;
    let m1 = eval_at_aperture(a1)?;
    // Lensfun interpolates aperture logarithmically (stops).
    let log_span = a1.ln() - a0.ln();
    let t = if log_span.abs() > 1e-6 {
        ((aperture.ln() - a0.ln()) / log_span).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Some(lerp_vignetting(m0, m1, t))
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn lerp_distortion(a: DistortionModel, b: DistortionModel, t: f32) -> Option<DistortionModel> {
    match (a, b) {
        (DistortionModel::Poly3 { k1: a1 }, DistortionModel::Poly3 { k1: b1 }) => {
            Some(DistortionModel::Poly3 { k1: lerp(a1, b1, t) })
        }
        (
            DistortionModel::Poly5 { k1: a1, k2: a2 },
            DistortionModel::Poly5 { k1: b1, k2: b2 },
        ) => Some(DistortionModel::Poly5 {
            k1: lerp(a1, b1, t),
            k2: lerp(a2, b2, t),
        }),
        (
            DistortionModel::Ptlens {
                a: aa,
                b: ab,
                c: ac,
            },
            DistortionModel::Ptlens {
                a: ba,
                b: bb,
                c: bc,
            },
        ) => Some(DistortionModel::Ptlens {
            a: lerp(aa, ba, t),
            b: lerp(ab, bb, t),
            c: lerp(ac, bc, t),
        }),
        (
            DistortionModel::Acm {
                k1: a1,
                k2: a2,
                k3: a3,
                k4: a4,
                k5: a5,
            },
            DistortionModel::Acm {
                k1: b1,
                k2: b2,
                k3: b3,
                k4: b4,
                k5: b5,
            },
        ) => Some(DistortionModel::Acm {
            k1: lerp(a1, b1, t),
            k2: lerp(a2, b2, t),
            k3: lerp(a3, b3, t),
            k4: lerp(a4, b4, t),
            k5: lerp(a5, b5, t),
        }),
        _ => None,
    }
}

fn lerp_tca(a: TcaModel, b: TcaModel, t: f32) -> Option<TcaModel> {
    match (a, b) {
        (TcaModel::Linear { kr: a1, kb: a2 }, TcaModel::Linear { kr: b1, kb: b2 }) => {
            Some(TcaModel::Linear {
                kr: lerp(a1, b1, t),
                kb: lerp(a2, b2, t),
            })
        }
        (
            TcaModel::Poly3 {
                br: a_br,
                cr: a_cr,
                vr: a_vr,
                bb: a_bb,
                cb: a_cb,
                vb: a_vb,
            },
            TcaModel::Poly3 {
                br: b_br,
                cr: b_cr,
                vr: b_vr,
                bb: b_bb,
                cb: b_cb,
                vb: b_vb,
            },
        ) => Some(TcaModel::Poly3 {
            br: lerp(a_br, b_br, t),
            cr: lerp(a_cr, b_cr, t),
            vr: lerp(a_vr, b_vr, t),
            bb: lerp(a_bb, b_bb, t),
            cb: lerp(a_cb, b_cb, t),
            vb: lerp(a_vb, b_vb, t),
        }),
        (
            TcaModel::Acm {
                alpha: a_al,
                beta: a_be,
            },
            TcaModel::Acm {
                alpha: b_al,
                beta: b_be,
            },
        ) => Some(TcaModel::Acm {
            alpha: [
                lerp(a_al[0], b_al[0], t),
                lerp(a_al[1], b_al[1], t),
                lerp(a_al[2], b_al[2], t),
                lerp(a_al[3], b_al[3], t),
            ],
            beta: [
                lerp(a_be[0], b_be[0], t),
                lerp(a_be[1], b_be[1], t),
                lerp(a_be[2], b_be[2], t),
                lerp(a_be[3], b_be[3], t),
            ],
        }),
        _ => None,
    }
}

fn lerp_vignetting(a: VignettingModel, b: VignettingModel, t: f32) -> VignettingModel {
    match (a, b) {
        (
            VignettingModel::Pa {
                k1: a1,
                k2: a2,
                k3: a3,
            },
            VignettingModel::Pa {
                k1: b1,
                k2: b2,
                k3: b3,
            },
        ) => VignettingModel::Pa {
            k1: lerp(a1, b1, t),
            k2: lerp(a2, b2, t),
            k3: lerp(a3, b3, t),
        },
    }
}

fn sanitize_positive(value: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else if fallback.is_finite() && fallback > 0.0 {
        fallback
    } else {
        1.0
    }
}

/// Applies Step 1a Lensfun optical corrections in camera-linear RGB (`f32`).
///
/// Returns `None` when no active correction applies (caller reuses `source`
/// with zero allocation).
pub fn apply_lens_correction(
    source: &LinearRgbImage,
    settings: &LensCorrectionState,
    profile: Option<&ResolvedLensProfile>,
) -> Option<LinearRgbImage> {
    if !settings.is_active() {
        return None;
    }
    let profile = profile?;
    let distortion = settings.distortion.then_some(profile.distortion).flatten();
    let tca = settings.tca.then_some(profile.tca).flatten();
    let vignetting = settings.vignetting.then_some(profile.vignetting).flatten();

    if distortion.is_none() && tca.is_none() && vignetting.is_none() {
        return None;
    }

    let geometry = LensGeometry::new(source.width, source.height, profile);

    // Fast path: vignetting only (in-place linear division, zero resampling).
    if distortion.is_none() && tca.is_none() {
        let mut out = source.clone();
        if let Some(vig) = vignetting {
            apply_vignetting_in_place(&mut out, &geometry, vig);
        }
        return Some(out);
    }

    // Vignetting runs before geometric warp (measured in sensor coordinates).
    let vig_buffer: Option<LinearRgbImage> = vignetting.map(|vig| {
        let mut buf = source.clone();
        apply_vignetting_in_place(&mut buf, &geometry, vig);
        buf
    });
    let warp_source = vig_buffer.as_ref().unwrap_or(source);

    let auto_scale = if settings.auto_scale {
        distortion
            .map(|model| compute_distortion_auto_scale(&geometry, model))
            .unwrap_or(1.0)
    } else {
        1.0
    };

    Some(warp_distortion_and_tca(
        warp_source,
        &geometry,
        distortion,
        tca,
        auto_scale,
    ))
}

struct LensGeometry {
    width: usize,
    height: usize,
    center_x: f32,
    center_y: f32,
    /// Pixels per 1.0 Lensfun distortion/TCA unit (half calibration frame height).
    unit_px: f32,
    /// Pixels per 1.0 ACM unit (`focal_len_mm / mm_per_px`).
    acm_unit_px: f32,
    /// Pixels per 1.0 vignetting unit (half calibration sensor diagonal).
    vig_unit_px: f32,
}

impl LensGeometry {
    fn new(width: usize, height: usize, profile: &ResolvedLensProfile) -> Self {
        let w = width.max(1) as f32;
        let h = height.max(1) as f32;
        let diag = (w - 1.0).max(1.0).hypot((h - 1.0).max(1.0));
        let cam_crop = sanitize_positive(profile.camera_cropfactor, 1.0);
        let lens_crop = sanitize_positive(profile.lens_cropfactor, cam_crop);
        let aspect = sanitize_positive(profile.aspect_ratio, 1.5);
        let focal_mm = sanitize_positive(profile.focal_len, 50.0);

        let crop_ratio = cam_crop / lens_crop;
        let vig_unit_px = (0.5 * diag * crop_ratio).max(1.0);
        let unit_px = (vig_unit_px / aspect.hypot(1.0)).max(1.0);
        let mm_per_px = (FULL_FRAME_DIAGONAL_MM / cam_crop) / diag;
        let acm_unit_px = (focal_mm / mm_per_px).max(1.0);

        let center_x = (w - 1.0) * 0.5 + profile.center_x * unit_px;
        let center_y = (h - 1.0) * 0.5 + profile.center_y * unit_px;

        Self {
            width,
            height,
            center_x,
            center_y,
            unit_px,
            acm_unit_px,
            vig_unit_px,
        }
    }
}

fn apply_vignetting_in_place(
    image: &mut LinearRgbImage,
    geom: &LensGeometry,
    model: VignettingModel,
) {
    let VignettingModel::Pa { k1, k2, k3 } = model;
    let inv_vig = 1.0 / geom.vig_unit_px;
    let width = image.width;
    let height = image.height;
    let center_x = geom.center_x;
    let center_y = geom.center_y;

    for_each_row_band_mut(&mut image.data, height, width * 3, |start_row, band| {
        let row_stride = width * 3;
        for (local_y, row_rgb) in band.chunks_exact_mut(row_stride).enumerate() {
            let y = start_row + local_y;
            let dy = (y as f32 - center_y) * inv_vig;
            let dy2 = dy * dy;
            let row_pixels = row_rgb.as_chunks_mut::<3>().0;
            for (x, pixel) in row_pixels.iter_mut().enumerate() {
                let dx = (x as f32 - center_x) * inv_vig;
                let r2 = dx * dx + dy2;
                let falloff =
                    (1.0 + r2 * (k1 + r2 * (k2 + r2 * k3))).max(MIN_VIGNETTING_FALLOFF);
                let gain = 1.0 / falloff;
                pixel[0] = (pixel[0] * gain).max(0.0);
                pixel[1] = (pixel[1] * gain).max(0.0);
                pixel[2] = (pixel[2] * gain).max(0.0);
            }
        }
    });
}

/// Maps an undistorted offset `(dx, dy)` (in pixels from optical center) to a
/// distorted source offset `(dx_src, dy_src)` in pixels.
#[inline]
fn distort_offset(dx: f32, dy: f32, geom: &LensGeometry, model: DistortionModel) -> (f32, f32) {
    match model {
        DistortionModel::Poly3 { k1 } => {
            let inv = 1.0 / geom.unit_px;
            let nx = dx * inv;
            let ny = dy * inv;
            let r2 = nx * nx + ny * ny;
            let scale = 1.0 - k1 + k1 * r2;
            (dx * scale, dy * scale)
        }
        DistortionModel::Poly5 { k1, k2 } => {
            let inv = 1.0 / geom.unit_px;
            let nx = dx * inv;
            let ny = dy * inv;
            let r2 = nx * nx + ny * ny;
            let scale = 1.0 + r2 * (k1 + r2 * k2);
            (dx * scale, dy * scale)
        }
        DistortionModel::Ptlens { a, b, c } => {
            let inv = 1.0 / geom.unit_px;
            let nx = dx * inv;
            let ny = dy * inv;
            let r = nx.hypot(ny);
            let d = 1.0 - a - b - c;
            let scale = ((a * r + b) * r + c) * r + d;
            (dx * scale, dy * scale)
        }
        DistortionModel::Acm { k1, k2, k3, k4, k5 } => {
            let inv = 1.0 / geom.acm_unit_px;
            let x = dx * inv;
            let y = dy * inv;
            let r2 = x * x + y * y;
            let radial = 1.0 + r2 * (k1 + r2 * (k2 + r2 * k3));
            let xd = x * radial + 2.0 * k4 * x * y + k5 * (r2 + 2.0 * x * x);
            let yd = y * radial + k4 * (r2 + 2.0 * y * y) + 2.0 * k5 * x * y;
            (xd * geom.acm_unit_px, yd * geom.acm_unit_px)
        }
    }
}

/// Computes `(scale_r, scale_b)` TCA multipliers for a distorted pixel offset
/// `(dx, dy)` relative to optical center.
#[inline]
fn tca_scales(dx: f32, dy: f32, geom: &LensGeometry, model: TcaModel) -> (f32, f32) {
    match model {
        TcaModel::Linear { kr, kb } => (kr, kb),
        TcaModel::Poly3 {
            br,
            cr,
            vr,
            bb,
            cb,
            vb,
        } => {
            let r = dx.hypot(dy) / geom.unit_px;
            let sr = (br * r + cr) * r + vr;
            let sb = (bb * r + cb) * r + vb;
            (sr, sb)
        }
        TcaModel::Acm { alpha, beta } => {
            let inv = 1.0 / geom.acm_unit_px;
            let nx = dx * inv;
            let ny = dy * inv;
            let r2 = nx * nx + ny * ny;
            let sr = alpha[0] + r2 * (alpha[1] + r2 * (alpha[2] + r2 * alpha[3]));
            let sb = beta[0] + r2 * (beta[1] + r2 * (beta[2] + r2 * beta[3]));
            (sr, sb)
        }
    }
}

/// Finds the largest scale factor in `[0.5, 1.5]` such that all sampled points
/// along the 4 edges of the output frame map inside the source image bounds.
fn compute_distortion_auto_scale(geom: &LensGeometry, model: DistortionModel) -> f32 {
    let max_x = (geom.width.saturating_sub(1)) as f32;
    let max_y = (geom.height.saturating_sub(1)) as f32;
    const SAMPLES: usize = 32;

    let fits = |scale: f32| -> bool {
        for i in 0..=SAMPLES {
            let t = i as f32 / SAMPLES as f32;
            let border_points = [
                (t * max_x, 0.0),
                (t * max_x, max_y),
                (0.0, t * max_y),
                (max_x, t * max_y),
            ];
            for (px, py) in border_points {
                let dx = (px - geom.center_x) * scale;
                let dy = (py - geom.center_y) * scale;
                let (sdx, sdy) = distort_offset(dx, dy, geom, model);
                let sx = geom.center_x + sdx;
                let sy = geom.center_y + sdy;
                if !sx.is_finite()
                    || !sy.is_finite()
                    || sx < 0.0
                    || sx > max_x
                    || sy < 0.0
                    || sy > max_y
                {
                    return false;
                }
            }
        }
        true
    };

    let mut lo = 0.5f32;
    let mut hi = 1.5f32;
    if !fits(lo) {
        return 1.0;
    }
    for _ in 0..18 {
        let mid = 0.5 * (lo + hi);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

fn warp_distortion_and_tca(
    source: &LinearRgbImage,
    geom: &LensGeometry,
    distortion: Option<DistortionModel>,
    tca: Option<TcaModel>,
    auto_scale: f32,
) -> LinearRgbImage {
    let width = source.width;
    let height = source.height;
    let mut out = vec![0.0f32; width * height * 3];

    for_each_row_band_mut(&mut out, height, width * 3, |start_row, band| {
        let row_stride = width * 3;
        for (local_y, row_rgb) in band.chunks_exact_mut(row_stride).enumerate() {
            let y = start_row + local_y;
            let base_dy = (y as f32 - geom.center_y) * auto_scale;
            let row_pixels = row_rgb.as_chunks_mut::<3>().0;
            for (x, pixel) in row_pixels.iter_mut().enumerate() {
                let base_dx = (x as f32 - geom.center_x) * auto_scale;
                let (dx_g, dy_g) = match distortion {
                    Some(model) => distort_offset(base_dx, base_dy, geom, model),
                    None => (base_dx, base_dy),
                };
                match tca {
                    None => {
                        let sx = geom.center_x + dx_g;
                        let sy = geom.center_y + dy_g;
                        *pixel = sample_bicubic_rgb(source, sx, sy);
                    }
                    Some(tca_model) => {
                        let (sr, sb) = tca_scales(dx_g, dy_g, geom, tca_model);
                        let gx = geom.center_x + dx_g;
                        let gy = geom.center_y + dy_g;
                        let rx = geom.center_x + dx_g * sr;
                        let ry = geom.center_y + dy_g * sr;
                        let bx = geom.center_x + dx_g * sb;
                        let by = geom.center_y + dy_g * sb;
                        pixel[0] = sample_bicubic_channel(source, rx, ry, 0);
                        pixel[1] = sample_bicubic_channel(source, gx, gy, 1);
                        pixel[2] = sample_bicubic_channel(source, bx, by, 2);
                    }
                }
            }
        }
    });

    LinearRgbImage {
        width,
        height,
        data: out,
    }
}

/// Catmull-Rom cubic interpolation weights (`a = -0.5`) for fractional `t` in `[0, 1]`.
#[inline]
pub(crate) fn catmull_rom_weights(t: f32) -> [f32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    [
        -0.5 * t + t2 - 0.5 * t3,
        1.0 - 2.5 * t2 + 1.5 * t3,
        0.5 * t + 2.0 * t2 - 1.5 * t3,
        -0.5 * t2 + 0.5 * t3,
    ]
}

/// Samples all 3 RGB channels of `image` at `(x, y)` using Catmull-Rom bicubic
/// interpolation with clamped edges and a `>= 0.0` linear-light floor.
#[inline]
pub(crate) fn sample_bicubic_rgb(image: &LinearRgbImage, x: f32, y: f32) -> [f32; 3] {
    let w = image.width;
    let h = image.height;
    let max_x = (w - 1) as isize;
    let max_y = (h - 1) as isize;

    let ix = x.floor() as isize;
    let iy = y.floor() as isize;
    let wx = catmull_rom_weights(x - ix as f32);
    let wy = catmull_rom_weights(y - iy as f32);

    let xs = [
        (ix - 1).clamp(0, max_x) as usize,
        ix.clamp(0, max_x) as usize,
        (ix + 1).clamp(0, max_x) as usize,
        (ix + 2).clamp(0, max_x) as usize,
    ];

    let mut acc = [0.0f32; 3];
    for (j, &wy_j) in wy.iter().enumerate() {
        let sy = (iy + j as isize - 1).clamp(0, max_y) as usize;
        let row = sy * w * 3;
        let mut row_rgb = [0.0f32; 3];
        for (i, &wx_i) in wx.iter().enumerate() {
            let base = row + xs[i] * 3;
            row_rgb[0] += image.data[base] * wx_i;
            row_rgb[1] += image.data[base + 1] * wx_i;
            row_rgb[2] += image.data[base + 2] * wx_i;
        }
        acc[0] += row_rgb[0] * wy_j;
        acc[1] += row_rgb[1] * wy_j;
        acc[2] += row_rgb[2] * wy_j;
    }

    [acc[0].max(0.0), acc[1].max(0.0), acc[2].max(0.0)]
}

#[inline]
fn sample_bicubic_channel(image: &LinearRgbImage, x: f32, y: f32, channel: usize) -> f32 {
    let w = image.width;
    let h = image.height;
    let max_x = (w - 1) as isize;
    let max_y = (h - 1) as isize;

    let ix = x.floor() as isize;
    let iy = y.floor() as isize;
    let wx = catmull_rom_weights(x - ix as f32);
    let wy = catmull_rom_weights(y - iy as f32);

    let xs = [
        (ix - 1).clamp(0, max_x) as usize,
        ix.clamp(0, max_x) as usize,
        (ix + 1).clamp(0, max_x) as usize,
        (ix + 2).clamp(0, max_x) as usize,
    ];

    let mut acc = 0.0f32;
    for (j, &wy_j) in wy.iter().enumerate() {
        let sy = (iy + j as isize - 1).clamp(0, max_y) as usize;
        let row = sy * w * 3;
        let mut row_val = 0.0f32;
        for (i, &wx_i) in wx.iter().enumerate() {
            row_val += image.data[row + xs[i] * 3 + channel] * wx_i;
        }
        acc += row_val * wy_j;
    }

    acc.max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile() -> ResolvedLensProfile {
        ResolvedLensProfile {
            label: "Test 35mm f/2".to_string(),
            focal_len: 35.0,
            aperture: 2.8,
            distance: 1000.0,
            camera_cropfactor: 1.0,
            lens_cropfactor: 1.0,
            aspect_ratio: 1.5,
            center_x: 0.0,
            center_y: 0.0,
            distortion: Some(DistortionModel::Poly3 { k1: -0.02 }),
            tca: Some(TcaModel::Linear {
                kr: 1.0005,
                kb: 0.9995,
            }),
            vignetting: Some(VignettingModel::Pa {
                k1: -0.5,
                k2: 0.0,
                k3: 0.0,
            }),
        }
    }

    #[test]
    fn disabled_lens_correction_returns_none() {
        let img = LinearRgbImage::new(16, 12, vec![0.4; 16 * 12 * 3]).unwrap();
        let settings = LensCorrectionState::default();
        assert!(apply_lens_correction(&img, &settings, Some(&sample_profile())).is_none());
    }

    #[test]
    fn vignetting_brightens_corners_and_preserves_center() {
        let w = 31;
        let h = 21;
        let img = LinearRgbImage::new(w, h, vec![0.25; w * h * 3]).unwrap();
        let settings = LensCorrectionState {
            enabled: true,
            distortion: false,
            tca: false,
            vignetting: true,
            auto_scale: true,
            profile_override: None,
        };
        let corrected = apply_lens_correction(&img, &settings, Some(&sample_profile())).unwrap();
        let center_idx = ((h / 2) * w + (w / 2)) * 3;
        // Center r = 0 -> exact identity (0.25).
        assert!((corrected.data[center_idx] - 0.25).abs() < 1e-5);
        // Corner r = 1.0 -> falloff = 1.0 - 0.5 = 0.5 -> gain = 2.0 -> 0.50.
        assert!((corrected.data[0] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn distortion_auto_scale_keeps_corners_valid_for_pincushion() {
        let w = 48;
        let h = 32;
        let img = LinearRgbImage::new(w, h, vec![0.5; w * h * 3]).unwrap();
        let mut profile = sample_profile();
        profile.distortion = Some(DistortionModel::Poly5 { k1: 0.12, k2: 0.02 });
        profile.vignetting = None;
        profile.tca = None;
        let settings = LensCorrectionState {
            enabled: true,
            distortion: true,
            tca: false,
            vignetting: false,
            auto_scale: true,
            profile_override: None,
        };
        let corrected = apply_lens_correction(&img, &settings, Some(&profile)).unwrap();
        // Flat image warped with auto_scale should remain flat ~0.5 everywhere.
        for &v in &corrected.data {
            assert!((v - 0.5).abs() < 1e-4, "unexpected edge value {v}");
        }
    }

    #[test]
    fn interpolates_distortion_tca_and_vignetting_with_clamping() {
        let dist = [
            DistortionCalib {
                focal: 24.0,
                model: DistortionModel::Poly3 { k1: -0.04 },
            },
            DistortionCalib {
                focal: 70.0,
                model: DistortionModel::Poly3 { k1: 0.02 },
            },
        ];
        assert_eq!(
            interpolate_distortion(&dist, 16.0),
            Some(DistortionModel::Poly3 { k1: -0.04 })
        );
        assert_eq!(
            interpolate_distortion(&dist, 100.0),
            Some(DistortionModel::Poly3 { k1: 0.02 })
        );
        let mid = interpolate_distortion(&dist, 47.0).unwrap();
        match mid {
            DistortionModel::Poly3 { k1 } => assert!((k1 - (-0.01)).abs() < 1e-5),
            _ => panic!("expected Poly3"),
        }

        let vig = [
            VignettingCalib {
                focal: 24.0,
                aperture: 2.8,
                distance: 1000.0,
                model: VignettingModel::Pa {
                    k1: -0.8,
                    k2: 0.0,
                    k3: 0.0,
                },
            },
            VignettingCalib {
                focal: 24.0,
                aperture: 5.6,
                distance: 1000.0,
                model: VignettingModel::Pa {
                    k1: -0.2,
                    k2: 0.0,
                    k3: 0.0,
                },
            },
        ];
        // f/4.0 is exactly halfway in log stops between f/2.8 and f/5.6.
        let v_mid = interpolate_vignetting(&vig, 24.0, 4.0, 1000.0).unwrap();
        match v_mid {
            VignettingModel::Pa { k1, .. } => assert!((k1 - (-0.5)).abs() < 0.02),
        }
    }
}

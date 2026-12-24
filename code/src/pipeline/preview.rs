//! Ordered 5-step preview rendering and 8-bit sRGB display encoding.
//!
//! Deterministic execution order & color-space transitions (AGENTS.md
//! "Color Space Handling"):
//!
//! ```text
//! camera-linear RGB (f32, from LibRaw; no WB, no matrix, linear gamma)
//!   -> Step 1: Technical Corrections (apply_technical_stage, cached on worker)
//!        - 1a. Lens Profile Corrections (Lensfun XML: vignetting -> distortion + TCA)
//!        - 1b. Sensor Dust / Blemish Removal (pre-crop normalized coords, Heal/Clone)
//!        - 1c. Crop & Straighten (90° turns, flip, straighten angle, crop rect)
//!   -> Step 2: Normalization (apply_normalization_stage)
//!        - white balance (channel multipliers: custom or cam_mul * temp/tint, standard or wide)
//!        - camera -> working color space (Camera Default rgb_cam or Raw Sensor Identity)
//!        - exposure (linear gain 2^EV)
//!        - dehaze (atmospheric veil removal/addition in linear light)
//!        - tone shaping (blacks, whites, shadows, highlights, contrast)
//!        - presence / local contrast (clarity, texture)
//!   -> Step 3: Color Grading (apply_color_grading_stage, preset ⊕ user)
//!        - 3a. Channel Mixer (3×3 additive offsets / R↔B Swap)
//!        - 3b. HSL / Color Mixer (8 hue bands)
//!        - 3c. Vibrance & Saturation
//!        - 3d. Split Toning (Shadows / Midtones / Highlights + Balance)
//!        - 3e. Tone Curves (Master + R/G/B layered monotone splines)
//!   -> Step 4: Local Adjustments / Masks (apply_masks_stage, MaskView-weighted ops)
//!        - Linear Gradient, Radial Gradient, Brush, Luminance Range (Add / Subtract / Intersect)
//!        - 14 local adjustments in working linear Rec.709/sRGB
//!   -> Step 5: Output Effects (apply_effects_stage, preset ⊕ user)
//!        - 5a. Sharpening & Edge Masking
//!        - 5b. Film Grain (deterministic)
//!        - 5c. Creative Vignette
//!   -> sRGB display output (IEC 61966-2-1 transfer, 8-bit)
//! ```

use std::sync::OnceLock;

use uuid::Uuid;

use crate::core::presets;
use crate::core::sidecar::{
    AdjustmentState, AppliedPreset, ColorGradingState, CurvesState, EffectsState,
    NormalizationState, TechnicalState,
};
use crate::pipeline::blemish::apply_blemish_removal;
use crate::pipeline::color::{
    apply_color_matrix, apply_monochrome, apply_saturation, apply_vibrance, apply_white_balance,
    apply_white_balance_reconstructing_highlights, compute_white_balance_multipliers,
    resolve_color_matrix, ColorMatrix,
};
use crate::pipeline::crop::apply_crop_and_straighten;
use crate::pipeline::curves::apply_layered_curves;
use crate::pipeline::detail::{apply_clarity, apply_dehaze, apply_texture};
use crate::pipeline::downsample::downscale_linear_to_max_edge;
use crate::pipeline::effects::{apply_grain, apply_sharpening, apply_vignette};
use crate::pipeline::grade::{apply_channel_mixer, apply_hsl, apply_split_toning};
use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::lens::{apply_lens_correction, ResolvedLensProfile};
use crate::pipeline::mask_eval::apply_masks_stage;
use crate::pipeline::negative::apply_negative_inversion;
use crate::pipeline::parallel::for_each_row_band_mut;
use crate::pipeline::tone::{apply_exposure_compensation, apply_global_tone_fused};

/// LUT resolution for fast linear->sRGB display encoding.
/// 16384 steps cover `[0.0, 1.0]` with max error <= 1 LSB (exact at endpoints).
const SRGB_LUT_STEPS: usize = 16384;

/// Long-edge cap for Step 3 Preset gallery preview thumbnails (~86K pixels).
pub const PRESET_THUMB_MAX_EDGE: usize = 360;

/// Runs Step 1 (Technical Corrections) in camera-linear RGB (`f32`):
/// Lens Corrections -> Sensor Dust / Blemish Removal -> Crop & Straighten.
///
/// Returns `None` when Step 1 is an effective no-op so callers can reuse
/// `source` directly with zero extra allocation.
pub fn apply_technical_stage(
    source: &LinearRgbImage,
    technical: &TechnicalState,
    lens_profile: Option<&ResolvedLensProfile>,
    apply_crop_rect: bool,
    high_quality: bool,
) -> Option<LinearRgbImage> {
    let mut current: Option<LinearRgbImage> =
        apply_lens_correction(source, &technical.lens, lens_profile);

    if !technical.spots.is_empty() {
        let mut working = current.take().unwrap_or_else(|| source.clone());
        apply_blemish_removal(&mut working, &technical.spots);
        current = Some(working);
    }

    let crop_input = current.as_ref().unwrap_or(source);
    if let Some(cropped) =
        apply_crop_and_straighten(crop_input, &technical.crop, apply_crop_rect, high_quality)
    {
        current = Some(cropped);
    }

    if technical.negative.is_active() {
        let mut working = current.take().unwrap_or_else(|| source.clone());
        apply_negative_inversion(&mut working, &technical.negative);
        current = Some(working);
    }

    current
}

/// Runs Step 2 (Normalization) from a post-Step-1 camera-linear (or
/// negative-inverted positive linear) image into a caller-owned reusable `dst`
/// buffer, returning a working-linear Rec.709/sRGB image whose buffer can be
/// cached across Step 3/5 and Preset edits.
pub fn apply_normalization_into(
    post_step1: &LinearRgbImage,
    dst: &mut Vec<f32>,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    normalization: &NormalizationState,
    negative_inverted: bool,
    sensor_clip: Option<[f32; 3]>,
) -> LinearRgbImage {
    dst.clear();
    dst.extend_from_slice(&post_step1.data);

    let mut working = LinearRgbImage {
        width: post_step1.width,
        height: post_step1.height,
        data: std::mem::take(dst),
    };
    apply_normalization_stage(
        &mut working,
        camera_wb,
        color_matrix,
        normalization,
        negative_inverted,
        sensor_clip,
    );
    working
}

/// Runs Step 3 (Color Grading) from a cached post-Step-2 working-linear image
/// into a caller-owned reusable `dst` buffer so Step 4 mask interactions can
/// skip Steps 1, 2, and 3 completely.
pub fn apply_color_grading_into(
    post_step2: &LinearRgbImage,
    dst: &mut Vec<f32>,
    preset_color: Option<&ColorGradingState>,
    user_color: &ColorGradingState,
    normalization_monochrome: bool,
) -> LinearRgbImage {
    dst.clear();
    dst.extend_from_slice(&post_step2.data);

    let mut working = LinearRgbImage {
        width: post_step2.width,
        height: post_step2.height,
        data: std::mem::take(dst),
    };
    let effective_color = presets::compose_color_grading(preset_color, user_color);
    let effective_monochrome = normalization_monochrome || effective_color.monochrome;
    apply_color_grading_stage(
        &mut working,
        &effective_color,
        effective_monochrome,
        preset_color.map(|p| &p.curves),
        &user_color.curves,
    );
    working
}

/// Runs Steps 4–5 + 8-bit sRGB display encoding from a cached post-Step-3
/// working-linear image, reusing worker-owned `scratch`, `mask_buf`, and
/// `comp_buf` allocations. Optionally returns packed `u8` alpha bytes for
/// `overlay_mask_id`.
pub fn render_post_step3_into(
    post_step3: &LinearRgbImage,
    scratch: &mut Vec<f32>,
    mask_buf: &mut Vec<f32>,
    comp_buf: &mut Vec<f32>,
    adjustments: &AdjustmentState,
    overlay_mask_id: Option<Uuid>,
) -> (Vec<u8>, Option<Vec<u8>>) {
    scratch.clear();
    scratch.extend_from_slice(&post_step3.data);

    let mut working = LinearRgbImage {
        width: post_step3.width,
        height: post_step3.height,
        data: std::mem::take(scratch),
    };

    // Step 4: Local Adjustments / Masks.
    let overlay_alpha = apply_masks_stage(
        &mut working,
        &adjustments.masks,
        mask_buf,
        comp_buf,
        overlay_mask_id,
        adjustments.effective_monochrome(),
    );

    // Step 5: Output Effects (preset ⊕ user).
    let preset_effects = adjustments.preset.as_ref().map(|p| &p.effects);
    let effective_effects = presets::compose_effects(preset_effects, &adjustments.effects);
    apply_effects_stage(&mut working, &effective_effects);

    let rgb8 = encode_srgb_preview(&working);
    *scratch = working.data;
    (rgb8, overlay_alpha)
}

/// Runs Steps 3–5 + 8-bit sRGB display encoding from a cached post-Step-2
/// working-linear Rec.709/sRGB image into a caller-owned reusable `scratch` buffer.
pub fn render_post_step2_into(
    post_step2: &LinearRgbImage,
    scratch: &mut Vec<f32>,
    adjustments: &AdjustmentState,
) -> Vec<u8> {
    scratch.clear();
    scratch.extend_from_slice(&post_step2.data);

    let mut working = LinearRgbImage {
        width: post_step2.width,
        height: post_step2.height,
        data: std::mem::take(scratch),
    };

    apply_steps_3_4_and_5(&mut working, adjustments);

    // Final display conversion (working linear Rec.709/sRGB -> 8-bit sRGB).
    let rgb8 = encode_srgb_preview(&working);

    // Return the allocation to the caller for reuse on the next render.
    *scratch = working.data;
    rgb8
}

/// Runs Steps 2–5 + 8-bit sRGB display encoding from a post-Step-1
/// camera-linear RGB image into a caller-owned reusable `scratch` buffer.
pub fn render_post_step1_into(
    post_step1: &LinearRgbImage,
    scratch: &mut Vec<f32>,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    adjustments: &AdjustmentState,
    sensor_clip: Option<[f32; 3]>,
) -> Vec<u8> {
    scratch.clear();
    scratch.extend_from_slice(&post_step1.data);

    let mut working = LinearRgbImage {
        width: post_step1.width,
        height: post_step1.height,
        data: std::mem::take(scratch),
    };

    // Step 2: Global Exposure, White Balance & Presence (camera-linear -> working linear Rec.709/sRGB).
    apply_normalization_stage(
        &mut working,
        camera_wb,
        color_matrix,
        &adjustments.normalization,
        adjustments.technical.negative.is_active(),
        sensor_clip,
    );

    apply_steps_3_4_and_5(&mut working, adjustments);

    // Final display conversion (working linear Rec.709/sRGB -> 8-bit sRGB).
    let rgb8 = encode_srgb_preview(&working);

    // Return the allocation to the caller for reuse on the next render.
    *scratch = working.data;
    rgb8
}

fn apply_steps_3_4_and_5(working: &mut LinearRgbImage, adjustments: &AdjustmentState) {
    // Resolve layered preset ⊕ user look for Steps 3 & 5.
    // Curves compose directly as exact layered LUTs (`f_user(f_preset(x))`),
    // avoiding any control-point resampling error during live rendering.
    let preset_color = adjustments.preset.as_ref().map(|p| &p.color);
    let preset_effects = adjustments.preset.as_ref().map(|p| &p.effects);
    let effective_color = presets::compose_color_grading(preset_color, &adjustments.color);
    let effective_effects = presets::compose_effects(preset_effects, &adjustments.effects);
    let effective_monochrome = adjustments.normalization.monochrome || effective_color.monochrome;

    // Step 3: Global & Selective Color Adjustments (working linear Rec.709/sRGB).
    apply_color_grading_stage(
        working,
        &effective_color,
        effective_monochrome,
        preset_color.map(|p| &p.curves),
        &adjustments.color.curves,
    );

    // Step 4: Local Adjustments / Masks (working linear Rec.709/sRGB).
    if !adjustments.masks.is_neutral() {
        let mut mask_buf = Vec::new();
        let mut comp_buf = Vec::new();
        apply_masks_stage(
            working,
            &adjustments.masks,
            &mut mask_buf,
            &mut comp_buf,
            None,
            effective_monochrome,
        );
    }

    // Step 5: Output Effects (working linear Rec.709/sRGB).
    apply_effects_stage(working, &effective_effects);
}

/// Convenience wrapper running the full `1 -> 2 -> 3 -> 4 -> 5 -> sRGB`
/// pipeline without an external Step 1 cache (used by Culling previews and
/// unit tests).
pub fn render_preview_into(
    source: &LinearRgbImage,
    scratch: &mut Vec<f32>,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    adjustments: &AdjustmentState,
    sensor_clip: Option<[f32; 3]>,
) -> Vec<u8> {
    let post_step1 = apply_technical_stage(source, &adjustments.technical, None, true, true);
    let stage2_input = post_step1.as_ref().unwrap_or(source);
    render_post_step1_into(
        stage2_input,
        scratch,
        camera_wb,
        color_matrix,
        adjustments,
        sensor_clip,
    )
}

/// Final encoded sRGB pixel payload produced for export (8-bit or 16-bit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportPixels {
    Rgb8(Vec<u8>),
    Rgb16(Vec<u16>),
}

/// Renders a full-resolution camera-linear RAW buffer through all 5 pipeline
/// stages (`1 -> 2 -> 3 -> 4 -> 5 -> optional linear downscale`) into working
/// linear Rec.709/sRGB (`f32`), taking ownership of `image` so intermediate
/// buffers are dropped immediately and peak RAM stays minimal on 45–60 MP
/// sensors.
///
/// Used by multi-format export so each Virtual Edit runs the 5-step pipeline
/// once and can emit both 16-bit and 8-bit outputs from the same render.
#[allow(clippy::too_many_arguments)]
pub fn render_full_export_linear(
    mut image: LinearRgbImage,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    lens_profile: Option<&ResolvedLensProfile>,
    adjustments: &AdjustmentState,
    max_long_edge: Option<u32>,
    sensor_clip: Option<[f32; 3]>,
) -> LinearRgbImage {
    if let Some(corrected) =
        apply_lens_correction(&image, &adjustments.technical.lens, lens_profile)
    {
        image = corrected;
    }
    if !adjustments.technical.spots.is_empty() {
        apply_blemish_removal(&mut image, &adjustments.technical.spots);
    }
    if let Some(cropped) =
        apply_crop_and_straighten(&image, &adjustments.technical.crop, true, true)
    {
        image = cropped;
    }
    if adjustments.technical.negative.is_active() {
        apply_negative_inversion(&mut image, &adjustments.technical.negative);
    }

    apply_normalization_stage(
        &mut image,
        camera_wb,
        color_matrix,
        &adjustments.normalization,
        adjustments.technical.negative.is_active(),
        sensor_clip,
    );
    apply_steps_3_4_and_5(&mut image, adjustments);

    if let Some(cap) = max_long_edge {
        let cap = (cap as usize).max(1);
        if image.width.max(image.height) > cap {
            image = downscale_linear_to_max_edge(&image, cap);
        }
    }

    image
}

/// Renders a full-resolution camera-linear RAW buffer through all 5 pipeline
/// stages (`1 -> 2 -> 3 -> 4 -> 5 -> optional linear downscale -> sRGB`) for
/// single-format export.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
pub fn render_full_export(
    image: LinearRgbImage,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    lens_profile: Option<&ResolvedLensProfile>,
    adjustments: &AdjustmentState,
    max_long_edge: Option<u32>,
    sensor_clip: Option<[f32; 3]>,
    output_16bit: bool,
) -> (ExportPixels, [usize; 2]) {
    let linear = render_full_export_linear(
        image,
        camera_wb,
        color_matrix,
        lens_profile,
        adjustments,
        max_long_edge,
        sensor_clip,
    );
    let size = [linear.width, linear.height];
    let pixels = if output_16bit {
        ExportPixels::Rgb16(encode_srgb_u16(&linear))
    } else {
        ExportPixels::Rgb8(encode_srgb_preview(&linear))
    };
    drop(linear);
    (pixels, size)
}

/// Convenience wrapper rendering a full-resolution export directly to 8-bit sRGB.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
pub fn render_full_export_srgb(
    image: LinearRgbImage,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    lens_profile: Option<&ResolvedLensProfile>,
    adjustments: &AdjustmentState,
    max_long_edge: Option<u32>,
    sensor_clip: Option<[f32; 3]>,
) -> (Vec<u8>, [usize; 2]) {
    let (pixels, size) = render_full_export(
        image,
        camera_wb,
        color_matrix,
        lens_profile,
        adjustments,
        max_long_edge,
        sensor_clip,
        false,
    );
    match pixels {
        ExportPixels::Rgb8(rgb8) => (rgb8, size),
        ExportPixels::Rgb16(_) => unreachable!("output_16bit=false always returns Rgb8"),
    }
}

/// Builds the shared post-Step-2 linear preview base (`<= PRESET_THUMB_MAX_EDGE`)
/// once for all cards in the Step 3 Preset gallery.
///
/// Steps 1 & 2 are invariant across presets (Presets strictly own Steps 3 & 5),
/// so running downscale + Step 2 once reduces per-preset rendering to ~1 ms.
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_preset_thumb_base(
    post_step1: &LinearRgbImage,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    normalization: &NormalizationState,
    negative_inverted: bool,
    sensor_clip: Option<[f32; 3]>,
) -> LinearRgbImage {
    let mut thumb = downscale_linear_to_max_edge(post_step1, PRESET_THUMB_MAX_EDGE);
    apply_normalization_stage(
        &mut thumb,
        camera_wb,
        color_matrix,
        normalization,
        negative_inverted,
        sensor_clip,
    );
    thumb
}

/// Renders one Step 3 Preset gallery thumbnail from the shared `post_step2`
/// working-linear base into a reusable caller-owned `scratch` buffer, composing
/// `preset` beneath the user's current Step 3 & Step 5 slider offsets.
pub fn render_preset_thumb_into(
    post_step2: &LinearRgbImage,
    scratch: &mut Vec<f32>,
    user_color: &ColorGradingState,
    user_effects: &EffectsState,
    preset: Option<&AppliedPreset>,
    normalization_monochrome: bool,
) -> Vec<u8> {
    scratch.clear();
    scratch.extend_from_slice(&post_step2.data);

    let mut working = LinearRgbImage {
        width: post_step2.width,
        height: post_step2.height,
        data: std::mem::take(scratch),
    };

    let preset_color = preset.map(|p| &p.color);
    let preset_effects = preset.map(|p| &p.effects);
    let effective_color = presets::compose_color_grading(preset_color, user_color);
    let effective_effects = presets::compose_effects(preset_effects, user_effects);
    let effective_monochrome = normalization_monochrome || effective_color.monochrome;

    apply_color_grading_stage(
        &mut working,
        &effective_color,
        effective_monochrome,
        preset_color.map(|p| &p.curves),
        &user_color.curves,
    );
    apply_effects_stage(&mut working, &effective_effects);

    let rgb8 = encode_srgb_preview(&working);
    *scratch = working.data;
    rgb8
}

/// Step 2 pipeline stage: converts camera-linear RGB into white-balanced
/// working linear Rec.709/sRGB, then applies exposure, dehaze, tone shaping,
/// and presence adjustments.
///
/// When `negative_inverted` is true, Step 1d has already neutralized the film
/// base / scanning backlight and inverted into positive linear RGB, so the
/// scanning camera's raw `camera_wb` and Bayer `color_matrix` are bypassed
/// (neutral `[1.0, 1.0, 1.0]` base WB and `ColorMatrix::IDENTITY`), letting
/// Step 2's Temperature/Tint, WB Pipette, and Exposure work intuitively on the
/// positive image.
pub(crate) fn apply_normalization_stage(
    image: &mut LinearRgbImage,
    camera_wb: [f32; 3],
    color_matrix: &ColorMatrix,
    normalization: &NormalizationState,
    negative_inverted: bool,
    sensor_clip: Option<[f32; 3]>,
) {
    let effective_camera_wb = if negative_inverted {
        [1.0, 1.0, 1.0]
    } else {
        camera_wb
    };
    // Camera-linear RGB -> white-balanced camera-linear RGB.
    let wb_multipliers = compute_white_balance_multipliers(
        effective_camera_wb,
        normalization.wb_custom_mul,
        normalization.wb_temperature,
        normalization.wb_tint,
        normalization.wb_range,
    );
    if let Some(clip) = sensor_clip.filter(|_| !negative_inverted) {
        apply_white_balance_reconstructing_highlights(image, wb_multipliers, clip);
    } else {
        apply_white_balance(image, wb_multipliers, None);
    }

    // White-balanced camera-linear RGB -> working linear Rec.709/sRGB.
    let effective_matrix = if negative_inverted {
        ColorMatrix::IDENTITY
    } else {
        resolve_color_matrix(color_matrix, normalization.color_profile)
    };
    apply_color_matrix(image, &effective_matrix);

    // Exposure + physical-space atmospheric dehaze in working linear RGB.
    apply_exposure_compensation(image, normalization.exposure_ev, None);
    apply_dehaze(image, normalization.dehaze, None);

    // Global tone shaping in working linear Rec.709/sRGB (HDR-preserving,
    // fused single-pass LUT for Blacks -> Whites -> Shadows -> Highlights -> Contrast).
    apply_global_tone_fused(
        image,
        normalization.blacks,
        normalization.whites,
        normalization.shadows,
        normalization.highlights,
        normalization.contrast,
        None,
    );

    // Spatial presence / detail shaping (clarity, texture).
    apply_clarity(image, normalization.clarity, None);
    apply_texture(image, normalization.texture, None);
}

/// Step 3 pipeline stage: creative color grading in working linear Rec.709/sRGB.
///
/// When `effective_monochrome` is true, Rec.709 linear luminance collapse runs
/// after Channel Mixer & 8-band HSL Luminance (`B&W Mix`) and before Split
/// Toning & Tone Curves (replacing Vibrance & Saturation).
pub(crate) fn apply_color_grading_stage(
    image: &mut LinearRgbImage,
    color: &ColorGradingState,
    effective_monochrome: bool,
    preset_curves: Option<&CurvesState>,
    user_curves: &CurvesState,
) {
    apply_channel_mixer(image, &color.channel_mixer, None);
    apply_hsl(image, &color.hsl, effective_monochrome, None);
    if effective_monochrome {
        apply_monochrome(image);
    } else {
        apply_vibrance(image, color.vibrance, None);
        apply_saturation(image, color.saturation, None);
    }
    apply_split_toning(image, &color.split_toning, None);
    apply_layered_curves(image, preset_curves, user_curves, None);
}

/// Step 5 pipeline stage: output effects in working linear Rec.709/sRGB.
pub(crate) fn apply_effects_stage(image: &mut LinearRgbImage, effects: &EffectsState) {
    apply_sharpening(image, &effects.sharpening, None);
    apply_grain(image, &effects.grain, None);
    apply_vignette(image, &effects.vignette, None);
}

/// Display conversion (final 8-bit step per AGENTS.md): encodes a linear
/// Rec.709/sRGB buffer to 8-bit sRGB for egui presentation. One byte per
/// channel, RGB packed, row-major. Input values outside `[0, 1]` are clamped.
pub fn encode_srgb_preview(image: &LinearRgbImage) -> Vec<u8> {
    let lut = srgb_lut();
    let scale = SRGB_LUT_STEPS as f32;
    let width = image.width;
    let height = image.height;
    let row_stride = width * 3;
    let mut output = vec![0u8; image.data.len()];
    let src = &image.data;

    for_each_row_band_mut(&mut output, height, row_stride, |start_row, band| {
        let src_start = start_row * row_stride;
        let src_band = &src[src_start..src_start + band.len()];
        for (dst, &linear) in band.iter_mut().zip(src_band.iter()) {
            let clamped = if linear.is_finite() {
                linear.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let index = (clamped * scale + 0.5) as usize;
            *dst = lut[index.min(SRGB_LUT_STEPS)];
        }
    });
    output
}

/// High-bit-depth export conversion: encodes a linear Rec.709/sRGB buffer
/// directly to 16-bit sRGB (`0..=65535`, RGB packed, row-major) using the exact
/// IEC 61966-2-1 transfer function without 8-bit quantization.
pub fn encode_srgb_u16(image: &LinearRgbImage) -> Vec<u16> {
    let width = image.width;
    let height = image.height;
    let row_stride = width * 3;
    let mut output = vec![0u16; image.data.len()];
    let src = &image.data;

    for_each_row_band_mut(&mut output, height, row_stride, |start_row, band| {
        let src_start = start_row * row_stride;
        let src_band = &src[src_start..src_start + band.len()];
        for (dst, &linear) in band.iter_mut().zip(src_band.iter()) {
            *dst = linear_to_srgb_u16_component(linear);
        }
    });
    output
}

/// Quantizes an already sRGB-encoded 16-bit buffer (`0..=65535`) down to 8-bit
/// sRGB (`0..=255`) using exact rounding. Used by multi-format export so the
/// large `f32` linear buffer can be dropped right after 16-bit encoding without
/// ever holding `f32`, `u16`, and `u8` simultaneously.
pub fn quantize_srgb_u16_to_u8(rgb16: &[u16], width: usize, height: usize) -> Vec<u8> {
    let row_stride = width * 3;
    let mut output = vec![0u8; rgb16.len()];
    if width == 0 || height == 0 || rgb16.len() != height * row_stride {
        for (dst, &v) in output.iter_mut().zip(rgb16.iter()) {
            *dst = ((u32::from(v) * 255 + 32767) / 65535) as u8;
        }
        return output;
    }
    for_each_row_band_mut(&mut output, height, row_stride, |start_row, band| {
        let src_start = start_row * row_stride;
        let src_band = &rgb16[src_start..src_start + band.len()];
        for (dst, &v) in band.iter_mut().zip(src_band.iter()) {
            *dst = ((u32::from(v) * 255 + 32767) / 65535) as u8;
        }
    });
    output
}

fn srgb_lut() -> &'static [u8; SRGB_LUT_STEPS + 1] {
    static LUT: OnceLock<[u8; SRGB_LUT_STEPS + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0u8; SRGB_LUT_STEPS + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let linear = i as f32 / SRGB_LUT_STEPS as f32;
            *slot = linear_to_srgb_component(linear);
        }
        table
    })
}

/// Linear-light `[0, 1]` value to `[0, 1]` sRGB via IEC 61966-2-1 transfer.
#[inline]
fn linear_to_srgb_unit(linear: f32) -> f32 {
    let clamped = if linear.is_finite() {
        linear.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if clamped <= 0.0031308 {
        clamped * 12.92
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    }
}

/// Linear-light `[0, 1]` value to 8-bit sRGB, using the standard sRGB
/// transfer function (IEC 61966-2-1).
fn linear_to_srgb_component(linear: f32) -> u8 {
    (linear_to_srgb_unit(linear) * 255.0 + 0.5) as u8
}

/// Linear-light `[0, 1]` value to 16-bit sRGB (`0..=65535`).
#[inline]
fn linear_to_srgb_u16_component(linear: f32) -> u16 {
    (linear_to_srgb_unit(linear) * 65535.0 + 0.5) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn srgb_lut_matches_exact_formula_within_one_lsb() {
        let samples: Vec<f32> = (0..=1000).map(|i| i as f32 / 1000.0).collect();
        let mut rgb = Vec::with_capacity(samples.len() * 3);
        for &v in &samples {
            rgb.extend_from_slice(&[v, v, v]);
        }
        let img = LinearRgbImage::new(samples.len(), 1, rgb).unwrap();
        let encoded = encode_srgb_preview(&img);

        let mut prev = 0u8;
        for (i, &v) in samples.iter().enumerate() {
            let lut_val = encoded[i * 3];
            let exact = linear_to_srgb_component(v);
            assert!(
                lut_val.abs_diff(exact) <= 1,
                "LUT mismatch at {v}: lut={lut_val}, exact={exact}"
            );
            assert!(lut_val >= prev, "LUT not monotonic at {v}");
            prev = lut_val;
        }
        assert_eq!(encoded[0], 0);
        assert_eq!(encoded[encoded.len() - 1], 255);
    }

    #[test]
    fn preview_is_one_byte_per_channel() {
        let image = LinearRgbImage::new(2, 1, vec![0.0, 0.5, 1.0, 1.0, 0.5, 0.0]).unwrap();
        let encoded = encode_srgb_preview(&image);
        assert_eq!(encoded.len(), 6);
        assert_eq!(encoded[0], 0);
        assert_eq!(encoded[2], 255);
    }

    #[test]
    fn render_preview_into_is_deterministic_and_reuses_scratch() {
        let source = LinearRgbImage::new(2, 1, vec![0.2, 0.3, 0.4, 0.8, 0.6, 0.3]).unwrap();
        let mut scratch = Vec::new();
        let adjustments = AdjustmentState {
            technical: TechnicalState::default(),
            normalization: NormalizationState {
                exposure_ev: 0.5,
                wb_temperature: 15.0,
                wb_tint: -5.0,
                contrast: 20.0,
                highlights: -25.0,
                shadows: 20.0,
                whites: 10.0,
                blacks: -5.0,
                texture: 15.0,
                clarity: 20.0,
                dehaze: 10.0,
                ..NormalizationState::default()
            },
            color: ColorGradingState {
                vibrance: 15.0,
                saturation: 10.0,
                ..ColorGradingState::default()
            },
            ..AdjustmentState::default()
        };

        let first = render_preview_into(
            &source,
            &mut scratch,
            [1.8, 1.0, 1.4],
            &ColorMatrix::IDENTITY,
            &adjustments,
            Some([1.0, 1.0, 1.0]),
        );
        let capacity_after_first = scratch.capacity();
        assert_eq!(scratch.len(), source.data.len());

        let second = render_preview_into(
            &source,
            &mut scratch,
            [1.8, 1.0, 1.4],
            &ColorMatrix::IDENTITY,
            &adjustments,
            Some([1.0, 1.0, 1.0]),
        );
        assert_eq!(first, second);
        assert_eq!(scratch.capacity(), capacity_after_first);
    }

    #[test]
    fn neutral_color_grading_and_effects_stages_are_noops() {
        let mut working = LinearRgbImage::new(2, 1, vec![0.2, 0.4, 0.6, 0.7, 0.3, 0.1]).unwrap();
        let before = working.data.clone();
        let neutral_curves = CurvesState::default();
        apply_color_grading_stage(
            &mut working,
            &ColorGradingState::default(),
            false,
            None,
            &neutral_curves,
        );
        apply_effects_stage(&mut working, &EffectsState::default());
        assert_eq!(working.data, before);
    }

    #[test]
    fn preset_thumb_pipeline_downscales_reuses_scratch_and_applies_preset() {
        let mut data = Vec::with_capacity(720 * 360 * 3);
        for _ in 0..(720 * 360) {
            data.extend_from_slice(&[0.6, 0.3, 0.15]);
        }
        let post_step1 = LinearRgbImage::new(720, 360, data).unwrap();
        let base = build_preset_thumb_base(
            &post_step1,
            [1.0, 1.0, 1.0],
            &ColorMatrix::IDENTITY,
            &NormalizationState::default(),
            false,
            Some([1.0, 1.0, 1.0]),
        );
        assert_eq!(base.width, PRESET_THUMB_MAX_EDGE);
        assert_eq!(base.height, 180);

        let mut scratch = Vec::new();
        let neutral_rgb = render_preset_thumb_into(
            &base,
            &mut scratch,
            &ColorGradingState::default(),
            &EffectsState::default(),
            None,
            false,
        );
        let cap_after_first = scratch.capacity();

        let bw_preset = AppliedPreset {
            id: "test:bw".to_string(),
            name: "B&W".to_string(),
            color: ColorGradingState {
                monochrome: true,
                ..ColorGradingState::default()
            },
            effects: EffectsState::default(),
        };
        let bw_rgb = render_preset_thumb_into(
            &base,
            &mut scratch,
            &ColorGradingState::default(),
            &EffectsState::default(),
            Some(&bw_preset),
            false,
        );
        assert_eq!(scratch.capacity(), cap_after_first);
        assert_eq!(bw_rgb.len(), base.width * base.height * 3);
        // Neutral is chromatic (R > B), while B&W preset turns R == G == B.
        assert!(neutral_rgb[0] > neutral_rgb[2]);
        assert!((bw_rgb[0] as i16 - bw_rgb[2] as i16).abs() <= 1);
    }

    #[test]
    fn render_full_export_srgb_matches_preview_pipeline_across_all_steps() {
        use crate::core::sidecar::{
            CropState, GrainState, LinearGradientMask, LocalAdjustments, LocalMask, MaskCombineOp,
            MaskComponent, MaskShape, MasksState, SharpeningState,
        };

        let mut data = Vec::with_capacity(16 * 12 * 3);
        for y in 0..12 {
            for x in 0..16 {
                data.push(0.15 + 0.04 * x as f32);
                data.push(0.10 + 0.05 * y as f32);
                data.push(0.20 + 0.02 * (x + y) as f32);
            }
        }
        let source = LinearRgbImage::new(16, 12, data).unwrap();
        let adjustments = AdjustmentState {
            technical: TechnicalState {
                crop: CropState {
                    left: 0.125,
                    top: 0.0,
                    right: 0.875,
                    bottom: 0.75,
                    ..CropState::default()
                },
                ..TechnicalState::default()
            },
            normalization: NormalizationState {
                exposure_ev: 0.35,
                wb_temperature: 12.0,
                contrast: 15.0,
                ..NormalizationState::default()
            },
            color: ColorGradingState {
                vibrance: 20.0,
                saturation: 10.0,
                ..ColorGradingState::default()
            },
            masks: MasksState {
                items: vec![LocalMask {
                    id: Uuid::new_v4(),
                    name: "Top gradient".to_string(),
                    enabled: true,
                    invert: false,
                    opacity: 80.0,
                    components: vec![MaskComponent::new(
                        MaskCombineOp::Add,
                        MaskShape::LinearGradient(LinearGradientMask::default()),
                    )],
                    adjustments: LocalAdjustments {
                        exposure_ev: 0.5,
                        saturation: 15.0,
                        ..LocalAdjustments::default()
                    },
                }],
            },
            effects: EffectsState {
                sharpening: SharpeningState {
                    amount: 40.0,
                    ..SharpeningState::default()
                },
                grain: GrainState {
                    amount: 15.0,
                    ..GrainState::default()
                },
                ..EffectsState::default()
            },
            preset: Some(AppliedPreset {
                id: "test:warm".to_string(),
                name: "Warm".to_string(),
                color: ColorGradingState {
                    saturation: 8.0,
                    ..ColorGradingState::default()
                },
                effects: EffectsState::default(),
            }),
        };

        let mut scratch = Vec::new();
        let preview_rgb = render_preview_into(
            &source,
            &mut scratch,
            [1.6, 1.0, 1.3],
            &ColorMatrix::IDENTITY,
            &adjustments,
            Some([1.0, 1.0, 1.0]),
        );
        let (export_rgb, export_size) = render_full_export_srgb(
            source.clone(),
            [1.6, 1.0, 1.3],
            &ColorMatrix::IDENTITY,
            None,
            &adjustments,
            None,
            Some([1.0, 1.0, 1.0]),
        );

        assert_eq!(export_size, [12, 9]);
        assert_eq!(export_rgb.len(), export_size[0] * export_size[1] * 3);
        assert_eq!(export_rgb, preview_rgb);

        // Downscaling cap reduces long edge proportionally; larger cap does not upscale.
        let (resized_rgb, resized_size) = render_full_export_srgb(
            source.clone(),
            [1.6, 1.0, 1.3],
            &ColorMatrix::IDENTITY,
            None,
            &adjustments,
            Some(8),
            Some([1.0, 1.0, 1.0]),
        );
        assert_eq!(resized_size, [8, 6]);
        assert_eq!(resized_rgb.len(), 8 * 6 * 3);

        let (_no_upscale_rgb, no_upscale_size) = render_full_export_srgb(
            source,
            [1.6, 1.0, 1.3],
            &ColorMatrix::IDENTITY,
            None,
            &adjustments,
            Some(100),
            Some([1.0, 1.0, 1.0]),
        );
        assert_eq!(no_upscale_size, [12, 9]);
    }

    #[test]
    fn monochrome_collapses_after_hsl_bw_mix_and_before_split_toning_without_sat_leak() {
        use crate::core::sidecar::{HslBand, HslState, SplitToningState, ToneTint};

        let source = LinearRgbImage::new(2, 1, vec![0.7, 0.1, 0.1, 0.1, 0.1, 0.7]).unwrap();

        // 1. Step 2 remains full linear RGB even when normalization.monochrome == true.
        let mut step2 = source.clone();
        let norm_mono = NormalizationState {
            monochrome: true,
            ..NormalizationState::default()
        };
        apply_normalization_stage(
            &mut step2,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &norm_mono,
            false,
            Some([1.0; 3]),
        );
        assert!(step2.data[0] > step2.data[2] * 3.0);

        // 2. Preset monochrome prevents positive user saturation from leaking color back,
        // while HSL luminance shifts blue pixel brightness before collapse.
        let mut scratch = Vec::new();
        let base_bw = AdjustmentState {
            preset: Some(AppliedPreset {
                id: "test:bw".to_string(),
                name: "B&W".to_string(),
                color: ColorGradingState {
                    monochrome: true,
                    ..ColorGradingState::default()
                },
                effects: EffectsState::default(),
            }),
            color: ColorGradingState {
                saturation: 100.0,
                vibrance: 100.0,
                ..ColorGradingState::default()
            },
            ..AdjustmentState::default()
        };
        let bw_plain = render_preview_into(
            &source,
            &mut scratch,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &base_bw,
            Some([1.0; 3]),
        );
        assert_eq!(bw_plain[0], bw_plain[1]);
        assert_eq!(bw_plain[1], bw_plain[2]);
        assert_eq!(bw_plain[3], bw_plain[4]);
        assert_eq!(bw_plain[4], bw_plain[5]);

        // Darkening Blue luminance in B&W Mix darkens the blue pixel (pixel 1) while staying neutral.
        let mut bw_mix = base_bw.clone();
        bw_mix.color.hsl = HslState {
            blue: HslBand {
                luminance: -80.0,
                ..HslBand::default()
            },
            ..HslState::default()
        };
        let bw_dark_blue = render_preview_into(
            &source,
            &mut scratch,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &bw_mix,
            Some([1.0; 3]),
        );
        assert!(bw_dark_blue[3] < bw_plain[3]);
        assert_eq!(bw_dark_blue[3], bw_dark_blue[4]);

        // 3. Split Toning runs after monochrome collapse, enabling warm sepia toning.
        let mut sepia = base_bw;
        sepia.color.split_toning = SplitToningState {
            midtones: ToneTint {
                hue: 38.0,
                saturation: 60.0,
            },
            ..SplitToningState::default()
        };
        let sepia_rgb = render_preview_into(
            &source,
            &mut scratch,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            &sepia,
            Some([1.0; 3]),
        );
        assert!(sepia_rgb[0] > sepia_rgb[2], "expected warm sepia tint after collapse");
    }

    #[test]
    fn encode_srgb_u16_preserves_endpoints_monotonicity_and_shadow_precision() {
        assert_eq!(linear_to_srgb_u16_component(0.0), 0);
        assert_eq!(linear_to_srgb_u16_component(1.0), 65535);
        assert_eq!(linear_to_srgb_u16_component(-0.2), 0);
        assert_eq!(linear_to_srgb_u16_component(2.5), 65535);
        assert_eq!(linear_to_srgb_u16_component(f32::NAN), 0);

        // Continuity across the piecewise boundary.
        let below = linear_to_srgb_u16_component(0.0031308);
        let above = linear_to_srgb_u16_component(0.0031309);
        assert!(above >= below);
        assert!(above - below <= 3);

        // Distinct linear shadow steps that collapse to the same 8-bit code remain distinct in 16-bit.
        let shadow_a = 0.0005f32;
        let shadow_b = 0.0006f32;
        assert_eq!(
            linear_to_srgb_component(shadow_a),
            linear_to_srgb_component(shadow_b)
        );
        assert!(linear_to_srgb_u16_component(shadow_b) > linear_to_srgb_u16_component(shadow_a));

        let ramp = LinearRgbImage::new(
            4,
            1,
            vec![0.0, 0.01, 0.18, 0.18, 0.5, 1.0, -0.1, 0.25, 1.5, 0.0, 0.5, 1.0],
        )
        .unwrap();
        let u16_buf = encode_srgb_u16(&ramp);
        let u8_buf = encode_srgb_preview(&ramp);
        assert_eq!(u16_buf.len(), 12);
        assert_eq!(u16_buf[0], 0);
        assert_eq!(u16_buf[5], 65535);
        // 16-bit quantized to 8-bit agrees within 1 LSB with 8-bit preview encoding.
        for (&v16, &v8) in u16_buf.iter().zip(u8_buf.iter()) {
            let quantized = ((u32::from(v16) * 255 + 32767) / 65535) as u8;
            assert!(quantized.abs_diff(v8) <= 1);
        }
    }

    #[test]
    fn render_full_export_supports_both_8bit_and_16bit_outputs() {
        let source = LinearRgbImage::new(
            8,
            6,
            (0..(8 * 6 * 3))
                .map(|i| (i as f32) / ((8 * 6 * 3) as f32))
                .collect(),
        )
        .unwrap();
        let adjustments = AdjustmentState::default();
        let (p8, s8) = render_full_export(
            source.clone(),
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            None,
            &adjustments,
            Some(4),
            Some([1.0; 3]),
            false,
        );
        let (p16, s16) = render_full_export(
            source,
            [1.0; 3],
            &ColorMatrix::IDENTITY,
            None,
            &adjustments,
            Some(4),
            Some([1.0; 3]),
            true,
        );
        assert_eq!(s8, [4, 3]);
        assert_eq!(s16, [4, 3]);
        match (p8, p16) {
            (ExportPixels::Rgb8(b8), ExportPixels::Rgb16(b16)) => {
                assert_eq!(b8.len(), 4 * 3 * 3);
                assert_eq!(b16.len(), 4 * 3 * 3);
                let q8 = quantize_srgb_u16_to_u8(&b16, 4, 3);
                assert_eq!(q8.len(), b8.len());
                for (&q, &direct) in q8.iter().zip(b8.iter()) {
                    assert!(q.abs_diff(direct) <= 1);
                }
            }
            _ => panic!("unexpected ExportPixels variants"),
        }
    }

    #[test]
    fn quantize_srgb_u16_to_u8_preserves_endpoints_and_monotonicity() {
        let samples = vec![0u16, 128, 257, 32768, 65278, 65535];
        let q = quantize_srgb_u16_to_u8(&samples, 2, 1);
        assert_eq!(q[0], 0);
        assert_eq!(q[5], 255);
        assert!(q.windows(2).all(|w| w[1] >= w[0]));
    }
}

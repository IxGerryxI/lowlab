//! Non-destructive image processing: buffers, color transformations,
//! tonal/color adjustments, downscaling, and preview rendering.
//!
//! Pipeline stages accept abstract spatial mask weights (`MaskView`) from day
//! one so local masking can land later without refactoring pipeline internals
//! (AGENTS.md).

mod blemish;
mod color;
mod crop;
mod curves;
mod detail;
mod downsample;
mod effects;
mod grade;
mod histogram;
mod image;
mod lens;
mod mask;
mod mask_eval;
mod negative;
mod parallel;
mod preview;
mod stack_align;
mod stack_focus;
mod stack_hdr;
mod tone;

pub use blemish::apply_blemish_removal;
pub use color::{
    auto_white_balance_from_linear, classify_wb_sample, effective_green_normalized_multipliers,
    green_normalized_multipliers, is_extreme_wb_cast, rescale_wb_sliders_for_range,
    sample_white_balance_from_linear, wb_sliders_fit_standard, ColorMatrix,
};
pub use crop::{
    apply_crop_and_straighten, clamp_crop_to_rotated_bounds, max_inscribed_crop,
    oriented_dimensions, point_inside_rotated_image, post_crop_to_pre_crop, pre_crop_to_post_crop,
};
pub use curves::{compose_curves, evaluate_curve_at};
pub use downsample::{downscale_linear_to_max_edge, PREVIEW_MAX_LONG_EDGE};
pub use histogram::Histogram;
pub use image::LinearRgbImage;
pub use lens::{
    apply_lens_correction, interpolate_distortion, interpolate_tca, interpolate_vignetting,
    DistortionCalib, DistortionModel, ResolvedLensProfile, TcaCalib, TcaModel, VignettingCalib,
    VignettingModel,
};
pub use negative::{
    analyze_negative_from_linear, apply_negative_inversion, sample_film_base_from_linear,
};
pub use preview::{
    apply_color_grading_into, apply_normalization_into, encode_srgb_preview, encode_srgb_u16,
    quantize_srgb_u16_to_u8, render_full_export_linear, render_full_export_srgb,
    render_post_step2_into, render_post_step3_into, render_preset_thumb_into, render_preview_into,
    ExportPixels, PRESET_THUMB_MAX_EDGE,
};
pub use stack_align::{
    align_focus_sequence, align_hdr_sequence, common_valid_crop_rect, crop_linear_subrect,
    warp_linear_image, AlignTransform,
};
pub use stack_focus::{
    merge_focus_frames, render_depth_map_rgb8, FocusAccumulator, FocusSmoothness,
};
pub use stack_hdr::{
    blend_ghost_mask_overlay, estimate_exposure_ratios, merge_hdr_frames,
    render_stack_preview_srgb, DeghostStrength, HdrAccumulator,
};
pub use tone::{auto_exposure_tone_from_linear, AutoToneResult};

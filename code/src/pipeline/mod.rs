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
mod parallel;
mod preview;
mod tone;

pub use blemish::apply_blemish_removal;
pub use color::{
    green_normalized_multipliers, sample_white_balance_from_linear, ColorMatrix,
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
pub use preview::{
    apply_color_grading_into, apply_normalization_into, render_full_export_srgb,
    render_post_step2_into, render_post_step3_into, render_preset_thumb_into, render_preview_into,
    PRESET_THUMB_MAX_EDGE,
};

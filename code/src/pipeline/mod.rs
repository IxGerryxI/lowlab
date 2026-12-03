//! Non-destructive image processing: buffers, color transformations,
//! tonal/color adjustments, downscaling, and preview rendering.
//!
//! Pipeline stages accept abstract spatial mask weights (`MaskView`) from day
//! one so local masking can land later without refactoring pipeline internals
//! (AGENTS.md).

mod color;
mod detail;
mod downsample;
mod histogram;
mod image;
mod mask;
mod preview;
mod tone;

pub use color::ColorMatrix;
pub use downsample::{downscale_linear_to_max_edge, PREVIEW_MAX_LONG_EDGE};
pub use histogram::Histogram;
pub use image::LinearRgbImage;
pub use preview::render_preview_into;

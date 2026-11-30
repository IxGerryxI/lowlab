//! Non-destructive image processing: buffers, color transformations, and
//! preview rendering. Masking stages will land here in a later phase;
//! pipeline stages are designed to accept abstract mask weight buffers
//! without internal changes (AGENTS.md).

mod image;
mod preview;

pub use image::LinearRgbImage;
pub use preview::{apply_white_balance, encode_srgb_preview, normalize_white_balance_multipliers};

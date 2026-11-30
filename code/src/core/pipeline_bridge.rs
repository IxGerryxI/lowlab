//! Small bridge for the culling dialog's full-resolution preview:
//! white-balance + sRGB encode of a decoded linear buffer.

use crate::core::loader::LoadedRaw;
use crate::pipeline::{
    apply_white_balance, encode_srgb_preview, normalize_white_balance_multipliers,
};

pub fn render_cull_preview(loaded: &LoadedRaw) -> (Vec<u8>, [usize; 2]) {
    let mut owned = crate::pipeline::LinearRgbImage::new(
        loaded.image.width,
        loaded.image.height,
        loaded.image.data.clone(),
    )
    .unwrap_or_else(|| crate::pipeline::LinearRgbImage::new(1, 1, vec![0.0, 0.0, 0.0]).unwrap());
    let multipliers = normalize_white_balance_multipliers(loaded.metadata.camera_wb);
    apply_white_balance(&mut owned, multipliers);
    let rgb8 = encode_srgb_preview(&owned);
    (rgb8, [owned.width, owned.height])
}

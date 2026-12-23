//! Small bridge for the culling dialog's preview: neutral white-balance +
//! camera->working color matrix + sRGB encode of a decoded linear buffer.

use crate::core::loader::LoadedRaw;
use crate::core::sidecar::AdjustmentState;
use crate::pipeline;

pub fn render_cull_preview(loaded: &LoadedRaw) -> (Vec<u8>, [usize; 2]) {
    let mut scratch = Vec::with_capacity(loaded.image.data.len());
    let rgb8 = pipeline::render_preview_into(
        &loaded.image,
        &mut scratch,
        loaded.metadata.camera_wb,
        &loaded.metadata.camera_to_srgb,
        &AdjustmentState::default(),
        (!loaded.metadata.is_hdr_float).then_some(loaded.metadata.sensor_clip),
    );
    (rgb8, [loaded.image.width, loaded.image.height])
}

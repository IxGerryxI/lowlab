//! Linear-space downscaling for interactive preview rendering.
//!
//! Runs in `f32` linear RGB (camera-linear or working-linear) so box/area
//! averaging preserves physical light energy without gamma distortion.

use crate::pipeline::image::LinearRgbImage;
use crate::pipeline::parallel::for_each_row_band_mut;

/// Maximum long-edge dimension for the interactive preview buffer.
/// 2048 px on a 3:2 frame is ~2.8 MP (~33 MB f32), keeping 9-stage slider
/// renders around 10–25 ms in release builds while remaining sharp on screen.
pub const PREVIEW_MAX_LONG_EDGE: usize = 2048;

/// Downscales `source` in linear `f32` RGB so its longest edge does not exceed
/// `max_long_edge`, preserving aspect ratio. Returns a clone unchanged when
/// already within the cap.
pub fn downscale_linear_to_max_edge(
    source: &LinearRgbImage,
    max_long_edge: usize,
) -> LinearRgbImage {
    let max_long_edge = max_long_edge.max(1);
    let long_edge = source.width.max(source.height);
    if long_edge <= max_long_edge {
        return source.clone();
    }

    let (target_width, target_height) = if source.width >= source.height {
        let h = ((source.height as u64 * max_long_edge as u64) / source.width as u64).max(1);
        (max_long_edge, h as usize)
    } else {
        let w = ((source.width as u64 * max_long_edge as u64) / source.height as u64).max(1);
        (w as usize, max_long_edge)
    };

    downscale_area(source, target_width, target_height)
}

/// Deterministic box/area average resample in linear `f32` RGB.
fn downscale_area(
    source: &LinearRgbImage,
    target_width: usize,
    target_height: usize,
) -> LinearRgbImage {
    let src_w = source.width;
    let src_h = source.height;
    let x_scale = src_w as f32 / target_width as f32;
    let y_scale = src_h as f32 / target_height as f32;

    let row_stride = target_width * 3;
    let mut data = vec![0.0f32; target_height * row_stride];
    let src = &source.data;

    for_each_row_band_mut(&mut data, target_height, row_stride, |start_row, band| {
        for (local_y, dst_row) in band.chunks_exact_mut(row_stride).enumerate() {
            let dst_y = start_row + local_y;
            let y0 = dst_y as f32 * y_scale;
            let y1 = (dst_y + 1) as f32 * y_scale;
            let sy_start = (y0.floor() as usize).min(src_h - 1);
            let sy_end = (y1.ceil() as usize).min(src_h);

            for dst_x in 0..target_width {
                let x0 = dst_x as f32 * x_scale;
                let x1 = (dst_x + 1) as f32 * x_scale;
                let sx_start = (x0.floor() as usize).min(src_w - 1);
                let sx_end = (x1.ceil() as usize).min(src_w);

                let mut acc_r = 0.0f32;
                let mut acc_g = 0.0f32;
                let mut acc_b = 0.0f32;
                let mut total_weight = 0.0f32;

                for sy in sy_start..sy_end {
                    let wy = (y1.min((sy + 1) as f32) - y0.max(sy as f32)).max(0.0);
                    if wy == 0.0 {
                        continue;
                    }
                    let row_offset = sy * src_w;
                    for sx in sx_start..sx_end {
                        let wx = (x1.min((sx + 1) as f32) - x0.max(sx as f32)).max(0.0);
                        let weight = wx * wy;
                        if weight == 0.0 {
                            continue;
                        }
                        let idx = (row_offset + sx) * 3;
                        acc_r += src[idx] * weight;
                        acc_g += src[idx + 1] * weight;
                        acc_b += src[idx + 2] * weight;
                        total_weight += weight;
                    }
                }

                let dst_idx = dst_x * 3;
                if total_weight > 0.0 {
                    let inv = 1.0 / total_weight;
                    dst_row[dst_idx] = acc_r * inv;
                    dst_row[dst_idx + 1] = acc_g * inv;
                    dst_row[dst_idx + 2] = acc_b * inv;
                }
            }
        }
    });

    LinearRgbImage {
        width: target_width,
        height: target_height,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_through_when_already_within_cap() {
        let src = LinearRgbImage::new(4, 3, vec![0.25; 4 * 3 * 3]).unwrap();
        let out = downscale_linear_to_max_edge(&src, 10);
        assert_eq!(out.width, 4);
        assert_eq!(out.height, 3);
        assert_eq!(out.data, src.data);
    }

    #[test]
    fn preserves_aspect_ratio_for_landscape_and_portrait() {
        let landscape = LinearRgbImage::new(60, 40, vec![0.5; 60 * 40 * 3]).unwrap();
        let scaled = downscale_linear_to_max_edge(&landscape, 30);
        assert_eq!(scaled.width, 30);
        assert_eq!(scaled.height, 20);

        let portrait = LinearRgbImage::new(40, 60, vec![0.5; 40 * 60 * 3]).unwrap();
        let scaled_p = downscale_linear_to_max_edge(&portrait, 30);
        assert_eq!(scaled_p.width, 20);
        assert_eq!(scaled_p.height, 30);
    }

    #[test]
    fn preserves_uniform_color_and_averages_checkerboard_energy() {
        let mut data = Vec::with_capacity(4 * 4 * 3);
        for y in 0..4 {
            for x in 0..4 {
                let v = if (x + y) % 2 == 0 { 1.0 } else { 0.0 };
                data.extend_from_slice(&[v, 0.3, 0.7]);
            }
        }
        let src = LinearRgbImage::new(4, 4, data).unwrap();
        let out = downscale_linear_to_max_edge(&src, 2);
        assert_eq!(out.width, 2);
        assert_eq!(out.height, 2);
        for pixel in out.data.as_chunks::<3>().0 {
            assert!((pixel[0] - 0.5).abs() < 1e-5);
            assert!((pixel[1] - 0.3).abs() < 1e-5);
            assert!((pixel[2] - 0.7).abs() < 1e-5);
        }
    }
}

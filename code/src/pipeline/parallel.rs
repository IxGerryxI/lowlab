//! Zero-dependency deterministic multi-core row/chunk parallelism
//! (`std::thread::scope`) and cache-resident gamma transfer LUTs (`OnceLock`).
//!
//! Keeps tiny images (unit tests, small thumbnails) inline on the calling
//! thread to avoid spawn overhead while scaling `2048 px` previews and
//! full-resolution exports across all available CPU cores.

use std::sync::OnceLock;

/// Minimum pixel count before spawning scoped worker threads.
const PARALLEL_PIXEL_THRESHOLD: usize = 32_768;

/// LUT resolution for linear <-> perceptual transfer functions (32 KB per table,
/// comfortably fitting inside L1/L2 CPU cache with max error < 2e-4).
const GAMMA_LUT_STEPS: usize = 8192;

#[inline]
pub(crate) fn worker_threads(pixel_count: usize) -> usize {
    if pixel_count < PARALLEL_PIXEL_THRESHOLD {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 16))
        .unwrap_or(1)
}

/// Runs `f(pixel_chunk, mask_chunk)` in parallel across balanced contiguous
/// slices of RGB `f32` triplets (`data.len() == pixels * 3`).
pub(crate) fn for_each_pixel_chunk_mut(
    data: &mut [f32],
    mask: Option<&[f32]>,
    f: impl Fn(&mut [[f32; 3]], Option<&[f32]>) + Sync,
) {
    let pixels = data.as_chunks_mut::<3>().0;
    let total_pixels = pixels.len();
    let threads = worker_threads(total_pixels);
    if threads <= 1 {
        f(pixels, mask);
        return;
    }

    let chunk_pixels = total_pixels.div_ceil(threads).max(1);
    std::thread::scope(|scope| match mask {
        None => {
            for pixel_chunk in pixels.chunks_mut(chunk_pixels) {
                let f_ref = &f;
                scope.spawn(move || f_ref(pixel_chunk, None));
            }
        }
        Some(mask_slice) => {
            for (pixel_chunk, mask_chunk) in pixels
                .chunks_mut(chunk_pixels)
                .zip(mask_slice.chunks(chunk_pixels))
            {
                let f_ref = &f;
                scope.spawn(move || f_ref(pixel_chunk, Some(mask_chunk)));
            }
        }
    });
}

/// Runs `f(start_row, band_slice)` in parallel across horizontal row bands of a
/// mutable buffer (`data.len() == rows * row_stride`).
pub(crate) fn for_each_row_band_mut<T: Send>(
    data: &mut [T],
    rows: usize,
    row_stride: usize,
    f: impl Fn(usize, &mut [T]) + Sync,
) {
    if rows == 0 || row_stride == 0 {
        return;
    }
    let approx_pixels = rows * (row_stride / 3).max(1);
    let threads = worker_threads(approx_pixels).min(rows);
    if threads <= 1 {
        f(0, data);
        return;
    }

    let rows_per_band = rows.div_ceil(threads).max(1);
    let elems_per_band = rows_per_band * row_stride;
    std::thread::scope(|scope| {
        for (band_idx, band) in data.chunks_mut(elems_per_band).enumerate() {
            let start_row = band_idx * rows_per_band;
            let f_ref = &f;
            scope.spawn(move || f_ref(start_row, band));
        }
    });
}

/// Fast IEC 61966-2-1 linear -> sRGB perceptual transfer using an 8192-entry
/// interpolated LUT for `[0.0, 1.0]` with smooth HDR extension above `1.0`.
#[inline]
pub(crate) fn linear_to_srgb_fast(v: f32) -> f32 {
    if !v.is_finite() || v <= 0.0 {
        return 0.0;
    }
    if v >= 1.0 {
        return 1.055 * v.powf(1.0 / 2.4) - 0.055;
    }
    sample_lut(linear_to_srgb_lut(), v)
}

/// Fast IEC 61966-2-1 sRGB perceptual -> linear transfer using an 8192-entry
/// interpolated LUT for `[0.0, 1.0]` with smooth HDR extension above `1.0`.
#[inline]
pub(crate) fn srgb_to_linear_fast(v: f32) -> f32 {
    if !v.is_finite() || v <= 0.0 {
        return 0.0;
    }
    if v >= 1.0 {
        return ((v + 0.055) / 1.055).powf(2.4);
    }
    sample_lut(srgb_to_linear_lut(), v)
}

/// Fast linear -> gamma `1/2.2` transfer for `[0.0, 1.0]` (used by HSL and
/// Split Toning), eliminating per-pixel `powf`.
#[inline]
pub(crate) fn linear_to_gamma22_fast(v: f32) -> f32 {
    if !v.is_finite() || v <= 0.0 {
        return 0.0;
    }
    if v >= 1.0 {
        return v.powf(1.0 / 2.2);
    }
    sample_lut(linear_to_gamma22_lut(), v)
}

/// Fast gamma `2.2` -> linear transfer for `[0.0, 1.0]`.
#[inline]
pub(crate) fn gamma22_to_linear_fast(v: f32) -> f32 {
    if !v.is_finite() || v <= 0.0 {
        return 0.0;
    }
    if v >= 1.0 {
        return v.powf(2.2);
    }
    sample_lut(gamma22_to_linear_lut(), v)
}

#[inline]
fn sample_lut(lut: &[f32; GAMMA_LUT_STEPS + 1], x: f32) -> f32 {
    let scaled = x * GAMMA_LUT_STEPS as f32;
    let idx = (scaled as usize).min(GAMMA_LUT_STEPS - 1);
    let frac = scaled - idx as f32;
    lut[idx] + frac * (lut[idx + 1] - lut[idx])
}

fn linear_to_srgb_lut() -> &'static [f32; GAMMA_LUT_STEPS + 1] {
    static LUT: OnceLock<[f32; GAMMA_LUT_STEPS + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; GAMMA_LUT_STEPS + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let v = i as f32 / GAMMA_LUT_STEPS as f32;
            *slot = if v <= 0.0031308 {
                v * 12.92
            } else {
                1.055 * v.powf(1.0 / 2.4) - 0.055
            };
        }
        table
    })
}

fn srgb_to_linear_lut() -> &'static [f32; GAMMA_LUT_STEPS + 1] {
    static LUT: OnceLock<[f32; GAMMA_LUT_STEPS + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; GAMMA_LUT_STEPS + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let v = i as f32 / GAMMA_LUT_STEPS as f32;
            *slot = if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            };
        }
        table
    })
}

fn linear_to_gamma22_lut() -> &'static [f32; GAMMA_LUT_STEPS + 1] {
    static LUT: OnceLock<[f32; GAMMA_LUT_STEPS + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; GAMMA_LUT_STEPS + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let v = i as f32 / GAMMA_LUT_STEPS as f32;
            *slot = v.powf(1.0 / 2.2);
        }
        table
    })
}

fn gamma22_to_linear_lut() -> &'static [f32; GAMMA_LUT_STEPS + 1] {
    static LUT: OnceLock<[f32; GAMMA_LUT_STEPS + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; GAMMA_LUT_STEPS + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let v = i as f32 / GAMMA_LUT_STEPS as f32;
            *slot = v.powf(2.2);
        }
        table
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamma_luts_match_exact_formulas_and_parallel_chunks_match_serial() {
        for i in 0..=1000 {
            let x = i as f32 / 1000.0;
            let exact_srgb = if x <= 0.0031308 {
                x * 12.92
            } else {
                1.055 * x.powf(1.0 / 2.4) - 0.055
            };
            assert!(
                (linear_to_srgb_fast(x) - exact_srgb).abs() < 2e-4,
                "sRGB LUT mismatch at {x}"
            );
            let roundtrip = srgb_to_linear_fast(linear_to_srgb_fast(x));
            assert!((roundtrip - x).abs() < 3e-4, "sRGB roundtrip mismatch at {x}");

            let exact_g22 = x.powf(1.0 / 2.2);
            assert!(
                (linear_to_gamma22_fast(x) - exact_g22).abs() < 3e-4,
                "gamma22 LUT mismatch at {x}"
            );
            let g22_rt = gamma22_to_linear_fast(linear_to_gamma22_fast(x));
            assert!((g22_rt - x).abs() < 3e-4, "gamma22 roundtrip mismatch at {x}");
        }

        // Parallel chunking over an odd-dimension > threshold buffer matches serial bit-for-bit.
        let rows = 211;
        let cols = 197;
        let mut parallel_buf: Vec<f32> = (0..(rows * cols * 3))
            .map(|i| (i % 97) as f32 * 0.01)
            .collect();
        let mut serial_buf = parallel_buf.clone();

        for_each_pixel_chunk_mut(&mut parallel_buf, None, |pixels, _| {
            for p in pixels {
                p[0] *= 1.25;
                p[1] *= 0.75;
                p[2] += 0.1;
            }
        });
        for p in serial_buf.as_chunks_mut::<3>().0 {
            p[0] *= 1.25;
            p[1] *= 0.75;
            p[2] += 0.1;
        }
        assert_eq!(parallel_buf, serial_buf);

        // Parallel row bands match serial bit-for-bit.
        let mut row_par = vec![0u32; rows * cols];
        for_each_row_band_mut(&mut row_par, rows, cols, |start_row, band| {
            for (local_y, row) in band.chunks_exact_mut(cols).enumerate() {
                let y = start_row + local_y;
                for (x, slot) in row.iter_mut().enumerate() {
                    *slot = (y * 1000 + x) as u32;
                }
            }
        });
        for y in 0..rows {
            for x in 0..cols {
                assert_eq!(row_par[y * cols + x], (y * 1000 + x) as u32);
            }
        }
    }
}

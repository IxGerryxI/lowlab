//! Worker-computed 256-bin sRGB + Luminance histogram.
//!
//! Computed strictly off the UI thread from final 8-bit sRGB preview bytes so
//! `egui` only renders precomputed counts (AGENTS.md).

/// 256-bin sRGB channel and Rec.709 luminance counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Histogram {
    pub r: [u32; 256],
    pub g: [u32; 256],
    pub b: [u32; 256],
    pub luma: [u32; 256],
    /// Vertical display normalization peak across interior bins (`1..=254`),
    /// falling back to all bins (`0..=255`) when an image is purely clipped
    /// black/white. Ignoring bin 0 and bin 255 prevents clipped skies or dark
    /// borders from flattening midtone detail in the plot.
    pub display_peak: u32,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            r: [0; 256],
            g: [0; 256],
            b: [0; 256],
            luma: [0; 256],
            display_peak: 0,
        }
    }
}

impl Histogram {
    /// Builds a histogram from packed 8-bit sRGB bytes (`width * height * 3`).
    pub fn from_srgb_rgb8(rgb8: &[u8]) -> Self {
        let mut r = [0u32; 256];
        let mut g = [0u32; 256];
        let mut b = [0u32; 256];
        let mut luma = [0u32; 256];

        for &[rv, gv, bv] in rgb8.as_chunks::<3>().0 {
            r[usize::from(rv)] += 1;
            g[usize::from(gv)] += 1;
            b[usize::from(bv)] += 1;
            // Integer Rec.709 luma approximation: (54*R + 183*G + 19*B + 128) >> 8.
            let y = ((54u32 * u32::from(rv)
                + 183u32 * u32::from(gv)
                + 19u32 * u32::from(bv)
                + 128)
                >> 8) as usize;
            luma[y.min(255)] += 1;
        }

        let interior_peak = (1..255)
            .map(|i| r[i].max(g[i]).max(b[i]).max(luma[i]))
            .max()
            .unwrap_or(0);
        let display_peak = if interior_peak > 0 {
            interior_peak
        } else {
            [0usize, 255]
                .into_iter()
                .map(|i| r[i].max(g[i]).max(b[i]).max(luma[i]))
                .max()
                .unwrap_or(0)
        };

        Self {
            r,
            g,
            b,
            luma,
            display_peak,
        }
    }

    pub fn has_shadow_clip(&self) -> bool {
        self.r[0] > 0 || self.g[0] > 0 || self.b[0] > 0
    }

    pub fn has_highlight_clip(&self) -> bool {
        self.r[255] > 0 || self.g[255] > 0 || self.b[255] > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_rgb_and_luma_bins_accurately() {
        let pixels = [
            0u8, 0, 0, // pure black
            255, 255, 255, // pure white
            100, 150, 200, // midtone
            100, 150, 200, // duplicate midtone
        ];
        let hist = Histogram::from_srgb_rgb8(&pixels);
        assert_eq!(hist.r[0], 1);
        assert_eq!(hist.r[100], 2);
        assert_eq!(hist.g[150], 2);
        assert_eq!(hist.b[200], 2);
        assert_eq!(hist.r[255], 1);
        assert!(hist.has_shadow_clip());
        assert!(hist.has_highlight_clip());
        // Interior peak ignores clipped endpoints and equals 2.
        assert_eq!(hist.display_peak, 2);
    }

    #[test]
    fn interior_peak_ignores_large_clipped_spikes_and_falls_back_on_pure_endpoints() {
        let mut pixels = vec![255u8; 300]; // 100 pure-white pixels
        pixels.extend_from_slice(&[128, 128, 128, 128, 128, 128]); // 2 mid-gray pixels
        let hist = Histogram::from_srgb_rgb8(&pixels);
        assert_eq!(hist.display_peak, 2);

        let only_black = [0u8; 12];
        let black_hist = Histogram::from_srgb_rgb8(&only_black);
        assert_eq!(black_hist.display_peak, 4);
        assert!(black_hist.has_shadow_clip());
        assert!(!black_hist.has_highlight_clip());

        let empty = Histogram::from_srgb_rgb8(&[]);
        assert_eq!(empty.display_peak, 0);
    }
}

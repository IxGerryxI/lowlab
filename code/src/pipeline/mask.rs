//! Abstract mask weight view for mask-ready pipeline stages (AGENTS.md).
//!
//! Pipeline operations consume grayscale `f32` spatial weights in `[0.0, 1.0]`
//! without knowing how the mask was generated (brush, gradient, luminance, etc.).

/// Validated spatial weight map aligned to an image's dimensions.
#[derive(Clone, Copy, Debug)]
pub struct MaskView<'a> {
    width: usize,
    height: usize,
    weights: &'a [f32],
}

impl<'a> MaskView<'a> {
    /// Constructs a mask view, rejecting inconsistent dimensions instead of
    /// panicking inside pipeline stages. Retained and unit-tested ahead of
    /// the local-masking UI phase.
    #[allow(dead_code)]
    pub fn new(width: usize, height: usize, weights: &'a [f32]) -> Option<Self> {
        if width == 0 || height == 0 || weights.len() != width.checked_mul(height)? {
            return None;
        }
        Some(Self {
            width,
            height,
            weights,
        })
    }

    pub fn matches_dimensions(&self, width: usize, height: usize) -> bool {
        self.width == width && self.height == height
    }

    pub fn weights(&self) -> &'a [f32] {
        self.weights
    }
}

/// Linearly interpolates between `original` and `modified` using a mask weight
/// clamped to `[0.0, 1.0]`. Non-finite weights fall back to `0.0` (unmodified).
#[inline]
pub fn blend_rgb(original: [f32; 3], modified: [f32; 3], weight: f32) -> [f32; 3] {
    let w = if weight.is_finite() {
        weight.clamp(0.0, 1.0)
    } else {
        0.0
    };
    [
        original[0] + w * (modified[0] - original[0]),
        original[1] + w * (modified[1] - original[1]),
        original[2] + w * (modified[2] - original[2]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_mask_dimensions() {
        let weights = [0.0, 0.5, 1.0, 0.25];
        assert!(MaskView::new(2, 2, &weights).is_some());
        assert!(MaskView::new(2, 3, &weights).is_none());
        assert!(MaskView::new(0, 2, &[]).is_none());
    }

    #[test]
    fn blends_rgb_linearly_and_clamps_weights() {
        let orig = [0.2, 0.4, 0.6];
        let next = [0.8, 0.0, 1.0];
        assert_eq!(blend_rgb(orig, next, 0.0), orig);
        assert_eq!(blend_rgb(orig, next, 1.0), next);
        assert_eq!(blend_rgb(orig, next, -2.0), orig);
        assert_eq!(blend_rgb(orig, next, 3.0), next);
        assert_eq!(blend_rgb(orig, next, f32::NAN), orig);

        let mid = blend_rgb(orig, next, 0.5);
        assert!((mid[0] - 0.5).abs() < 1e-6);
        assert!((mid[1] - 0.2).abs() < 1e-6);
        assert!((mid[2] - 0.8).abs() < 1e-6);
    }
}

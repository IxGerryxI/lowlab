//! Working image buffers.

/// Interleaved f32 RGB image buffer.
///
/// Color-space ownership is documented at every pipeline boundary
/// (AGENTS.md "Color Space Handling"). After RAW loading this buffer holds
/// camera-linear RGB: demosaiced, linear gamma, no white balance, no camera
/// matrix applied — see `crate::core::loader` for the LibRaw integration
/// point.
#[derive(Clone, Debug)]
pub struct LinearRgbImage {
    pub width: usize,
    pub height: usize,
    /// Interleaved RGB triplets: `data[p * 3 .. p * 3 + 3]` is pixel `p`
    /// (row-major). Length is always `width * height * 3`.
    pub data: Vec<f32>,
}

impl LinearRgbImage {
    /// Constructs a buffer, rejecting inconsistent dimensions instead of
    /// panicking later inside the pipeline.
    pub fn new(width: usize, height: usize, data: Vec<f32>) -> Option<Self> {
        if width == 0 || height == 0 || data.len() != width * height * 3 {
            return None;
        }
        Some(Self {
            width,
            height,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_consistent_dimensions() {
        let image = LinearRgbImage::new(2, 1, vec![0.0; 6]);
        assert!(image.is_some());
    }

    #[test]
    fn rejects_inconsistent_dimensions() {
        assert!(LinearRgbImage::new(2, 1, vec![0.0; 5]).is_none());
        assert!(LinearRgbImage::new(0, 1, vec![]).is_none());
    }
}

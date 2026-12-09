use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::{ImageEncoder, codecs::png::PngEncoder};
use std::io::Cursor;

/// Raw frame buffer holding pixel data.
#[derive(Debug, Clone)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    /// RGBA pixel data, length = width * height * 4
    pub data: Vec<u8>,
}

impl FrameBuffer {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            data: vec![0u8; (width * height * 4) as usize],
        }
    }

    /// Generate a mock frame with a gradient pattern for testing.
    /// Creates a simple blue-to-purple gradient with a green rectangle in the center.
    pub fn generate_mock_frame(width: u32, height: u32) -> Self {
        let mut fb = Self::new(width, height);

        for y in 0..height {
            for x in 0..width {
                let idx = ((y * width + x) * 4) as usize;

                // Blue-to-purple gradient background
                let r = ((x as f32 / width as f32) * 100.0) as u8;
                let g = 30;
                let b = ((y as f32 / height as f32) * 200.0 + 55.0) as u8;
                let a = 255u8;

                // Draw a green rectangle in the center
                let cx = width / 2;
                let cy = height / 2;
                let rect_w = width / 4;
                let rect_h = height / 4;

                if x >= cx - rect_w / 2
                    && x <= cx + rect_w / 2
                    && y >= cy - rect_h / 2
                    && y <= cy + rect_h / 2
                {
                    fb.data[idx] = 40;
                    fb.data[idx + 1] = 200;
                    fb.data[idx + 2] = 80;
                    fb.data[idx + 3] = 255;
                } else {
                    fb.data[idx] = r;
                    fb.data[idx + 1] = g;
                    fb.data[idx + 2] = b;
                    fb.data[idx + 3] = a;
                }
            }
        }

        fb
    }

    /// Encode the frame buffer as a base64-encoded PNG image.
    pub fn to_base64_png(&self) -> String {
        let mut png_bytes: Vec<u8> = Vec::new();
        {
            let cursor = Cursor::new(&mut png_bytes);
            let encoder = PngEncoder::new(cursor);
            encoder
                .write_image(
                    &self.data,
                    self.width,
                    self.height,
                    image::ExtendedColorType::Rgba8,
                )
                .expect("Failed to encode PNG");
        }
        BASE64.encode(&png_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_mock_frame() {
        let fb = FrameBuffer::generate_mock_frame(10, 10);
        assert_eq!(fb.width, 10);
        assert_eq!(fb.height, 10);
        assert_eq!(fb.data.len(), 10 * 10 * 4);
    }

    #[test]
    fn test_png_encoding() {
        let fb = FrameBuffer::generate_mock_frame(10, 10);
        let b64 = fb.to_base64_png();
        // Verify it's valid base64 by decoding
        let decoded = BASE64.decode(&b64).expect("Invalid base64");
        // PNG files start with the 8-byte PNG signature
        assert_eq!(&decoded[0..4], &[0x89, 0x50, 0x4E, 0x47]);
    }

    #[test]
    fn test_png_base64_roundtrip() {
        let fb = FrameBuffer::generate_mock_frame(64, 48);
        let b64 = fb.to_base64_png();
        let decoded = BASE64.decode(&b64).expect("Invalid base64");
        // Verify PNG signature (first 8 bytes)
        assert_eq!(
            &decoded[0..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );
        // PNG should be smaller than raw RGBA data for non-trivial images
        assert!(
            decoded.len() < fb.data.len(),
            "PNG should compress the data"
        );
    }
}

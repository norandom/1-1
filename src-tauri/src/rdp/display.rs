use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::{ImageEncoder, codecs::png::PngEncoder};
use std::fmt;
use std::io::Cursor;
use std::num::NonZeroU16;

pub(crate) const MAX_DESKTOP_AXIS: u16 = 8192;

/// A desktop width and height that are non-zero and at most `MAX_DESKTOP_AXIS`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct DesktopSize {
    width: NonZeroU16,
    height: NonZeroU16,
}

/// Error returned when a server-announced desktop size is outside `1..=MAX_DESKTOP_AXIS`.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "consumed by task 4.1"))]
pub(crate) struct OversizedDesktop {
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl fmt::Display for OversizedDesktop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "The host announced a desktop of {} x {} pixels; 1-1 supports up to {} x {}.",
            self.width, self.height, MAX_DESKTOP_AXIS, MAX_DESKTOP_AXIS
        )
    }
}

impl std::error::Error for OversizedDesktop {}

impl DesktopSize {
    /// A size the server announced. Refused outside the bound.
    #[cfg_attr(not(test), expect(dead_code, reason = "consumed by task 4.1"))]
    pub(crate) fn announced(width: u16, height: u16) -> Result<Self, OversizedDesktop> {
        let (Some(w), Some(h)) = (NonZeroU16::new(width), NonZeroU16::new(height)) else {
            return Err(OversizedDesktop {
                width: u32::from(width),
                height: u32::from(height),
            });
        };
        if w.get() > MAX_DESKTOP_AXIS || h.get() > MAX_DESKTOP_AXIS {
            return Err(OversizedDesktop {
                width: u32::from(width),
                height: u32::from(height),
            });
        }
        Ok(Self {
            width: w,
            height: h,
        })
    }

    /// A size the client chose itself: saturated into the bound.
    pub(crate) fn requested(width: u32, height: u32) -> Self {
        let clamped_w =
            u16::try_from(width.clamp(1, u32::from(MAX_DESKTOP_AXIS))).unwrap_or(MAX_DESKTOP_AXIS);
        let clamped_h =
            u16::try_from(height.clamp(1, u32::from(MAX_DESKTOP_AXIS))).unwrap_or(MAX_DESKTOP_AXIS);
        Self {
            width: NonZeroU16::new(clamped_w).unwrap_or(NonZeroU16::MIN),
            height: NonZeroU16::new(clamped_h).unwrap_or(NonZeroU16::MIN),
        }
    }

    pub(crate) fn width(self) -> u16 {
        self.width.get()
    }

    pub(crate) fn height(self) -> u16 {
        self.height.get()
    }

    /// Bytes of an RGBA picture; at most 2^28, so it cannot overflow.
    pub(crate) fn rgba_len(self) -> usize {
        usize::from(self.width.get()) * usize::from(self.height.get()) * 4
    }
}

/// Raw frame buffer holding pixel data.
#[derive(Debug, Clone)]
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    /// RGBA pixel data, length = width * height * 4
    pub data: Vec<u8>,
}

impl FrameBuffer {
    pub(crate) fn new(size: DesktopSize) -> Self {
        Self {
            width: u32::from(size.width()),
            height: u32::from(size.height()),
            data: vec![0u8; size.rgba_len()],
        }
    }

    /// Generate a mock frame with a gradient pattern for testing.
    /// Creates a simple blue-to-purple gradient with a green rectangle in the center.
    pub(crate) fn generate_mock_frame(size: DesktopSize) -> Self {
        let mut fb = Self::new(size);
        let width = u32::from(size.width());
        let height = u32::from(size.height());
        let width_usize = usize::from(size.width());

        let cx = width / 2;
        let cy = height / 2;
        let rect_w = width / 4;
        let rect_h = height / 4;
        let rect_x_start = cx - rect_w / 2;
        let rect_x_end = cx + rect_w / 2;
        let rect_y_start = cy - rect_h / 2;
        let rect_y_end = cy + rect_h / 2;

        let r_by_x: Vec<u8> = (0..width)
            .map(|x| ((x as f32 / width as f32) * 100.0) as u8)
            .collect();

        for (y, row) in (0..height).zip(fb.data.chunks_exact_mut(width_usize * 4)) {
            let b = ((y as f32 / height as f32) * 200.0 + 55.0) as u8;
            let in_rect_y = y >= rect_y_start && y <= rect_y_end;

            let (pixels, _) = row.as_chunks_mut::<4>();
            for ((x, &r), pixel) in (0..width).zip(&r_by_x).zip(pixels) {
                if in_rect_y && x >= rect_x_start && x <= rect_x_end {
                    *pixel = [40, 200, 80, 255];
                } else {
                    *pixel = [r, 30, b, 255];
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
    fn desktop_size_announced_accepts_bound() {
        let size = DesktopSize::announced(8192, 8192).expect("8192x8192 is within bound");
        assert_eq!(size.width(), 8192);
        assert_eq!(size.height(), 8192);
        assert_eq!(size.rgba_len(), 8192 * 8192 * 4);
    }

    #[test]
    fn desktop_size_announced_refuses_out_of_bounds_and_zero() {
        let cases = [
            (8193, 100),
            (100, 8193),
            (u16::MAX, u16::MAX),
            (0, 100),
            (100, 0),
            (0, 0),
        ];

        for (w, h) in cases {
            let err =
                DesktopSize::announced(w, h).expect_err("size outside 1..=8192 should be refused");
            assert_eq!(
                err,
                OversizedDesktop {
                    width: u32::from(w),
                    height: u32::from(h),
                }
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "The host announced a desktop of {w} x {h} pixels; 1-1 supports up to 8192 x 8192."
                )
            );
        }
    }

    #[test]
    fn desktop_size_requested_saturates_to_bounds() {
        let max = DesktopSize::requested(u32::MAX, u32::MAX);
        assert_eq!(max.width(), 8192);
        assert_eq!(max.height(), 8192);
        assert_eq!(max.rgba_len(), 8192 * 8192 * 4);

        let min = DesktopSize::requested(0, 0);
        assert_eq!(min.width(), 1);
        assert_eq!(min.height(), 1);
        assert_eq!(min.rgba_len(), 4);

        let normal = DesktopSize::requested(1920, 1080);
        assert_eq!(normal.width(), 1920);
        assert_eq!(normal.height(), 1080);
    }

    #[test]
    fn mock_frame_at_u32_max_builds_at_bound() {
        let fb = FrameBuffer::generate_mock_frame(DesktopSize::requested(u32::MAX, u32::MAX));
        assert_eq!(fb.width, 8192);
        assert_eq!(fb.height, 8192);
        assert_eq!(fb.data.len(), 8192 * 8192 * 4);
    }

    #[test]
    fn test_generate_mock_frame() {
        let fb = FrameBuffer::generate_mock_frame(DesktopSize::requested(10, 10));
        assert_eq!(fb.width, 10);
        assert_eq!(fb.height, 10);
        assert_eq!(fb.data.len(), 10 * 10 * 4);
    }

    #[test]
    fn test_png_encoding() {
        let fb = FrameBuffer::generate_mock_frame(DesktopSize::requested(10, 10));
        let b64 = fb.to_base64_png();
        // Verify it's valid base64 by decoding
        let decoded = BASE64.decode(&b64).expect("Invalid base64");
        // PNG files start with the 8-byte PNG signature
        assert_eq!(&decoded[0..4], &[0x89, 0x50, 0x4E, 0x47]);
    }

    #[test]
    fn test_png_base64_roundtrip() {
        let fb = FrameBuffer::generate_mock_frame(DesktopSize::requested(64, 48));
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

//! The contract between H.264 decoders and the layer (spec rdp-h264-zero-copy,
//! design "Picture contract"): what a decoder yields, what it is for, where it
//! goes, and how the pictures of a session reach the screen.
//!
//! Surface coordinates, output coordinates and picture sizes are separate
//! types with no conversions between them, so they cannot be mixed.

use std::fmt;
use std::sync::Arc;

use ironrdp_egfx::avc444::Avc444Layout;
use serde::{Deserialize, Serialize};

use super::yuv::YuvFrame;

/// A decoded H.264 picture, 4:2:0. Immutable once made; shared by the
/// operations that draw it.
#[derive(Debug)]
pub enum Picture {
    /// Planes in main memory (software decoder, hardware decoder with
    /// read-back).
    Planes(YuvFrame),
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the graphics tap hands pictures to the layer")
)]
impl Picture {
    /// The picture's size in pixels, which can exceed the rectangles it is
    /// drawn into (decoders work in whole 16x16 macroblocks).
    pub fn size(&self) -> PictureSize {
        match self {
            Self::Planes(frame) => PictureSize {
                width: frame.width,
                height: frame.height,
            },
        }
    }
}

/// What an H.264 picture is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(dead_code, reason = "the graphics tap names each picture's view")]
pub enum View {
    /// The one picture of an AVC420 update.
    Avc420,
    /// The main view of an AVC444 update: luma and subsampled chroma.
    Avc444Main,
    /// The auxiliary view of an AVC444 update: the chroma the main view
    /// leaves out. Upstream's layout, so the GPU pass mirrors upstream's
    /// `Yuv444Frame::apply_auxiliary_view` without a mapping.
    Avc444Auxiliary(Avc444Layout),
}

/// One picture for some rectangles of the session's output.
#[derive(Debug, Clone)]
#[expect(dead_code, reason = "the graphics tap sends picture operations")]
pub struct PictureOp {
    pub picture: Arc<Picture>,
    pub view: View,
    /// Where the picture's surface sits in the output.
    pub surface_origin: OutputPoint,
    /// The update's region rectangles, in surface coordinates.
    pub rects: Vec<SurfaceRect>,
}

/// A rectangle in a surface's coordinates, right and bottom exclusive, as
/// MS-RDPEGFX sends them (`RDPGFX_RECT16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceRect {
    left: u16,
    top: u16,
    right: u16,
    bottom: u16,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the graphics tap takes the update's rectangles")
)]
impl SurfaceRect {
    /// The rectangle from `left`, `top` up to `right`, `bottom`; `None` when
    /// it is inverted. A rectangle without area is valid and empty.
    pub fn new(left: u16, top: u16, right: u16, bottom: u16) -> Option<Self> {
        (left <= right && top <= bottom).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    pub fn left(self) -> u16 {
        self.left
    }

    pub fn top(self) -> u16 {
        self.top
    }

    /// The first column right of the rectangle.
    pub fn right(self) -> u16 {
        self.right
    }

    /// The first row below the rectangle.
    pub fn bottom(self) -> u16 {
        self.bottom
    }

    pub fn width(self) -> u16 {
        self.right - self.left
    }

    pub fn height(self) -> u16 {
        self.bottom - self.top
    }

    /// Whether the rectangle covers no pixel.
    pub fn is_empty(self) -> bool {
        self.width() == 0 || self.height() == 0
    }

    /// The pixels both rectangles cover; `None` when they share none.
    pub fn intersection(self, other: Self) -> Option<Self> {
        Self::new(
            self.left.max(other.left),
            self.top.max(other.top),
            self.right.min(other.right),
            self.bottom.min(other.bottom),
        )
        .filter(|common| !common.is_empty())
    }
}

/// A point in the session's output (the desktop the host draws).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputPoint {
    pub x: u32,
    pub y: u32,
}

/// A rectangle in the session's output, right and bottom exclusive: the
/// space of the frame store's damage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the render thread clips damage to it (task 3.4)")
)]
pub struct OutputRect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the render thread clips damage to it (task 3.4)")
)]
impl OutputRect {
    /// The rectangle from `left`, `top` up to `right`, `bottom`; `None` when
    /// it is inverted. A rectangle without area is valid and empty.
    pub fn new(left: u32, top: u32, right: u32, bottom: u32) -> Option<Self> {
        (left <= right && top <= bottom).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    pub fn left(self) -> u32 {
        self.left
    }

    pub fn top(self) -> u32 {
        self.top
    }

    /// The first column right of the rectangle.
    pub fn right(self) -> u32 {
        self.right
    }

    /// The first row below the rectangle.
    pub fn bottom(self) -> u32 {
        self.bottom
    }

    pub fn width(self) -> u32 {
        self.right - self.left
    }

    pub fn height(self) -> u32 {
        self.bottom - self.top
    }

    /// Whether the rectangle covers no pixel.
    pub fn is_empty(self) -> bool {
        self.width() == 0 || self.height() == 0
    }
}

/// A picture's size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the layer sizes its textures from pictures")
)]
pub struct PictureSize {
    pub width: u32,
    pub height: u32,
}

/// How the H.264 pictures of a session reach the screen, best first
/// (requirement 4.1). On the wire the variant name in camelCase:
/// `noCopy`, `gpuConversion`, `cpuConversion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PicturePath {
    /// Step 2: the hardware decoder's picture is shown without a copy to
    /// main memory.
    NoCopy,
    /// Step 1: the decoded planes are converted to RGBA on the GPU.
    GpuConversion,
    /// Today's path: the upstream client converts on the CPU.
    CpuConversion,
}

impl fmt::Display for PicturePath {
    /// The names of requirement 6.1.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoCopy => "no copy",
            Self::GpuConversion => "conversion on the GPU",
            Self::CpuConversion => "conversion on the CPU",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compiles only while `$to` has no `From<$from>` (and so no `Into` from
    /// it): with such an impl both blanket impls below apply and the call is
    /// ambiguous. The technique of `static_assertions::assert_not_impl_any`;
    /// checked whenever the tests compile (`cargo nextest run`, `cargo
    /// clippy --all-targets`).
    macro_rules! assert_no_conversion {
        ($from:ty => $to:ty) => {
            const _: fn() = || {
                trait AmbiguousIfConverts<Marker> {
                    fn check() {}
                }
                impl<T: ?Sized> AmbiguousIfConverts<()> for T {}
                impl<T: From<$from>> AmbiguousIfConverts<u8> for T {}
                <$to as AmbiguousIfConverts<_>>::check();
            };
        };
    }

    // Surface and output coordinates and picture sizes never mix
    // (design "Picture contract").
    assert_no_conversion!(SurfaceRect => OutputPoint);
    assert_no_conversion!(SurfaceRect => PictureSize);
    assert_no_conversion!(OutputPoint => SurfaceRect);
    assert_no_conversion!(OutputPoint => PictureSize);
    assert_no_conversion!(PictureSize => SurfaceRect);
    assert_no_conversion!(PictureSize => OutputPoint);
    assert_no_conversion!(SurfaceRect => OutputRect);
    assert_no_conversion!(OutputRect => SurfaceRect);
    assert_no_conversion!(OutputPoint => OutputRect);
    assert_no_conversion!(PictureSize => OutputRect);

    #[test]
    fn an_output_rect_keeps_its_edges_and_knows_its_size() {
        let rect = OutputRect::new(3, 4, 70_000, 6).expect("a valid rectangle");
        assert_eq!(
            (rect.left(), rect.top(), rect.right(), rect.bottom()),
            (3, 4, 70_000, 6)
        );
        assert_eq!((rect.width(), rect.height()), (69_997, 2));
        assert!(!rect.is_empty());
    }

    #[test]
    fn an_output_rect_without_area_is_empty_and_an_inverted_one_is_refused() {
        for (left, top, right, bottom) in [(5, 5, 5, 9), (5, 5, 9, 5), (0, 0, 0, 0)] {
            let rect = OutputRect::new(left, top, right, bottom).expect("a valid rectangle");
            assert!(rect.is_empty(), "{rect:?}");
        }
        assert_eq!(OutputRect::new(6, 0, 5, 1), None);
        assert_eq!(OutputRect::new(0, 6, 1, 5), None);
    }

    #[test]
    fn a_surface_rect_keeps_its_edges_and_knows_its_size() {
        let rect = SurfaceRect::new(3, 4, 10, 6).expect("a valid rectangle");
        assert_eq!(
            (rect.left(), rect.top(), rect.right(), rect.bottom()),
            (3, 4, 10, 6)
        );
        assert_eq!((rect.width(), rect.height()), (7, 2));
        assert!(!rect.is_empty());
    }

    #[test]
    fn a_surface_rect_without_area_is_empty() {
        for (left, top, right, bottom) in [(5, 5, 5, 9), (5, 5, 9, 5), (0, 0, 0, 0)] {
            let rect = SurfaceRect::new(left, top, right, bottom).expect("a valid rectangle");
            assert!(rect.is_empty(), "{rect:?}");
        }
    }

    #[test]
    fn two_surface_rects_intersect_in_their_common_pixels() {
        let a = SurfaceRect::new(0, 0, 6, 6).expect("a valid rectangle");
        let b = SurfaceRect::new(4, 2, 9, 5).expect("a valid rectangle");
        assert_eq!(a.intersection(b), SurfaceRect::new(4, 2, 6, 5));
        assert_eq!(b.intersection(a), SurfaceRect::new(4, 2, 6, 5));
    }

    #[test]
    fn surface_rects_that_only_touch_or_miss_share_nothing() {
        let a = SurfaceRect::new(0, 0, 4, 4).expect("a valid rectangle");
        let touching = SurfaceRect::new(4, 0, 8, 4).expect("a valid rectangle");
        let apart = SurfaceRect::new(10, 10, 12, 12).expect("a valid rectangle");
        let empty = SurfaceRect::new(2, 2, 2, 3).expect("a valid rectangle");
        assert_eq!(a.intersection(touching), None);
        assert_eq!(a.intersection(apart), None);
        assert_eq!(a.intersection(empty), None);
    }

    #[test]
    fn an_inverted_surface_rect_is_refused() {
        assert_eq!(SurfaceRect::new(6, 0, 5, 1), None);
        assert_eq!(SurfaceRect::new(0, 6, 1, 5), None);
    }

    #[test]
    fn each_path_has_the_name_the_details_show() {
        assert_eq!(PicturePath::NoCopy.to_string(), "no copy");
        assert_eq!(
            PicturePath::GpuConversion.to_string(),
            "conversion on the GPU"
        );
        assert_eq!(
            PicturePath::CpuConversion.to_string(),
            "conversion on the CPU"
        );
    }
}

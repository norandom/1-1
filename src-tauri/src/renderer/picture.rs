//! The contract between H.264 decoders and the layer (spec rdp-h264-zero-copy,
//! design "Picture contract"): what a decoder yields, what it is for, where it
//! goes, and how the pictures of a session reach the screen.
//!
//! Surface coordinates, output coordinates and picture sizes are separate
//! types with no conversions between them, so they cannot be mixed.

use std::fmt;
use std::sync::Arc;

use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use serde::{Deserialize, Serialize};

use super::yuv::{YuvFrame, YuvMatrix};

/// A decoded H.264 picture, 4:2:0. Immutable once made; shared by the
/// operations that draw it.
#[derive(Debug)]
pub enum Picture {
    /// Planes in main memory (software decoder, hardware decoder with
    /// read-back).
    Planes(YuvFrame),
    /// A hardware decoder's picture on the GPU (step 2). The render thread
    /// imports it, or converts its download when it cannot; it goes back to
    /// its decoder when the last operation that holds it is dropped: at the
    /// end of the render thread's pass that drew it from its download, or,
    /// imported, once the GPU has done the submit that read it (task 8.3).
    #[cfg_attr(
        all(not(test), all(target_os = "linux", not(feature = "vaapi"))),
        expect(
            dead_code,
            reason = "the Windows (task 8.2), macOS (task 9.2) and VA-API (task 10.1) \
                      decoders yield surfaces; without the `vaapi` feature none does"
        )
    )]
    Surface(Box<dyn DecoderSurface>),
}

impl Picture {
    /// The picture's size in pixels, which can exceed the rectangles it is
    /// drawn into (decoders work in whole 16x16 macroblocks). A surface
    /// gives its visible size: its texture may be larger.
    pub fn size(&self) -> PictureSize {
        match self {
            Self::Planes(frame) => PictureSize {
                width: frame.width,
                height: frame.height,
            },
            Self::Surface(surface) => surface.visible_size(),
        }
    }
}

/// A picture a hardware decoder keeps on the GPU (spec rdp-h264-zero-copy,
/// step 2): the layer imports it as two plane views
/// (`renderer::import::import`) or, when it cannot, converts its download.
/// Dropping it gives it back to its decoder.
///
/// `Sync` as well as `Send`: a picture is shared (`Arc<Picture>`) between the
/// session's thread and the render thread.
pub trait DecoderSurface: Send + Sync + fmt::Debug {
    /// The handle the layer imports it by. Every hardware decoder gives one;
    /// `None` exists for stand-in surfaces in tests, whose import then fails
    /// with `ImportError::NoHandle` and whose download is drawn.
    fn handle(&self) -> Option<&SurfaceHandle>;

    /// The pixels that are shown; the surface's texture may be larger.
    fn visible_size(&self) -> PictureSize;

    /// How the picture's YUV becomes RGB.
    fn matrix(&self) -> YuvMatrix;

    /// The picture copied to main memory, for a layer that cannot import it
    /// (requirement 3.5) and for the graphics tap's CPU mode.
    ///
    /// The contract callers rely on: planes of exactly [`Self::visible_size`]
    /// (`YuvFrame::visible`) in [`Self::matrix`], whose strides and lengths
    /// hold every visible row. Callers go through [`checked_download`],
    /// which counts a download of another size or matrix as failed.
    ///
    /// # Errors
    ///
    /// The decoder could not copy the picture (its device was lost, for
    /// example).
    fn download(&self) -> Result<YuvFrame, PictureError>;
}

/// `surface`'s download ([`DecoderSurface::download`]), held to its
/// contract: planes of another size or matrix than the surface announced
/// count as a failed download, so no caller sizes rectangles by the one and
/// reads the other.
///
/// # Errors
///
/// The download failed, or broke the contract
/// ([`PictureError::NotAsAnnounced`]).
pub fn checked_download(surface: &dyn DecoderSurface) -> Result<YuvFrame, PictureError> {
    let frame = surface.download()?;
    let announced = (surface.visible_size(), surface.matrix());
    let downloaded = (frame.visible(), frame.matrix);
    if downloaded != announced {
        return Err(PictureError::NotAsAnnounced {
            announced,
            downloaded,
        });
    }
    Ok(frame)
}

/// The handle a decoder's surface is imported by: one kind per platform,
/// each owning what it refers to and releasing it when dropped.
#[derive(Debug)]
pub enum SurfaceHandle {
    /// Windows: a shared NV12 texture of the decoder's pool and the fence
    /// point of its copy, opened on the layer's DX12 device (task 8.3).
    #[cfg(windows)]
    SharedNv12(super::import::dx12::SharedNv12),
    /// macOS: an NV12 IOSurface, its planes wrapped as Metal textures (task
    /// 9.3).
    #[cfg(target_os = "macos")]
    IoSurface(super::import::metal::IoSurfaceNv12),
    /// Linux: an NV12 DMA-BUF, its planes imported on the layer's Vulkan
    /// device (task 10.2).
    #[cfg(target_os = "linux")]
    #[cfg_attr(
        all(not(test), not(feature = "vaapi")),
        expect(
            dead_code,
            reason = "the VA-API decoder of task 10.1 makes them; without the `vaapi` \
                      feature nothing does"
        )
    )]
    DmaBuf(super::import::vulkan::DmaBufNv12),
}

// Pictures and their handles cross from the session's thread to the render
// thread.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Picture>();
    assert_send_sync::<SurfaceHandle>();
};

/// Why a decoder's surface could not be copied to main memory.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PictureError {
    /// The decoder's reason.
    #[cfg_attr(
        all(not(test), all(target_os = "linux", not(feature = "vaapi"))),
        expect(
            dead_code,
            reason = "the Windows (task 8.2), macOS (task 9.2) and VA-API (task 10.1) \
                      decoders download; without the `vaapi` feature none does"
        )
    )]
    #[error("the decoder's picture was not downloaded: {0}")]
    Download(String),
    /// The download's planes are not the size or the matrix the surface
    /// announced ([`checked_download`]).
    #[error(
        "the decoder's picture downloaded as {}x{} in {:?}, announced as {}x{} in {:?}",
        .downloaded.0.width, .downloaded.0.height, .downloaded.1,
        .announced.0.width, .announced.0.height, .announced.1
    )]
    NotAsAnnounced {
        announced: (PictureSize, YuvMatrix),
        downloaded: (PictureSize, YuvMatrix),
    },
}

/// A graphics surface as the host numbers it (`surfaceId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SurfaceId(pub u16);

/// One operation on a session's GPU picture: what the frame store queues
/// and the render thread carries out, in arrival order.
#[derive(Debug, Clone)]
pub enum PictureOp {
    /// The one picture of an AVC420 update.
    Avc420(Avc420Op),
    /// The views of one AVC444 or AVC444v2 update of a surface (task 4.2):
    /// applied to the surface's 4:4:4 picture together, then painted.
    Avc444(Avc444Op),
    /// The 4:4:4 pictures of surfaces end, where upstream drops its own
    /// (a surface created again or deleted, a graphics or protocol reset),
    /// or where the CPU takes a surface's picture over.
    Avc444Dropped(Avc444Release),
}

impl PictureOp {
    /// The decoded pictures the operation holds: one for AVC420, one or two
    /// for AVC444, none for the end of 4:4:4 pictures.
    pub fn pictures(&self) -> impl Iterator<Item = &Arc<Picture>> {
        let (first, second) = match self {
            Self::Avc420(op) => (Some(&op.picture), None),
            Self::Avc444(op) => (
                op.main.as_ref().map(|view| &view.picture),
                op.auxiliary.as_ref().map(|(_, view)| &view.picture),
            ),
            Self::Avc444Dropped(_) => (None, None),
        };
        first.into_iter().chain(second)
    }

    /// The bytes of main memory a 4:4:4 picture handed over from the CPU
    /// holds ([`Avc444Start::Restored`]); zero for everything else.
    pub fn restored_bytes(&self) -> u64 {
        match self {
            Self::Avc444(Avc444Op {
                start: Avc444Start::Restored(frame),
                ..
            }) => u64::try_from(frame.allocated_bytes()).unwrap_or(u64::MAX),
            Self::Avc420(_) | Self::Avc444(_) | Self::Avc444Dropped(_) => 0,
        }
    }
}

/// An AVC420 picture for some rectangles of the session's output.
#[derive(Debug, Clone)]
pub struct Avc420Op {
    pub picture: Arc<Picture>,
    /// Where the picture's surface sits in the output.
    pub surface_origin: OutputPoint,
    /// The update's region rectangles, in surface coordinates.
    pub rects: Vec<SurfaceRect>,
}

/// One AVC444 or AVC444v2 update of a surface, as upstream's
/// `decode_avc444` takes it: its views, each with its region rectangles,
/// combined into the surface's 4:4:4 picture, the main view first, then
/// every rectangle of both views painted at the surface's origin.
#[derive(Debug, Clone)]
pub struct Avc444Op {
    pub surface_id: SurfaceId,
    /// The surface's width and height, which its 4:4:4 picture has.
    pub surface: (u16, u16),
    /// Where the surface sits in the output.
    pub surface_origin: OutputPoint,
    /// What the surface's 4:4:4 picture is before this update.
    pub start: Avc444Start,
    /// Luma and subsampled chroma; absent in a chroma-only update.
    pub main: Option<Avc444View>,
    /// The chroma samples the main view leaves out, packed as the layout
    /// says (AVC444: `V1`, AVC444v2: `V2`); absent in a luma-only update.
    pub auxiliary: Option<(Avc444Layout, Avc444View)>,
}

/// One view of an AVC444 update: its decoded picture, of the size the
/// decoder gave (the same in every mode, so the GPU combines exactly what
/// upstream combines), and its region rectangles in surface coordinates as
/// the wire has them, empty ones kept, inverted ones dropped.
#[derive(Debug, Clone)]
pub struct Avc444View {
    pub picture: Arc<Picture>,
    pub rects: Vec<SurfaceRect>,
}

/// What a surface's 4:4:4 picture is before an AVC444 update.
#[derive(Debug, Clone)]
pub enum Avc444Start {
    /// What the earlier operations of the surface left.
    Kept,
    /// A new picture, as upstream's `Yuv444Frame::new` makes it: upstream
    /// had none for the surface.
    New,
    /// The picture the tap's CPU mode held, upstream's frame, which the GPU
    /// takes over.
    Restored(Arc<Yuv444Frame>),
}

/// Which surfaces' 4:4:4 pictures end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Avc444Release {
    Surfaces(Vec<SurfaceId>),
    Every,
}

impl Avc444Release {
    /// Whether `surface`'s picture is among those that end.
    pub fn includes(&self, surface: SurfaceId) -> bool {
        match self {
            Self::Surfaces(surfaces) => surfaces.contains(&surface),
            Self::Every => true,
        }
    }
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

    /// From the corner to the farthest pixel a surface can have: every
    /// pixel of any surface.
    pub const fn whole() -> Self {
        Self {
            left: 0,
            top: 0,
            right: u16::MAX,
            bottom: u16::MAX,
        }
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
pub struct OutputRect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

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

    /// The smallest rectangle that holds both.
    pub fn around(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

/// A picture's size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

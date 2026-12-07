//! A hardware decoder's picture as plane views on the layer's device (spec
//! rdp-h264-zero-copy, design "import", task 7.1).
//!
//! One import per platform, each in a module of its own: a shared NV12
//! texture on DX12 (Windows, task 8.3), the planes of an IOSurface on Metal
//! (macOS, task 9.3), a DMA-BUF on Vulkan (Linux, task 10.2). Until those
//! tasks each answers [`ImportError::NotSupported`], and the render thread
//! converts the surface's download instead (`SessionPicture`).
//!
//! The render thread imports, converts and releases a surface in one pass:
//! the views live for the conversion's call, which submits before it
//! returns, and the surface goes back to its decoder when the update that
//! carried it is dropped at the end of the pass. The layer's GPU may still be
//! reading then. Each platform's import and decoder keep the decoder from
//! writing into that memory again before the reading submit is done: a fence
//! (Windows, still open, see `dx12::SharedNv12`), or the drop callback of
//! wgpu's wrapped texture holding the decoder's buffer.

use super::picture::{DecoderSurface, PictureSize, SurfaceHandle};
use super::yuv::{ChromaViews, PlaneViews, YuvMatrix};

#[cfg(windows)]
pub mod dx12;
#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(target_os = "linux")]
pub mod vulkan;

/// Why a decoder's surface was not imported. The render thread then converts
/// the surface's download and reports the failure once to the session's
/// frame store (`SharedFrame::report_import_failure`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImportError {
    /// The surface has no handle the layer could open (a stand-in surface).
    #[error("the decoder's picture has no handle the layer can open")]
    NoHandle,
    /// This platform's import is not built yet (tasks 8.3, 9.3, 10.2).
    #[error("the layer cannot import decoder pictures on this platform yet")]
    NotSupported,
    /// A plane's texture is smaller than the picture needs.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the imports of tasks 8.3, 9.3 and 10.2 build checked planes"
        )
    )]
    #[error(
        "the decoder's {plane} texture is {}x{} texels, the picture needs {}x{}",
        .texture.0, .texture.1, .needed.0, .needed.1
    )]
    TooSmall {
        plane: &'static str,
        texture: (u32, u32),
        needed: (u32, u32),
    },
}

/// A surface's planes as views on the layer's device, checked against the
/// picture's visible size. A view keeps its texture alive; a texture an
/// import wraps keeps the decoder's memory alive through wgpu's drop
/// callback until the GPU is done with it.
#[derive(Debug)]
pub struct ImportedPlanes {
    luma: wgpu::TextureView,
    chroma: wgpu::TextureView,
    visible: PictureSize,
}

impl ImportedPlanes {
    /// The planes of an NV12 picture of `visible` size: `luma` an `R8Unorm`
    /// view, `chroma` an `Rg8Unorm` view with U in red and V in green.
    ///
    /// The converter cannot see a view's size (`YuvConverter::convert_views`),
    /// so it is checked here, on the texture behind each view: luma's at
    /// least `visible`, chroma's at least `visible` halved and rounded up.
    /// For two plane views of one NV12 texture both textures are the luma
    /// size, and the luma check covers the chroma plane, which is half of it.
    /// The views' formats and planes are the caller's to get right.
    ///
    /// # Errors
    ///
    /// [`ImportError::TooSmall`] for the first plane whose texture is too
    /// small.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the imports of tasks 8.3, 9.3 and 10.2 build checked planes"
        )
    )]
    pub fn new(
        luma: wgpu::TextureView,
        chroma: wgpu::TextureView,
        visible: PictureSize,
    ) -> Result<Self, ImportError> {
        let chroma_size = (visible.width.div_ceil(2), visible.height.div_ceil(2));
        check_plane("luma", &luma, (visible.width, visible.height))?;
        check_plane("chroma", &chroma, chroma_size)?;
        Ok(Self {
            luma,
            chroma,
            visible,
        })
    }

    /// The views for [`super::yuv::YuvConverter::convert_views`].
    pub fn views(&self, matrix: YuvMatrix) -> PlaneViews<'_> {
        PlaneViews {
            luma: &self.luma,
            chroma: ChromaViews::Interleaved(&self.chroma),
            matrix,
            visible: self.visible,
        }
    }
}

/// Fails when the texture behind `view` is smaller than `needed`.
fn check_plane(
    plane: &'static str,
    view: &wgpu::TextureView,
    needed: (u32, u32),
) -> Result<(), ImportError> {
    let texture = view.texture();
    let size = (texture.width(), texture.height());
    if size.0 < needed.0 || size.1 < needed.1 {
        return Err(ImportError::TooSmall {
            plane,
            texture: size,
            needed,
        });
    }
    Ok(())
}

/// How the render thread imports a surface: [`import`], or a stand-in in
/// tests.
pub(super) type Import =
    fn(&wgpu::Device, &wgpu::Queue, &dyn DecoderSurface) -> Result<ImportedPlanes, ImportError>;

/// `surface`'s planes as views on `device`, by the platform's import. The
/// queue is the one that will sample them: the Windows import makes its next
/// submit wait for the decoder's copy (`add_wait_fence`), and Vulkan's
/// acquires a DMA-BUF from a foreign queue family on it.
///
/// # Errors
///
/// [`ImportError::NoHandle`] for a surface without a handle; otherwise the
/// platform's failure, today always [`ImportError::NotSupported`].
pub fn import(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    surface: &dyn DecoderSurface,
) -> Result<ImportedPlanes, ImportError> {
    let handle = surface.handle().ok_or(ImportError::NoHandle)?;
    let visible = surface.visible_size();
    match handle {
        #[cfg(windows)]
        SurfaceHandle::SharedNv12(shared) => dx12::import(device, queue, shared, visible),
        #[cfg(target_os = "macos")]
        SurfaceHandle::IoSurface(io_surface) => metal::import(device, queue, io_surface, visible),
        #[cfg(target_os = "linux")]
        SurfaceHandle::DmaBuf(dma_buf) => vulkan::import(device, queue, dma_buf, visible),
    }
}

#[cfg(test)]
mod tests;

//! A decoder's picture on Metal (macOS): the handle the VideoToolbox decoder
//! hands over (task 9.2) and its import (task 9.3, a stub until then).
//!
//! From `research.md` (task 6.1, nothing run yet): the import wraps the two
//! planes of the IOSurface as Metal textures
//! (`newTextureWithDescriptor:iosurface:plane:`, plane 0 `R8Unorm` at the
//! full size, plane 1 `RG8Unorm` at half the size) and hands both to
//! `wgpu::hal::metal::Device::texture_from_raw_planar` as NV12, with a drop
//! callback that keeps the IOSurface until wgpu is done with it; Metal
//! records no barriers. Open until tasks 9.1 and 9.3: the descriptors'
//! values, whether the decoder's output is complete for the GPU when it is
//! handed over, and whether the import keeps the textures of each IOSurface
//! of the decoder's pool (`IOSurfaceGetID`) instead of wrapping per picture.

use objc2::rc::Retained;
use objc2_io_surface::IOSurface;

use super::{ImportError, ImportedPlanes};
use crate::renderer::picture::PictureSize;

/// A picture of the macOS decoder: the NV12 IOSurface behind its pixel
/// buffer, retained until dropped. The IOSurface knows its size, which is at
/// least the surface's visible size. The decoder's surface (task 9.2) keeps
/// the pixel buffer alive besides.
#[derive(Debug)]
pub struct IoSurfaceNv12 {
    /// The IOSurface itself: the handle's reason to exist is keeping it
    /// alive for the render thread, whose import (task 9.3) wraps its
    /// planes as Metal textures.
    #[expect(
        dead_code,
        reason = "the handle holds the IOSurface for task 9.3's import, which reads it"
    )]
    surface: Retained<IOSurface>,
}

impl IoSurfaceNv12 {
    pub fn new(surface: Retained<IOSurface>) -> Self {
        Self { surface }
    }
}

/// Not supported until task 9.3.
pub(super) fn import(
    _device: &wgpu::Device,
    _queue: &wgpu::Queue,
    _io_surface: &IoSurfaceNv12,
    _visible: PictureSize,
) -> Result<ImportedPlanes, ImportError> {
    Err(ImportError::NotSupported)
}

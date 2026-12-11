//! A decoder's picture on Vulkan (Linux): the DMA-BUF handle the VA-API
//! decoder hands over (task 10.1) and its import (task 10.2, a stub until
//! then).
//!
//! From `research.md` (task 6.1, nothing run yet): wgpu 31 imports a DMA-BUF
//! one plane at a time (`wgpu::hal::vulkan::Device::texture_from_dmabuf_fd`,
//! which takes the descriptor by value, the modifier, the stride and the
//! offset; gfx-rs/wgpu#9801), so an NV12 picture is two imports: plane 0 as
//! `R8Unorm`, plane 1 as `Rg8Unorm` at half the size, each from a descriptor
//! of its own, with the same modifier. Open until task 10.2: whether the
//! reference machine's modifiers import as single planes, the layout the
//! first barrier starts from, whether an acquire from the foreign queue
//! family and a wait for the decoder's work are needed (the import gets the
//! queue for both), and how the decoder's buffer stays out of its pool until
//! wgpu is done reading it (the import's drop callback could hold it: a field
//! here).

use std::os::fd::OwnedFd;

use super::{ImportError, ImportedPlanes};
use crate::renderer::picture::PictureSize;

/// One plane of a DMA-BUF: a descriptor of the buffer, closed when dropped,
/// where the plane starts in the buffer and the distance between its rows,
/// both in bytes. Made by the VA-API decoder (task 10.1); only task 10.2's
/// import reads the fields.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only task 10.2's import reads the fields")
)]
#[derive(Debug)]
pub struct DmaBufPlane {
    fd: OwnedFd,
    offset: u64,
    stride: u64,
}

impl DmaBufPlane {
    #[cfg_attr(
        all(not(test), not(feature = "vaapi")),
        expect(
            dead_code,
            reason = "the VA-API decoder of task 10.1 makes them; without the `vaapi` \
                      feature nothing does"
        )
    )]
    pub fn new(fd: OwnedFd, offset: u64, stride: u64) -> Self {
        Self { fd, offset, stride }
    }
}

/// A picture of the VA-API decoder in DMA-BUF memory: NV12, one descriptor
/// per plane (a duplicate when both planes are in one buffer, since each
/// plane is imported on its own), the DRM format modifier of the buffer, and
/// its coded size, at least the surface's visible size. Made by the VA-API
/// decoder (task 10.1); only task 10.2's import reads the fields.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only task 10.2's import reads the fields")
)]
#[derive(Debug)]
pub struct DmaBufNv12 {
    luma: DmaBufPlane,
    chroma: DmaBufPlane,
    modifier: u64,
    coded: PictureSize,
}

impl DmaBufNv12 {
    #[cfg_attr(
        all(not(test), not(feature = "vaapi")),
        expect(
            dead_code,
            reason = "the VA-API decoder of task 10.1 makes them; without the `vaapi` \
                      feature nothing does"
        )
    )]
    pub fn new(luma: DmaBufPlane, chroma: DmaBufPlane, modifier: u64, coded: PictureSize) -> Self {
        Self {
            luma,
            chroma,
            modifier,
            coded,
        }
    }
}

/// Not supported until task 10.2.
pub(super) fn import(
    _device: &wgpu::Device,
    _queue: &wgpu::Queue,
    _dma_buf: &DmaBufNv12,
    _visible: PictureSize,
) -> Result<ImportedPlanes, ImportError> {
    Err(ImportError::NotSupported)
}

/// A handle for tests: any descriptor stands in for the planes', since
/// nothing imports them yet.
#[cfg(test)]
pub(crate) fn test_handle() -> crate::renderer::picture::SurfaceHandle {
    crate::renderer::picture::SurfaceHandle::DmaBuf(DmaBufNv12::new(
        DmaBufPlane::new(test_fd(), 0, 18),
        DmaBufPlane::new(test_fd(), 252, 18),
        0,
        PictureSize {
            width: 18,
            height: 14,
        },
    ))
}

/// A descriptor owned by the test: the test executable opened as a file.
#[cfg(test)]
fn test_fd() -> OwnedFd {
    let exe = std::env::current_exe().expect("the test executable");
    OwnedFd::from(std::fs::File::open(exe).expect("the test executable opens"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dma_buf_keeps_its_planes_modifier_and_size() {
        let size = PictureSize {
            width: 18,
            height: 14,
        };
        let picture = DmaBufNv12::new(
            DmaBufPlane::new(test_fd(), 0, 32),
            DmaBufPlane::new(test_fd(), 448, 32),
            7,
            size,
        );
        assert_eq!((picture.luma.offset, picture.luma.stride), (0, 32));
        assert_eq!((picture.chroma.offset, picture.chroma.stride), (448, 32));
        assert_eq!((picture.modifier, picture.coded), (7, size));
        assert_ne!(
            std::os::fd::AsRawFd::as_raw_fd(&picture.luma.fd),
            std::os::fd::AsRawFd::as_raw_fd(&picture.chroma.fd),
        );
    }
}

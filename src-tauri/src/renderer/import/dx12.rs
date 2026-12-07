//! A decoder's picture on DX12 (Windows): the handle the Windows decoder
//! hands over (task 8.2) and its import (task 8.3, a stub until then).
//!
//! Known from the probe of task 8.1 (`probes/windows-mf-h264/
//! results-2026-12-07.md`, "For 8.2 and 8.3"; the D3D11 route, the one
//! chosen): the decoder copies each picture on the GPU, both planes with one
//! `CopySubresourceRegion`, into a texture of its pool (NV12, `SHARED |
//! SHARED_NTHANDLE`, an NT handle from `IDXGIResource1::CreateSharedHandle`),
//! signals a shared fence and flushes. The import opens each pool texture
//! once on wgpu's device (`OpenSharedHandle`, `texture_from_raw` as NV12,
//! `create_texture_from_hal` with `UNINITIALIZED` and `cleared: true`, views
//! `R8Unorm`/`Plane0` and `Rg8Unorm`/`Plane1`) and, before the submit that
//! samples a picture, makes it wait for the picture's fence value
//! (`wgpu::hal::dx12::Queue::add_wait_fence`). Without that wait wgpu read
//! stale content in every picture; a flush alone was not enough.
//!
//! For the import (task 8.3): the decoder (`rdp::h264::media_foundation`,
//! task 8.2) writes into a pool texture again as soon as the surface that
//! carried it is dropped. The render thread drops a picture right after the
//! submit that reads it, so the drop says the read was submitted, not done:
//! the import must keep each picture it imported alive until
//! `wgpu::Queue::on_submitted_work_done` reports that submit, and drop it
//! then (on device loss too). The decoder's pool is shaped for that. The
//! other candidate, not tested by the probe, was a second shared fence the
//! import signals on the reading submit (`Queue::add_signal_fence`) and the
//! decoder waits for on the GPU (`ID3D11DeviceContext4::Wait`) before the
//! next copy; every surface dropped unread would then have to signal it
//! itself, or the decoder would wait for ever.

use std::os::windows::io::OwnedHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{ImportError, ImportedPlanes};
use crate::renderer::display_path::AdapterLuid;
use crate::renderer::picture::PictureSize;

/// A picture of the Windows decoder: a texture of its pool and the point of
/// the shared fence after which the decoder's copy into it is complete. Its
/// visible size is the surface's ([`crate::renderer::picture::DecoderSurface`]).
///
/// Dropping it drops its share of the pool texture, which the decoder's pool
/// holds too: the pool takes the texture back when the surface that carries
/// this handle is dropped (task 8.2), which is not yet when the layer's GPU
/// is done with it (see the module's note for task 8.3).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the import of task 8.3 reads them")
)]
#[derive(Debug)]
pub struct SharedNv12 {
    texture: Arc<SharedTexture>,
    ready: FencePoint,
}

impl SharedNv12 {
    pub fn new(texture: Arc<SharedTexture>, ready: FencePoint) -> Self {
        Self { texture, ready }
    }
}

/// A texture of the decoder's pool: NV12 with even sides, shared by an NT
/// handle that is closed when the last holder drops it. The import opens it
/// on wgpu's device once and recognises it again by [`Self::id`].
///
/// The decoder copies the box of the texture's size: a picture with an odd
/// visible side gets the even side above it, whose last column or row holds
/// the decoder's padding, which the converter never reads (it reads the
/// visible size only).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the import of task 8.3 reads them")
)]
#[derive(Debug)]
pub struct SharedTexture {
    handle: OwnedHandle,
    id: SharedId,
    size: PictureSize,
}

impl SharedTexture {
    /// The pool texture behind `handle`, of `size`; `None` when a side is
    /// odd or zero, which NV12 does not allow.
    pub fn new(handle: OwnedHandle, size: PictureSize) -> Option<Self> {
        let even = |side: u32| side > 0 && side.is_multiple_of(2);
        (even(size.width) && even(size.height)).then(|| Self {
            handle,
            id: SharedId::next(),
            size,
        })
    }
}

/// A fence shared by the decoder's D3D11 device and the layer's D3D12 device
/// (`ID3D11Device5::CreateFence` with `D3D11_FENCE_FLAG_SHARED`, then
/// `ID3D11Fence::CreateSharedHandle`), closed when the last holder drops it.
/// The import opens it once (as an `ID3D12Fence`) and recognises it again by
/// its id.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the import of task 8.3 reads them")
)]
#[derive(Debug)]
pub struct SharedFence {
    handle: OwnedHandle,
    id: SharedId,
}

impl SharedFence {
    pub fn new(handle: OwnedHandle) -> Self {
        Self {
            handle,
            id: SharedId::next(),
        }
    }
}

/// A value of a shared fence: the decoder signals it after its copy, and the
/// layer's submit that samples the picture waits for it.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the import of task 8.3 reads them")
)]
#[derive(Debug)]
pub struct FencePoint {
    fence: Arc<SharedFence>,
    value: u64,
}

impl FencePoint {
    pub fn new(fence: Arc<SharedFence>, value: u64) -> Self {
        Self { fence, value }
    }
}

/// What the decoder's tests read of a picture's handle (task 8.2); the
/// import of task 8.3 reads the same.
#[cfg(test)]
impl SharedNv12 {
    pub(crate) fn ready(&self) -> &FencePoint {
        &self.ready
    }
}

#[cfg(test)]
impl FencePoint {
    pub(crate) fn fence(&self) -> &SharedFence {
        &self.fence
    }

    pub(crate) fn value(&self) -> u64 {
        self.value
    }
}

#[cfg(test)]
impl SharedFence {
    pub(crate) fn handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
        std::os::windows::io::AsHandle::as_handle(&self.handle)
    }
}

/// Tells shared textures and fences apart for the life of the process, so an
/// import keeps what it opened and opens each once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SharedId(u64);

impl SharedId {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The LUID of `adapter`, a wgpu adapter on DX12, through which the Windows
/// decoder finds the same DXGI adapter (task 7.2; the probe of task 8.1 read
/// it the same way). `None` for an adapter of another backend, or when DXGI
/// does not describe it.
pub(in crate::renderer) fn adapter_luid(adapter: &wgpu::Adapter) -> Option<AdapterLuid> {
    // SAFETY: the guard is used only to read the DXGI adapter's description;
    // nothing is created, changed or destroyed through it, and it is dropped
    // at the end of this function, before the adapter.
    let hal = unsafe { adapter.as_hal::<wgpu::hal::api::Dx12>() }?;
    // SAFETY: `raw_adapter` is a live `IDXGIAdapter3`, which wgpu keeps for
    // the adapter's life; `GetDesc2` only fills a struct it returns.
    let description = unsafe { hal.raw_adapter().GetDesc2() }.ok()?;
    Some(AdapterLuid {
        low: description.AdapterLuid.LowPart,
        high: description.AdapterLuid.HighPart,
    })
}

/// Not supported until task 8.3.
pub(super) fn import(
    _device: &wgpu::Device,
    _queue: &wgpu::Queue,
    _shared: &SharedNv12,
    _visible: PictureSize,
) -> Result<ImportedPlanes, ImportError> {
    Err(ImportError::NotSupported)
}

/// A handle for tests: any NT handle stands in for the texture's and the
/// fence's, since nothing opens them yet.
#[cfg(test)]
pub(crate) fn test_handle() -> crate::renderer::picture::SurfaceHandle {
    let texture = SharedTexture::new(
        test_nt_handle(),
        PictureSize {
            width: 18,
            height: 14,
        },
    )
    .expect("even sides");
    let fence = Arc::new(SharedFence::new(test_nt_handle()));
    crate::renderer::picture::SurfaceHandle::SharedNv12(SharedNv12::new(
        Arc::new(texture),
        FencePoint::new(fence, 7),
    ))
}

/// An NT handle owned by the test: the test executable opened as a file.
#[cfg(test)]
fn test_nt_handle() -> OwnedHandle {
    let exe = std::env::current_exe().expect("the test executable");
    OwnedHandle::from(std::fs::File::open(exe).expect("the test executable opens"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pool_texture_has_even_sides_and_an_id_of_its_own() {
        let size = |width, height| PictureSize { width, height };
        for refused in [size(17, 14), size(18, 13), size(0, 14), size(18, 0)] {
            assert!(
                SharedTexture::new(test_nt_handle(), refused).is_none(),
                "{refused:?}"
            );
        }
        let first = SharedTexture::new(test_nt_handle(), size(18, 14)).expect("even sides");
        let second = SharedTexture::new(test_nt_handle(), size(18, 14)).expect("even sides");
        let fence = SharedFence::new(test_nt_handle());
        assert_eq!(first.size, size(18, 14));
        assert_ne!(first.id, second.id);
        assert_ne!(fence.id, first.id);
        assert_ne!(fence.id, second.id);
        assert_ne!(
            std::os::windows::io::AsRawHandle::as_raw_handle(&first.handle),
            std::os::windows::io::AsRawHandle::as_raw_handle(&fence.handle),
        );
    }

    #[test]
    fn a_picture_shares_its_pool_texture_and_fence() {
        let texture = Arc::new(
            SharedTexture::new(
                test_nt_handle(),
                PictureSize {
                    width: 4,
                    height: 2,
                },
            )
            .expect("even sides"),
        );
        let fence = Arc::new(SharedFence::new(test_nt_handle()));
        let picture = SharedNv12::new(Arc::clone(&texture), FencePoint::new(Arc::clone(&fence), 3));
        assert_eq!(picture.texture.id, texture.id);
        assert_eq!(picture.ready.fence.id, fence.id);
        assert_eq!(picture.ready.value, 3);
        assert_eq!(Arc::strong_count(&texture), 2, "the pool and the picture");
        drop(picture);
        assert_eq!(Arc::strong_count(&texture), 1, "the pool alone again");
        assert_eq!(Arc::strong_count(&fence), 1);
    }
}

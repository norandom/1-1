//! A hardware decoder's picture as plane views on the layer's device (spec
//! rdp-h264-zero-copy, design "import", tasks 7.1 and 8.3).
//!
//! One import per platform, each in a module of its own: a shared NV12
//! texture on DX12 (Windows, task 8.3), the planes of an IOSurface on Metal
//! (macOS, task 9.3), a DMA-BUF on Vulkan (Linux, task 10.2). Until task
//! 10.2 Linux answers [`ImportError::NotSupported`], and the render thread
//! converts the surface's download instead (`SessionPicture`).
//!
//! The render thread imports, converts and submits a surface in one pass;
//! the views live for the conversion's call, which submits before it
//! returns. The layer's GPU may still be reading the decoder's memory after
//! that, so the picture is not let go of with the pass's update: the
//! [`Importer`] holds every picture it imported until
//! `wgpu::Queue::on_submitted_work_done` reports that the submit that read it
//! is done, and only then drops it, which gives the surface back to its
//! decoder (task 8.3). The importer lives as long as the layer's device
//! (`Frames`), so what it holds goes when the device goes, on device loss
//! and at the layer's end too: dropping the queue waits for the GPU and runs
//! every callback (wgpu-core 31, `Queue`'s drop).

use std::cell::Cell;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::picture::{DecoderSurface, Picture, PictureSize, SurfaceHandle};
use super::yuv::{ChromaViews, PlaneViews, YuvMatrix};

#[cfg(windows)]
pub mod dx12;
#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(target_os = "linux")]
pub mod vulkan;

/// Why a decoder's surface was not imported. The render thread then converts
/// the surface's download and records the failure in the session's frame
/// store (`SharedFrame::record_import_failure`), which keeps the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImportError {
    /// The surface has no handle the layer could open (a stand-in surface).
    #[error("the decoder's picture has no handle the layer can open")]
    NoHandle,
    /// This platform's import is not built yet (task 10.2).
    #[cfg_attr(
        all(not(test), any(windows, target_os = "macos")),
        expect(
            dead_code,
            reason = "the DX12 import (task 8.3) and the Metal one (task 9.3) are built; \
                      Linux answers this until task 10.2"
        )
    )]
    #[error("the layer cannot import decoder pictures on this platform yet")]
    NotSupported,
    /// A plane's texture is smaller than the picture needs.
    #[cfg_attr(
        all(not(test), target_os = "linux"),
        expect(
            dead_code,
            reason = "the imports of tasks 8.3, 9.3 and 10.2 build checked planes; \
                      Linux answers this until task 10.2"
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
    /// Windows and macOS: the layer's device was made without NV12
    /// textures (`TEXTURE_FORMAT_NV12`, see [`features`]).
    #[cfg(any(windows, target_os = "macos"))]
    #[error("the layer's GPU device was made without NV12 textures")]
    NoNv12,
    /// macOS: the layer's device or queue is not on Metal.
    #[cfg(target_os = "macos")]
    #[error("the layer's GPU device does not run on Metal")]
    NotMetal,
    /// macOS: Metal made no texture of the IOSurface's planes, or wgpu
    /// refused the wrapped picture; the reason is in the log.
    #[cfg(target_os = "macos")]
    #[error("the decoder's picture did not wrap as Metal planes (the log has its reason)")]
    NotWrapped,
    /// Windows: the layer's device or queue is not on DX12.
    #[cfg(windows)]
    #[error("the layer's GPU device does not run on DX12")]
    NotDx12,
    /// Windows: the decoder's texture or fence did not open on the layer's
    /// device, with the HRESULT: one of another adapter (`E_INVALIDARG` in
    /// the probe of task 8.1), a handle of another kind, or a device that
    /// failed.
    #[cfg(windows)]
    #[error("the decoder's {what} did not open on the layer's GPU device (HRESULT {code:#010x})")]
    NotOpened { what: &'static str, code: i32 },
    /// Windows: the decoder's handle opened as another texture than the
    /// shareable NV12 texture of the size the decoder announced.
    #[cfg(windows)]
    #[error(
        "the decoder's texture did not open as a shareable {}x{} NV12 texture",
        .size.width, .size.height
    )]
    WrongTexture { size: PictureSize },
    /// Windows: wgpu refused the opened texture or its plane views; its
    /// reason is in the log.
    #[cfg(windows)]
    #[error("wgpu refused the decoder's texture (the log has its reason)")]
    Refused,
    /// Windows: the decoder's fence reads `u64::MAX`, the value of a fence
    /// whose device was removed.
    #[cfg(windows)]
    #[error("the decoder's GPU device was removed")]
    DecoderRemoved,
    /// Windows: a copy of the decoder never completed, and the layer set its
    /// fence itself so its GPU work could go on (`dx12::Fence`); the
    /// decoder's pictures are not waited for any more.
    #[cfg(windows)]
    #[error("the decoder's copy of a picture never completed")]
    FenceStalled,
}

/// A surface's planes as views on the layer's device, checked against the
/// picture's visible size. A view keeps its texture alive.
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
        all(not(test), target_os = "linux"),
        expect(
            dead_code,
            reason = "the imports of tasks 8.3, 9.3 and 10.2 build checked planes; \
                      Linux answers this until task 10.2"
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

/// The device features the imports use, of those `adapter` offers: NV12
/// textures on Windows and macOS, which the imports wrap a decoder's
/// picture as. The layer's device asks for them (`gpu::Renderer::new`); a
/// device without them renders as before, and its imports fail
/// (`ImportError::NoNv12`).
pub fn features(adapter: &wgpu::Adapter) -> wgpu::Features {
    let used = if cfg!(any(windows, target_os = "macos")) {
        wgpu::Features::TEXTURE_FORMAT_NV12
    } else {
        wgpu::Features::empty()
    };
    adapter.features() & used
}

/// What the imports opened on one device and keep between pictures: on
/// Windows each pool texture and fence of the decoders, opened once
/// (`dx12::Opened`, task 8.3); the Metal import opens nothing it keeps,
/// each picture wrapped as it comes; nothing on Linux yet.
#[derive(Debug, Default)]
pub struct Opened {
    #[cfg(windows)]
    dx12: dx12::Opened,
}

impl Opened {
    /// `surface`'s planes as views on `device`, by the platform's import,
    /// with what was opened before. The queue is the one that will sample
    /// them: the Windows import makes its next submit wait for the
    /// decoder's copy (`add_wait_fence`), and Vulkan's acquires a DMA-BUF
    /// from a foreign queue family on it.
    ///
    /// # Errors
    ///
    /// [`ImportError::NoHandle`] for a surface without a handle; otherwise
    /// the platform's failure: [`ImportError::NotSupported`] on Linux
    /// until task 10.2.
    pub fn import(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: &dyn DecoderSurface,
    ) -> Result<ImportedPlanes, ImportError> {
        let handle = surface.handle().ok_or(ImportError::NoHandle)?;
        let visible = surface.visible_size();
        match handle {
            #[cfg(windows)]
            SurfaceHandle::SharedNv12(shared) => self.dx12.import(device, queue, shared, visible),
            #[cfg(target_os = "macos")]
            SurfaceHandle::IoSurface(io_surface) => {
                metal::import(device, queue, io_surface, visible)
            }
            #[cfg(target_os = "linux")]
            SurfaceHandle::DmaBuf(dma_buf) => vulkan::import(device, queue, dma_buf, visible),
        }
    }

    /// Forgets what was opened for decoder objects that are gone, so the
    /// device does not keep their memory.
    fn forget_gone(&self) {
        #[cfg(windows)]
        self.dx12.forget_gone();
    }

    /// Ends the GPU's waits for a decoder that stopped signalling (Windows,
    /// `dx12::Opened::watch`); nothing elsewhere yet.
    fn watch(&self) {
        #[cfg(windows)]
        self.dx12.watch();
    }

    /// Ends every GPU wait for a decoder before the device goes (Windows,
    /// `dx12::Opened::unblock_all`); nothing elsewhere yet.
    fn unblock_all(&self) {
        #[cfg(windows)]
        self.dx12.unblock_all();
    }

    /// The Windows import's cache, for its tests.
    #[cfg(all(test, windows))]
    pub(crate) fn dx12(&self) -> &dx12::Opened {
        &self.dx12
    }
}

/// How the render thread imports a surface: [`Opened::import`], or a
/// stand-in in tests.
pub(super) type Import = fn(
    &Opened,
    &wgpu::Device,
    &wgpu::Queue,
    &dyn DecoderSurface,
) -> Result<ImportedPlanes, ImportError>;

/// Held pictures from this many on are logged, at each power of two: the
/// layer's GPU has not finished reading them, so their decoders' pool
/// textures are not free. A pass holds the pictures of the frames in flight,
/// a few; a decoder's pool has 24 textures (`rdp::h264::media_foundation`),
/// and when it runs dry the decoder hands pictures over as planes, which
/// the decoder logs too.
const HELD_WARNING: usize = 8;

/// How [`Importer::release`] polls the device without waiting:
/// [`poll_device`]; a seam for tests, which make it panic as a lost device
/// does.
pub(super) type DevicePoll = fn(&wgpu::Device);

/// `Device::poll` without waiting.
fn poll_device(device: &wgpu::Device) {
    // A poll that does not wait has no error to give: a timeout is the only
    // one a native backend returns.
    let _ = device.poll(wgpu::PollType::Poll);
}

/// The render thread's imports on one device (task 8.3): the import
/// ([`Opened::import`], or a stand-in in tests), what it opened on the
/// device, and the pictures it imported whose reading submit the GPU has not
/// finished. Made with the layer's device and dropped with it (`Frames`).
pub(super) struct Importer {
    import: Import,
    poll: DevicePoll,
    opened: Opened,
    held: Held,
}

impl Importer {
    /// The importer of a new device, importing by `import`.
    pub fn new(import: Import) -> Self {
        Self {
            import,
            poll: poll_device,
            opened: Opened::default(),
            held: Held::default(),
        }
    }

    /// This importer, polling by `poll`.
    #[cfg(test)]
    pub fn polling(self, poll: DevicePoll) -> Self {
        Self { poll, ..self }
    }

    /// `surface`'s planes as views on `device` ([`Opened::import`]). The
    /// caller submits the work that samples them on `queue` before anything
    /// else submits, and then hands the picture to
    /// [`Self::hold_until_read`].
    ///
    /// # Errors
    ///
    /// Why the surface was not imported.
    pub fn import(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: &dyn DecoderSurface,
    ) -> Result<ImportedPlanes, ImportError> {
        (self.import)(&self.opened, device, queue, surface)
    }

    /// Keeps `picture`, imported and sampled by the last submit on `queue`,
    /// until the GPU has done that submit; then drops it, which gives a
    /// decoder's surface back to its pool. wgpu calls the callback in the
    /// first poll or submit after the GPU finished ([`Self::release`] polls
    /// every pass while pictures are held), or when the queue is dropped,
    /// after waiting for the GPU; a callback wgpu drops uncalled drops the
    /// picture too.
    pub fn hold_until_read(&self, queue: &wgpu::Queue, picture: Arc<Picture>) {
        let holding = Holding::new(picture, &self.held.count);
        self.held.note(holding.held);
        queue.on_submitted_work_done(move || drop(holding));
    }

    /// Lets go of what the GPU is done with; the render thread calls it at
    /// the start of every pass. Forgets what was opened for decoder objects
    /// that are gone, ends GPU waits for a decoder that stopped signalling
    /// (`dx12::Opened::watch`) and, while pictures are held, polls the device
    /// without waiting, which runs the callbacks of the submits the GPU
    /// finished. wgpu runs them only in a poll or a submit, and a layer whose
    /// sessions stopped sending pictures submits nothing: without this the
    /// last pictures of a session would keep their pool textures, and a pool
    /// that runs dry hands pictures over as planes.
    ///
    /// # Errors
    ///
    /// The poll panicked: wgpu 31 hands a device error (a lost device) to
    /// its fatal error handler, which panics (as in
    /// `session_picture::read_back`). The device is taken as lost; the
    /// caller ends the layer without using it again, and dropping it drops
    /// the held pictures.
    pub fn release(&self, device: &wgpu::Device) -> Result<(), String> {
        self.opened.forget_gone();
        self.opened.watch();
        if self.held() == 0 {
            return Ok(());
        }
        panic::catch_unwind(AssertUnwindSafe(|| (self.poll)(device))).map_err(|panic| {
            let message = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("no message");
            format!("polling the GPU for the decoder pictures it read panicked: {message}")
        })
    }

    /// Ends every GPU wait for a decoder's signal, waiting up to a second for
    /// each first (Windows, `dx12::Opened::unblock_all`): the device goes,
    /// and dropping its queue waits for the GPU without a bound. `Frames`
    /// calls it when it is dropped, before its queue.
    pub fn unblock_waits(&self) {
        self.opened.unblock_all();
    }

    /// How many imported pictures wait for the GPU.
    pub fn held(&self) -> usize {
        self.held.count.load(Ordering::Acquire)
    }

    /// What the import opened, for tests.
    #[cfg(all(test, windows))]
    pub(crate) fn opened(&self) -> &Opened {
        &self.opened
    }
}

/// The count of held pictures, shared with the callbacks that drop them, and
/// the most that was logged.
#[derive(Debug, Default)]
struct Held {
    count: Arc<AtomicUsize>,
    logged: Cell<usize>,
}

impl Held {
    /// Logs `held` pictures from [`HELD_WARNING`] on, at each power of two
    /// above the most logged before.
    fn note(&self, held: usize) {
        if held >= HELD_WARNING && held.is_power_of_two() && held > self.logged.get() {
            self.logged.set(held);
            log::warn!(
                "Native layer: {held} imported decoder pictures wait for the GPU to finish \
                 reading them; their pool textures are not free until it has"
            );
        }
    }
}

/// One imported picture the GPU may still read, and its share of the count.
struct Holding {
    /// Kept for its drop, which gives a decoder's surface back.
    _picture: Arc<Picture>,
    count: Arc<AtomicUsize>,
    /// The count with this one.
    held: usize,
}

impl Holding {
    fn new(picture: Arc<Picture>, count: &Arc<AtomicUsize>) -> Self {
        let held = count.fetch_add(1, Ordering::AcqRel) + 1;
        Self {
            _picture: picture,
            count: Arc::clone(count),
            held,
        }
    }
}

impl Drop for Holding {
    /// The picture is dropped right after this, on the same thread.
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests;

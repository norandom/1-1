//! The render thread's passes for tests outside the renderer (spec
//! rdp-h264-zero-copy, task 3.7): the graphics tap's differential test runs
//! against the real session pictures and read-backs where a GPU can build
//! them, as it runs against the CPU model everywhere.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::Frames;
use crate::renderer::display_path::{DisplayPathState, Path, Reason};
use crate::renderer::import::{Importer, Opened};
use crate::renderer::session_picture::testing::{import_by_upload, present_gpu};
use crate::renderer::shared_frame::SharedFrame;

/// How the stand-in imports a decoder's surface (tasks 7.2 and 8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuImports {
    /// The platform's import: on Windows it opens a decoder's shared NV12
    /// texture (task 8.3) and fails for any other handle; on macOS and Linux
    /// it fails until tasks 9.3 and 10.2. A surface whose import fails is
    /// drawn from its download.
    AsThePlatform,
    /// An import that works for any surface, standing in where the
    /// platform's cannot: the surface's NV12 download uploaded into two
    /// plane textures (`testing::import_by_upload`).
    ByUpload,
}

impl GpuImports {
    /// The render thread's importer for this.
    fn importer(self) -> Importer {
        Importer::new(match self {
            Self::AsThePlatform => Opened::import,
            Self::ByUpload => import_by_upload,
        })
    }
}

/// One store served by the render thread's passes (`Frames::drain`, as
/// while the window has no size: every picture taken, every read-back
/// answered), on a thread of its own, until dropped. It ends as the render
/// thread ends: a waiting read-back gets `NoRenderer`.
pub(crate) struct GpuServer {
    stores: Arc<DisplayPathState>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl GpuServer {
    /// Serves `store` on this machine's GPU, importing decoder surfaces as
    /// `imports` says; `None`, with the reason printed, where the render
    /// loop's driver cannot be built (`testing::present_gpu`: no GPU, or
    /// GL).
    pub(crate) fn importing(store: &Arc<SharedFrame>, imports: GpuImports) -> Option<Self> {
        let (device, queue) = present_gpu()?;
        Some(Self::on_device(store, imports, device, queue))
    }

    /// [`Self::importing`] on `device`, which must be able to build the
    /// layer's present pipeline (not GL).
    pub(crate) fn on_device(
        store: &Arc<SharedFrame>,
        imports: GpuImports,
        device: wgpu::Device,
        queue: wgpu::Queue,
    ) -> Self {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        stores.register("session", store);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stores, stop) = (Arc::clone(&stores), Arc::clone(&stop));
            thread::spawn(move || {
                let mut frames = Frames::new(device, queue, wgpu::TextureFormat::Rgba8Unorm);
                frames.importer = imports.importer();
                let wake = stores.wake();
                let mut seen = 0;
                while !stop.load(Ordering::Acquire) {
                    if let Err(failure) = frames.drain(&stores) {
                        eprintln!("the render stand-in ends: {failure:?}");
                        break;
                    }
                    seen = wake.wait(seen, Duration::from_millis(50));
                }
                stores.renderer_ended();
            })
        };
        Self {
            stores,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for GpuServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.stores.wake().notify();
        if let Some(thread) = self.thread.take() {
            let joined = thread.join();
            // A test that already fails unwinds through here: a second panic
            // would abort the whole test process.
            if !thread::panicking() {
                joined.expect("the render stand-in does not panic");
            }
        }
    }
}

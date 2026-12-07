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
use crate::renderer::session_picture::testing::{import_by_upload, present_gpu};
use crate::renderer::shared_frame::SharedFrame;

/// How the stand-in imports a decoder's surface (task 7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuImports {
    /// The platform's import, which fails on every platform until tasks
    /// 8.3, 9.3 and 10.2: the surface is drawn from its download.
    AsThePlatform,
    /// An import that works, standing in for those tasks: the surface's
    /// NV12 download uploaded into two plane textures
    /// (`testing::import_by_upload`).
    ByUpload,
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
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        stores.register("session", store);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stores, stop) = (Arc::clone(&stores), Arc::clone(&stop));
            thread::spawn(move || {
                let mut frames = Frames::new(device, queue, wgpu::TextureFormat::Rgba8Unorm);
                frames.import = match imports {
                    GpuImports::AsThePlatform => crate::renderer::import::import,
                    GpuImports::ByUpload => import_by_upload,
                };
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
        Some(Self {
            stores,
            stop,
            thread: Some(thread),
        })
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

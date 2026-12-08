//! The render thread's passes for tests outside the renderer (spec
//! rdp-h264-zero-copy, task 3.7): the graphics tap's differential test runs
//! against the real session pictures and read-backs where a GPU can build
//! them, as it runs against the CPU model everywhere.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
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
    /// After each pass: how many passes were done, and the surfaces whose
    /// 4:4:4 picture the session's picture holds (task 4.2 fix round).
    avc444: Arc<Passes>,
}

/// The passes of the render stand-in so far, and what the last left
/// ([`GpuServer::avc444_surfaces`]), with a condition to wait for the next.
type Passes = (Mutex<(u64, Vec<u16>)>, Condvar);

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
        stores.register(SESSION, store);
        let stop = Arc::new(AtomicBool::new(false));
        let avc444 = Arc::new((Mutex::new((0, Vec::new())), Condvar::new()));
        let thread = {
            let (stores, stop) = (Arc::clone(&stores), Arc::clone(&stop));
            let avc444 = Arc::clone(&avc444);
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
                    {
                        let (passes, cvar) = &*avc444;
                        let mut passes = passes.lock().unwrap_or_else(PoisonError::into_inner);
                        passes.0 += 1;
                        passes.1 = frames
                            .sessions
                            .get(SESSION)
                            .map_or_else(Vec::new, |session| {
                                session
                                    .picture
                                    .avc444_surfaces()
                                    .into_iter()
                                    .map(|surface| surface.0)
                                    .collect()
                            });
                        cvar.notify_all();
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
            avc444,
        }
    }

    /// The surfaces whose 4:4:4 picture the session's picture holds after
    /// a pass that started after this call (task 4.2 fix round).
    pub(crate) fn avc444_surfaces(&self) -> Vec<u16> {
        let (passes, cvar) = &*self.avc444;
        let mut state = passes.lock().unwrap_or_else(PoisonError::into_inner);
        let asked = state.0;
        self.stores.wake().notify();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while state.0 < asked + 2 {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "the render stand-in made no pass");
            state = cvar
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        state.1.clone()
    }
}

/// The name the stand-in registers its store under.
const SESSION: &str = "session";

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

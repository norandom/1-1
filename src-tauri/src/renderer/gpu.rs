//! The native layer's render thread (spec rdp-native-renderer, task 4.1).
//!
//! One thread per window. It waits on the layer's `Wake` signal, which the
//! layer rings on geometry changes, the view on changes of the visible
//! session, and every registered frame store on new damage. It keeps one
//! texture with the visible session's picture, uploads only the damaged
//! rectangle, clears the layer to the page's background, draws the picture
//! into the view's destination rectangle and presents only when something
//! changed. Failures it cannot recover from are reported once through
//! `on_failure`; the app then falls back to the canvas (task 6.1).
//!
//! A session with H.264 pictures has a picture texture of its own (spec
//! rdp-h264-zero-copy, task 3.4): every pass takes the pictures of every
//! session, visible or not, so no queue waits on a hidden session, and the
//! visible session is drawn from its own picture when it has one. Sessions
//! without pictures keep the shared texture.
//!
//! The same take serves the sessions' read-backs (task 3.5): a request is
//! taken before the session's update and answered from its picture after
//! it. When this thread ends, by any path, the stores' read-backs end too
//! (`RendererEnd`).
//!
//! A hardware decoder's surface (task 7.1) is imported and converted in the
//! pass that takes it, hidden sessions included, so no decoder waits for a
//! session to come on screen; one whose import fails is drawn from its
//! download, and the session's store hears of the failure. An imported
//! surface is held until the GPU has read it (task 8.3,
//! `import::Importer`): every pass first polls the device while such
//! surfaces are held, so they go back to their decoders even when nothing
//! else is submitted.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::display_path::*;
use super::import::Importer;
use super::native_layer::{Geometry, LayerTarget, SurfaceSource, Wake};
use super::session_picture::{
    self, Converters, GpuWait, Imports, ReadFailure, SessionPicture, SessionPictureError,
};
use super::shared_frame::{Damage, ReadBackError, ReadBackRequest, SharedFrame, Update};

/// A rectangle in floating point (CSS pixels or remote pixels).
#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// What the page shows where (task 4.2 sets it from `SessionCanvas`).
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    /// The session on screen; `None` draws only the background.
    pub session: Option<String>,
    /// Where the picture goes, in CSS pixels of the web view.
    pub dest: Rect,
    /// Which part of the remote desktop, in remote pixels.
    pub source: Rect,
    /// Linear filtering (fit mode); nearest otherwise.
    pub smooth: bool,
    /// The page's background behind the session, 0–255 RGB.
    pub background: [u8; 3],
}

/// The view, shared between the page's commands and the render thread.
pub struct RenderShared {
    view: Mutex<View>,
    in_force: Arc<DisplayPathState>,
    /// Frames presented per session, for the Performance HUD's FPS.
    presented: Mutex<std::collections::HashMap<String, u64>>,
}

impl RenderShared {
    pub fn new(in_force: Arc<DisplayPathState>) -> Arc<Self> {
        Arc::new(Self {
            view: Mutex::new(View::default()),
            in_force,
            presented: Mutex::default(),
        })
    }

    /// Replaces the view and wakes the render thread when it changed.
    pub fn set_view(&self, view: View) {
        let mut current = self.view.lock().unwrap();
        if *current != view {
            *current = view;
            drop(current);
            self.in_force.wake().notify();
        }
    }

    fn view(&self) -> View {
        self.view.lock().unwrap().clone()
    }

    fn count_present(&self, session: &str) {
        *self
            .presented
            .lock()
            .unwrap()
            .entry(session.to_owned())
            .or_default() += 1;
    }

    /// Frames presented for a session so far.
    pub fn presented(&self, session: &str) -> u64 {
        self.presented
            .lock()
            .unwrap()
            .get(session)
            .copied()
            .unwrap_or(0)
    }
}

/// The receipt time of the oldest damage uploaded but not yet presented, for
/// the time to the presented picture (spec rdp-h264-zero-copy, requirement
/// 9.1). A failed draw keeps it for the next present.
///
/// Not timed, because the time would be the window's or the user's, not the
/// picture's: damage pending when another session comes on screen (it
/// arrives with the whole picture), damage waiting when a present times out
/// because the window is not shown, and damage received while the window is
/// minimized (no size, so nothing is drawn or taken until it is restored).
#[derive(Debug, Default)]
struct PresentClock {
    state: ClockState,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ClockState {
    /// Nothing uploaded waits for a present.
    #[default]
    Idle,
    /// Uploaded damage waits; the oldest was received then.
    Waiting(Instant),
    /// The window had no size: the store kept the damage of that time, and
    /// its first upload or the first present after it is not timed.
    Hidden,
}

impl PresentClock {
    /// Damage received at `received` is in the texture now.
    fn uploaded(&mut self, received: Option<Instant>) {
        self.state = match (self.state, received) {
            (ClockState::Hidden, _) => ClockState::Idle,
            (ClockState::Waiting(kept), Some(new)) => ClockState::Waiting(kept.min(new)),
            (ClockState::Idle, Some(new)) => ClockState::Waiting(new),
            (state, None) => state,
        };
    }

    /// The waiting damage is not timed: another session came on screen, or a
    /// present timed out because the window is not shown.
    fn discard(&mut self) {
        self.state = ClockState::Idle;
    }

    /// The window has no size (minimized): nothing waiting is timed, nor
    /// the damage taken when it is restored.
    fn hidden(&mut self) {
        self.state = ClockState::Hidden;
    }

    /// A frame was presented: the receipt time it ends, if any.
    fn presented(&mut self) -> Option<Instant> {
        match std::mem::take(&mut self.state) {
            ClockState::Waiting(received) => Some(received),
            ClockState::Idle | ClockState::Hidden => None,
        }
    }
}

/// The page reports what it shows over the native layer (task 4.2): the
/// visible session and where, or `null` when no session is on screen.
#[tauri::command]
pub fn native_view(view: Option<View>, shared: tauri::State<'_, Arc<RenderShared>>) {
    shared.set_view(view.unwrap_or_default());
}

/// Frames the native layer presented for a session; the HUD's FPS on the
/// native path, where no frames reach the canvas.
#[tauri::command]
pub fn native_frames(session_id: String, shared: tauri::State<'_, Arc<RenderShared>>) -> u64 {
    shared.presented(&session_id)
}

/// Uniforms for `native_layer.wgsl`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// Normalized device coordinates: left, top, right, bottom.
    pub dst: [f32; 4],
    /// Texture coordinates: left, top, right, bottom.
    pub src: [f32; 4],
    pub smooth: bool,
}

impl Params {
    /// Maps the view onto the layer (`logical` CSS size) and the texture.
    pub fn new(view: &View, logical: (u32, u32), texture: (u32, u32)) -> Option<Self> {
        let (lw, lh) = (f64::from(logical.0), f64::from(logical.1));
        let (tw, th) = (f64::from(texture.0), f64::from(texture.1));
        let (d, s) = (view.dest, view.source);
        if lw <= 0.0 || lh <= 0.0 || tw <= 0.0 || th <= 0.0 || d.width <= 0.0 || d.height <= 0.0 {
            return None;
        }
        let ndc_x = |x: f64| (x / lw * 2.0 - 1.0) as f32;
        let ndc_y = |y: f64| (1.0 - y / lh * 2.0) as f32;
        Some(Self {
            dst: [
                ndc_x(d.x),
                ndc_y(d.y),
                ndc_x(d.x + d.width),
                ndc_y(d.y + d.height),
            ],
            src: [
                (s.x / tw) as f32,
                (s.y / th) as f32,
                ((s.x + s.width) / tw) as f32,
                ((s.y + s.height) / th) as f32,
            ],
            smooth: view.smooth,
        })
    }

    fn bytes(&self) -> [u8; 48] {
        let mut out = [0u8; 48];
        for (i, value) in self.dst.iter().chain(self.src.iter()).enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        out[32..36].copy_from_slice(&u32::from(self.smooth).to_le_bytes());
        out
    }
}

/// Starts the render thread for the layer.
pub fn spawn(
    target: LayerTarget,
    shared: Arc<RenderShared>,
    on_failure: Box<dyn Fn(String) + Send>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("native-render".into())
        .spawn(move || {
            // Whatever ends this thread, an error or a panic, ends the
            // stores' read-backs with it.
            let _ended = RendererEnd(Arc::clone(&shared.in_force));
            let result = Renderer::new(&target).and_then(|mut renderer| {
                // Connections from now on create hardware decoders on the
                // layer's adapter (spec rdp-h264-zero-copy, task 7.2).
                shared.in_force.publish_adapter(renderer.adapter);
                renderer.run(&target, &shared)
            });
            if let Err(error) = result {
                log::error!("Native layer failed: {error}");
                on_failure(error);
            }
        })
        .map(drop)
}

/// Held by the render thread: dropped when the thread ends by any path,
/// unwinding included, it ends the stores' read-backs
/// ([`DisplayPathState::renderer_ended`]), so no session waits for an answer
/// that cannot come.
struct RendererEnd(Arc<DisplayPathState>);

impl Drop for RendererEnd {
    fn drop(&mut self) {
        self.0.renderer_ended();
    }
}

/// The shared texture: the visible session's picture while that session has
/// no picture of its own.
struct SharedTexture {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    size: (u32, u32),
}

/// A session with H.264 pictures: its own picture, and its store, to notice
/// a store that replaced it under the same session id.
struct Session {
    /// While this lives, the store's allocation does too, so no other store
    /// can have its address.
    store: Weak<SharedFrame>,
    picture: SessionPicture,
}

impl Session {
    fn is_for(&self, store: &Arc<SharedFrame>) -> bool {
        std::ptr::eq(self.store.as_ptr(), Arc::as_ptr(store))
    }
}

/// The texture a pass leaves for the present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// Only the page's background: no session on screen, or its store is
    /// not registered.
    Background,
    /// The shared texture: a session without pictures.
    SharedTexture,
    /// The visible session's own picture.
    SessionPicture,
}

/// Whether a pass changed what a present shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Content {
    Unchanged,
    Changed,
}

/// What one pass over the sessions leaves for the present.
struct Pass {
    /// The visible session's store, for the count and the time of the
    /// present.
    store: Option<Arc<SharedFrame>>,
    shown: Shown,
    content: Content,
}

/// What a session's own picture took in a pass.
#[derive(Debug, Clone, Copy)]
struct Taken {
    received: Option<Instant>,
    content: Content,
}

impl Taken {
    fn of(update: &Update) -> Self {
        let changed = update.damage.is_some() || !update.pictures.is_empty();
        Self {
            received: update.received,
            content: if changed {
                Content::Changed
            } else {
                Content::Unchanged
            },
        }
    }
}

/// A session's picture that cannot take its update. It ends the native
/// layer, which moves every session to the canvas (design "Error
/// Handling").
#[derive(Debug)]
struct SessionFailure {
    session: String,
    error: SessionPictureError,
}

impl fmt::Display for SessionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the GPU picture of session {} failed: {}",
            self.session, self.error
        )
    }
}

/// Why a pass failed. It ends the native layer, as a session's failure does.
#[derive(Debug)]
enum PassFailure {
    /// A session's picture could not take its update.
    Session(SessionFailure),
    /// Polling the device for the imported pictures it finished reading
    /// panicked: the device is taken as lost (task 8.3,
    /// `Importer::release`).
    Release(String),
}

impl From<SessionFailure> for PassFailure {
    fn from(failure: SessionFailure) -> Self {
        Self::Session(failure)
    }
}

#[cfg(test)]
impl PassFailure {
    /// The session picture's error, for a failure of a session.
    fn session_error(&self) -> Option<&SessionPictureError> {
        match self {
            Self::Session(failure) => Some(&failure.error),
            Self::Release(_) => None,
        }
    }
}

impl fmt::Display for PassFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(failure) => failure.fmt(f),
            Self::Release(why) => write!(f, "the GPU device failed: {why}"),
        }
    }
}

/// What the render thread draws, apart from the window's surface: the shared
/// texture for sessions without pictures, one picture per session with H.264
/// pictures, and the pipeline that draws either into a target. It needs no
/// surface, so tests run it on a device of their own.
struct Frames {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    nearest: wgpu::Sampler,
    linear: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    shared: Option<SharedTexture>,
    /// The session the shared texture follows: filled with its whole frame
    /// when it came on screen, then with its damage. `None` while the
    /// visible session shows its own picture, so the shared texture is
    /// filled anew when a session shows through it again.
    shown: Option<String>,
    /// The visible session of the last pass.
    visible: Option<String>,
    /// Whether the visible session's own picture changed while the window
    /// had no size ([`Self::drain`]); the next pass presents it, untimed.
    unshown: Content,
    /// One of each for all sessions: each conversion writes its converter's
    /// uniforms and plane textures through the queue and submits before it
    /// returns, so no conversion sees another's. Each is made on the first
    /// picture that needs it, so a layer without H.264 pictures never builds
    /// a shader.
    converters: Converters,
    /// The sessions with pictures, by session id.
    sessions: HashMap<String, Session>,
    /// How a read-back waits for the GPU: [`session_picture::wait_for_gpu`];
    /// a seam for tests, which make it panic as a lost device does.
    wait_for_gpu: GpuWait,
    /// How decoders' surfaces are imported on this device, what was opened
    /// for them, and the imported ones the GPU may still read (task 8.3).
    /// The import is the platform's (`import::Opened::import`); a seam for
    /// tests, which import by upload where no platform can yet. The last
    /// field, so dropped after `queue`, whose drop waits for the GPU and runs
    /// the callbacks that drop the held pictures; what it opened keeps the
    /// device until it is closed (`import::dx12`).
    importer: Importer,
}

struct Renderer {
    surface: wgpu::Surface<'static>,
    format: wgpu::TextureFormat,
    frames: Frames,
    configured: Geometry,
    /// The adapter the device was made on, for the hardware decoders.
    adapter: RenderAdapter,
    /// Windows: `configure` reaches the DirectComposition visual, so it runs
    /// under the composition's lock and is committed (amendment 5a).
    #[cfg(windows)]
    composition: Option<Arc<super::native_layer::dcomp::Composition>>,
}

/// Consecutive failed frames before the layer gives up (design, errors).
const FAILURES_BEFORE_FALLBACK: u32 = 3;

impl Renderer {
    fn new(target: &LayerTarget) -> Result<Self, String> {
        let descriptor =
            super::display_path::instance_descriptor(super::display_path::layer_backends());
        // A match, not an `if let`: on Linux `Raw` is the only variant.
        let descriptor = match &target.surface {
            SurfaceSource::Raw(display, _) => {
                descriptor.with_display_handle(Box::new(LayerDisplay(*display)))
            }
            #[cfg(windows)]
            SurfaceSource::Composition(_) => descriptor,
            #[cfg(target_os = "macos")]
            SurfaceSource::Metal(_) => descriptor,
        };
        let instance = wgpu::Instance::new(descriptor);
        // SAFETY: the layer keeps the Wayland objects, the visual and the
        // Metal layer alive for the window's lifetime; wgpu takes its own
        // reference to the visual and to the Metal layer.
        let surface = unsafe {
            match &target.surface {
                SurfaceSource::Raw(display, window) => {
                    instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                        raw_display_handle: Some(*display),
                        raw_window_handle: *window,
                    })
                }
                #[cfg(windows)]
                SurfaceSource::Composition(composition) => instance.create_surface_unsafe(
                    wgpu::SurfaceTargetUnsafe::CompositionVisual(composition.visual()),
                ),
                #[cfg(target_os = "macos")]
                SurfaceSource::Metal(layer) => instance.create_surface_unsafe(
                    wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(layer.as_ptr()),
                ),
            }
        }
        .map_err(|e| format!("surface: {e}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .map_err(|_| "no GPU adapter for the layer")?;
        // On Windows NV12 textures, which the import of a hardware decoder's
        // pictures wraps (spec rdp-h264-zero-copy, task 8.3), where the
        // adapter has them; nothing else uses them.
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("native-layer"),
            required_features: super::import::features(&adapter),
            ..Default::default()
        }))
        .map_err(|e| format!("device: {e}"))?;
        device.on_uncaptured_error(Arc::new(|error| {
            log::error!("Native layer GPU error: {error}")
        }));
        let caps = surface.get_capabilities(&adapter);
        // Non-sRGB, as the canvas: remote bytes are shown as they are.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.first().copied())
            .ok_or("the surface offers no format")?;
        let identity = RenderAdapter::of(&adapter);
        log::info!(
            "Native layer renders with {} ({:?}, {format:?}; {identity:?})",
            adapter.get_info().name,
            adapter.get_info().backend
        );
        Ok(Self {
            surface,
            format,
            frames: Frames::new(device, queue, format),
            configured: Geometry::default(),
            adapter: identity,
            #[cfg(windows)]
            composition: match &target.surface {
                SurfaceSource::Composition(composition) => Some(Arc::clone(composition)),
                SurfaceSource::Raw(..) => None,
            },
        })
    }

    fn run(&mut self, target: &LayerTarget, shared: &RenderShared) -> Result<(), String> {
        let wake: &Wake = &target.wake;
        // For checking the fallback by hand: fail after this many frames.
        let mut fail_after: Option<u64> = std::env::var("ONE_ONE_RENDERER_FAIL_AFTER")
            .ok()
            .and_then(|value| value.parse().ok());
        let mut seen = 0;
        let mut failures = 0;
        let mut drawn_view: Option<View> = None;
        let mut clock = PresentClock::default();
        loop {
            seen = wake.wait(seen, Duration::from_secs(1));
            let geometry = *target.geometry.lock().unwrap();
            if geometry.buffer_width == 0 {
                clock.hidden();
                // Converting needs no surface: the sessions' pictures are
                // still taken, so their queues do not fill while minimized.
                self.frames
                    .drain(&shared.in_force)
                    .map_err(|failure| failure.to_string())?;
                continue;
            }
            let view = shared.view();
            let mut changed = geometry != self.configured || drawn_view.as_ref() != Some(&view);
            if geometry != self.configured {
                self.configure(geometry);
            }

            let pass = self
                .frames
                .pass(&shared.in_force, view.session.as_deref(), &mut clock)
                .map_err(|failure| failure.to_string())?;
            changed |= pass.content == Content::Changed;
            if !changed {
                continue;
            }

            match self.draw(&view, geometry, pass.shown) {
                Ok(()) => {
                    failures = 0;
                    if let Some(left) = fail_after.as_mut() {
                        if *left == 0 {
                            return Err("injected by ONE_ONE_RENDERER_FAIL_AFTER".into());
                        }
                        *left -= 1;
                    }
                    if let (Some(session), Some(store)) = (view.session.as_deref(), &pass.store) {
                        shared.count_present(session);
                        if let Some(received) = clock.presented() {
                            store.note_presented(received);
                        }
                    }
                    drawn_view = Some(view);
                }
                Err(NoFrame::Reconfigure) => {
                    self.configure(geometry);
                    drawn_view = None;
                    wake.notify();
                }
                Err(NoFrame::NotShown) => {
                    // The window is not shown; try again on the next change.
                    drawn_view = None;
                    clock.discard();
                }
                Err(error @ NoFrame::Failed) => {
                    failures += 1;
                    drawn_view = None;
                    log::warn!("Native layer frame failed ({failures}): {error}");
                    if failures >= FAILURES_BEFORE_FALLBACK {
                        return Err(error.to_string());
                    }
                }
            }
        }
    }

    fn configure(&mut self, geometry: Geometry) {
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: self.format,
            color_space: LAYER_COLOR_SPACE,
            width: geometry.buffer_width,
            height: geometry.buffer_height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
        };
        let configure = || self.surface.configure(&self.frames.device, &config);
        #[cfg(windows)]
        match &self.composition {
            Some(composition) => composition.apply(configure),
            None => configure(),
        }
        #[cfg(not(windows))]
        configure();
        self.configured = geometry;
    }

    fn draw(&mut self, view: &View, geometry: Geometry, shown: Shown) -> Result<(), NoFrame> {
        // A suboptimal texture is drawn as a good one; the next geometry
        // change configures the surface again.
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                return Err(NoFrame::Reconfigure);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Err(NoFrame::NotShown);
            }
            wgpu::CurrentSurfaceTexture::Validation => return Err(NoFrame::Failed),
        };
        let target = frame.texture.create_view(&Default::default());
        self.frames.draw(
            &target,
            view,
            (geometry.logical_width, geometry.logical_height),
            shown,
        );
        self.frames.queue.present(frame);
        Ok(())
    }
}

/// The surface gave no texture to draw into ([`Renderer::draw`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoFrame {
    /// Lost or outdated: configure the surface again and draw once more.
    Reconfigure,
    /// Timed out or occluded: the window is not shown.
    NotShown,
    /// wgpu reported an error to the uncaptured-error handler, which logs
    /// it; three in a row end the layer (wgpu 24 called this `Other`).
    Failed,
}

impl fmt::Display for NoFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Reconfigure => "the surface is lost or outdated",
            Self::NotShown => "the window is not shown",
            Self::Failed => {
                "acquiring a surface texture failed with an error; see the native layer GPU error"
            }
        })
    }
}

/// The layer's color space as wgpu 24 left it. On Metal 24 never set the
/// `CAMetalLayer`'s `colorspace` (nil: no color matching), which wgpu 31
/// calls `PassThrough`; its `Auto` would set sRGB there. Elsewhere `Auto`
/// gives sRGB, which 24 used too.
const LAYER_COLOR_SPACE: wgpu::SurfaceColorSpace = if cfg!(target_os = "macos") {
    wgpu::SurfaceColorSpace::PassThrough
} else {
    wgpu::SurfaceColorSpace::Auto
};

/// GDK's `wl_display`, given to wgpu when the instance is made: wgpu 31's GL
/// backend presents on Wayland only on the display it was made with (24 made
/// its EGL display again for the first Wayland window). Vulkan, DX12 and
/// Metal do not use it. Only Linux builds a [`SurfaceSource::Raw`].
#[derive(Debug)]
struct LayerDisplay(raw_window_handle::RawDisplayHandle);

// SAFETY: the handle names GDK's `wl_display`, which outlives the render
// thread and its wgpu instance, and libwayland's display may be used from any
// thread (the same reasoning as `LayerTarget`'s `Send`).
unsafe impl Send for LayerDisplay {}
// SAFETY: as for `Send`; the handle itself is never changed.
unsafe impl Sync for LayerDisplay {}

impl raw_window_handle::HasDisplayHandle for LayerDisplay {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        // SAFETY: the display stays valid while `self` lives (see `Send`).
        Ok(unsafe { raw_window_handle::DisplayHandle::borrow_raw(self.0) })
    }
}

impl Frames {
    fn new(device: wgpu::Device, queue: wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("native-layer"),
            source: wgpu::ShaderSource::Wgsl(include_str!("native_layer.wgsl").into()),
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty,
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("native-layer"),
            entries: &[
                entry(
                    0,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                entry(
                    1,
                    wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                ),
                entry(
                    2,
                    wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                ),
                entry(
                    3,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("native-layer"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("native-layer"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        let nearest = sampler(wgpu::FilterMode::Nearest);
        let linear = sampler(wgpu::FilterMode::Linear);
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("native-layer"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            device,
            queue,
            pipeline,
            layout,
            nearest,
            linear,
            uniforms,
            shared: None,
            shown: None,
            visible: None,
            unshown: Content::Unchanged,
            converters: Converters::default(),
            sessions: HashMap::new(),
            wait_for_gpu: session_picture::wait_for_gpu,
            importer: Importer::new(super::import::Opened::import),
        }
    }

    /// One pass for a shown window: takes the pictures of every session,
    /// then brings the visible session's texture up to date, and says what
    /// to present and whether it changed.
    ///
    /// The visible session shows its own picture when it has one. Otherwise
    /// it shows through the shared texture as before session pictures
    /// existed: its whole frame when it comes on screen, its damage after
    /// that. `clock` is told of a change of the visible session and of the
    /// visible session's uploads only; hidden sessions are never timed, nor
    /// what the visible session's picture took while the window had no size.
    ///
    /// # Errors
    ///
    /// A session's picture that cannot take its update, or a device lost
    /// while the pass let go of imported pictures.
    fn pass(
        &mut self,
        stores: &DisplayPathState,
        visible: Option<&str>,
        clock: &mut PresentClock,
    ) -> Result<Pass, PassFailure> {
        let mut content = Content::Unchanged;
        let switched = self.visible.as_deref() != visible;
        if switched {
            self.visible = visible.map(str::to_owned);
            clock.discard();
            content = Content::Changed;
        }
        // After a switch the session comes on screen whole anyway.
        let unshown = std::mem::replace(&mut self.unshown, Content::Unchanged);
        let taken = self.take_pictures(stores)?;
        let store = visible.and_then(|id| stores.get(id));
        if visible.is_some_and(|id| self.sessions.contains_key(id)) {
            self.shown = None;
            if let Some(taken) = taken
                && taken.content == Content::Changed
            {
                if !switched {
                    clock.uploaded(taken.received);
                }
                content = Content::Changed;
            }
            if unshown == Content::Changed {
                content = Content::Changed;
            }
            return Ok(Pass {
                store,
                shown: Shown::SessionPicture,
                content,
            });
        }
        if visible != self.shown.as_deref() {
            self.shown = visible.map(str::to_owned);
            if let Some(store) = &store {
                self.upload(&store.take_full());
                // Pending damage is part of the full picture now.
                let _ = store.take_damage();
            }
            content = Content::Changed;
        } else if let Some(store) = &store
            && let Some((damage, received)) = store.take_damage_received()
        {
            self.upload(&damage);
            clock.uploaded(received);
            content = Content::Changed;
        }
        let shown = match store {
            Some(_) => Shown::SharedTexture,
            None => Shown::Background,
        };
        Ok(Pass {
            store,
            shown,
            content,
        })
    }

    /// While the window has no size: the pictures of every session are
    /// taken, nothing else. The window keeps showing its last frame, so a
    /// change of the visible session's own picture is kept for the first
    /// pass after ([`Self::pass`]).
    ///
    /// # Errors
    ///
    /// As [`Self::pass`].
    fn drain(&mut self, stores: &DisplayPathState) -> Result<(), PassFailure> {
        if let Some(taken) = self.take_pictures(stores)?
            && taken.content == Content::Changed
        {
            self.unshown = Content::Changed;
        }
        Ok(())
    }

    /// Takes the pictures of every live session, visible or not: a session
    /// with a picture applies its next update; a session whose store queued
    /// its first pictures gets its picture, from its whole frame and that
    /// update; a session whose store is gone, or was replaced, loses its
    /// picture, and the layer lets go of a replaced store
    /// ([`SharedFrame::let_go`]: a read-back waiting on it ends, its queued
    /// pictures are dropped). Returns what the picture of the visible
    /// session (as the last pass set it) took.
    ///
    /// When a session's picture fails, the pass stops there: the sessions
    /// after it are not taken, and the layer ends. The render thread's end
    /// lets go of every store ([`DisplayPathState::renderer_ended`]), so
    /// their queued surfaces go back to their decoders then.
    ///
    /// A session's read-back (task 3.5) is taken before its update and
    /// answered after it, from its picture, so the answer shows every
    /// picture pushed before the request. Serving one blocks this thread
    /// for the copy; a device lost meanwhile fails the pass at once
    /// ([`Self::serve`]).
    ///
    /// First the imported pictures the GPU has finished reading go back to
    /// their decoders, and what was opened for decoder objects that are gone
    /// is forgotten (task 8.3, [`Importer::release`]); a device lost then
    /// fails the pass.
    fn take_pictures(&mut self, stores: &DisplayPathState) -> Result<Option<Taken>, PassFailure> {
        self.importer
            .release(&self.device)
            .map_err(PassFailure::Release)?;
        let live = stores.stores();
        self.sessions.retain(|id, session| {
            let kept = live
                .iter()
                .any(|(live_id, store)| live_id == id && session.is_for(store));
            if !kept && let Some(store) = session.store.upgrade() {
                store.let_go();
            }
            kept
        });
        let mut visible_taken = None;
        for (id, store) in live {
            let is_visible = self.visible.as_deref() == Some(id.as_str());
            // Dropped unanswered when this pass fails: then it answers that
            // nothing renders.
            let read_back = store.take_read_back();
            let failed = |error| SessionFailure {
                session: id.clone(),
                error,
            };
            let imports = Imports {
                importer: &self.importer,
                store: &store,
            };
            // The update's pictures, decoder surfaces among them, are dropped
            // at the end of each arm: a surface drawn from its download goes
            // back to its decoder in the pass that drew it, an imported one
            // once the GPU has read it (the importer holds it until then).
            let taken = match self.sessions.get_mut(&id) {
                Some(session) => {
                    let update = store.take_update();
                    session
                        .picture
                        .apply(
                            &self.device,
                            &self.queue,
                            &mut self.converters,
                            imports,
                            &update,
                        )
                        .map_err(failed)?;
                    Some(Taken::of(&update))
                }
                None if store.has_queued_pictures() => {
                    let full = store.take_full();
                    let update = store.take_update();
                    let picture = SessionPicture::start(
                        &self.device,
                        &self.queue,
                        &mut self.converters,
                        imports,
                        &full,
                        &update,
                    )
                    .map_err(failed)?;
                    let session = Session {
                        store: Arc::downgrade(&store),
                        picture,
                    };
                    self.sessions.insert(id.clone(), session);
                    Some(Taken::of(&update))
                }
                None => None,
            };
            if let Some(request) = read_back {
                self.serve(&id, request)?;
            }
            if is_visible {
                visible_taken = taken;
            }
        }
        Ok(visible_taken)
    }

    /// Answers `request` of session `id` from its picture (none:
    /// [`ReadBackError::NoPicture`]). A request whose waiter already gave up
    /// is dropped without a copy.
    ///
    /// # Errors
    ///
    /// The device was lost while the copy was awaited
    /// ([`SessionPictureError::DeviceLost`]). The request is answered with
    /// the reason first; the caller returns at once and the layer ends
    /// without using the device again.
    fn serve(&self, id: &str, request: ReadBackRequest<'_>) -> Result<(), SessionFailure> {
        if !request.is_awaited() {
            return Ok(());
        }
        let Some(session) = self.sessions.get(id) else {
            match request.avc444_surface() {
                Some(_) => request.answer_avc444(Err(ReadBackError::NoPicture)),
                None => request.answer(Err(ReadBackError::NoPicture)),
            }
            return Ok(());
        };
        // A 4:4:4 picture (task 4.2), or the pixels shown.
        let lost = match request.avc444_surface() {
            Some(surface) => {
                let read = session.picture.read_avc444(
                    &self.device,
                    &self.queue,
                    surface,
                    self.wait_for_gpu,
                );
                let (answer, lost) = answer_of(read);
                request.answer_avc444(
                    answer.and_then(|texels| texels.ok_or(ReadBackError::NoPicture)),
                );
                lost
            }
            None => {
                let read = session.picture.read(
                    &self.device,
                    &self.queue,
                    request.rects(),
                    self.wait_for_gpu,
                );
                let (answer, lost) = answer_of(read);
                request.answer(answer);
                lost
            }
        };
        match lost {
            Some(reason) => Err(SessionFailure {
                session: id.to_owned(),
                error: SessionPictureError::DeviceLost(reason),
            }),
            None => Ok(()),
        }
    }

    /// Clears `target` to the page's background, draws what the pass left
    /// into the view's destination (`logical` is the target's size in CSS
    /// pixels) and submits.
    fn draw(&self, target: &wgpu::TextureView, view: &View, logical: (u32, u32), shown: Shown) {
        let own;
        let texture = match shown {
            Shown::Background => None,
            Shown::SharedTexture => self
                .shared
                .as_ref()
                .map(|shared| (&shared.bind_group, shared.size)),
            Shown::SessionPicture => match self.visible_picture() {
                Some(picture) => {
                    own = self.bind(picture.texture());
                    Some((&own, picture.size()))
                }
                None => None,
            },
        };
        let [r, g, b] = view.background.map(|c| f64::from(c) / 255.0);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("native-layer"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a: 1.0 }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            let drawn = texture.and_then(|(bind_group, size)| {
                Some((bind_group, Params::new(view, logical, size)?))
            });
            if let Some((bind_group, params)) = drawn {
                self.queue.write_buffer(&self.uniforms, 0, &params.bytes());
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, bind_group, &[]);
                pass.draw(0..4, 0..1);
            }
        }
        self.queue.submit([encoder.finish()]);
    }

    fn visible_picture(&self) -> Option<&SessionPicture> {
        let id = self.visible.as_deref()?;
        self.sessions.get(id).map(|session| &session.picture)
    }

    /// Writes damaged pixels into the shared texture, recreating it for a
    /// full frame at a new size.
    fn upload(&mut self, damage: &Damage) {
        let size = (damage.frame_width, damage.frame_height);
        if size.0 == 0 || size.1 == 0 || damage.width == 0 || damage.height == 0 {
            return;
        }
        if self.shared.as_ref().is_none_or(|p| p.size != size) {
            if !damage.full {
                return; // A partial update for a texture that no longer matches.
            }
            self.shared = Some(self.create_shared(size));
        }
        let shared = self.shared.as_ref().expect("created above");
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &shared.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: damage.x,
                    y: damage.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &damage.data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(damage.width * 4),
                rows_per_image: Some(damage.height),
            },
            wgpu::Extent3d {
                width: damage.width,
                height: damage.height,
                depth_or_array_layers: 1,
            },
        );
    }

    fn create_shared(&self, size: (u32, u32)) -> SharedTexture {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("session-picture"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            // RENDER_ATTACHMENT: the YUV converter renders into it.
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let bind_group = self.bind(&texture);
        SharedTexture {
            texture,
            bind_group,
            size,
        }
    }

    /// The bind group that draws `texture` with the layer's pipeline.
    fn bind(&self, texture: &wgpu::Texture) -> wgpu::BindGroup {
        let view = texture.create_view(&Default::default());
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("session-picture"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.nearest),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.linear),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.uniforms.as_entire_binding(),
                },
            ],
        })
    }
}

impl Drop for Frames {
    /// Before the fields go, the queue among them: no submit may still wait
    /// for a decoder's fence that will not be signalled, since dropping the
    /// queue waits for the GPU without a bound (task 8.3,
    /// `Importer::unblock_waits`).
    fn drop(&mut self) {
        self.importer.unblock_waits();
    }
}

/// What a read-back from the GPU gives its waiter, and the reason when the
/// device was lost meanwhile (the pass then fails, and the layer ends).
fn answer_of<T>(read: Result<T, ReadFailure>) -> (Result<T, ReadBackError>, Option<String>) {
    match read {
        Ok(read) => (Ok(read), None),
        Err(ReadFailure::Refused(reason)) => (Err(ReadBackError::Gpu(reason)), None),
        Err(ReadFailure::DeviceLost(reason)) => {
            (Err(ReadBackError::Gpu(reason.clone())), Some(reason))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(dest: Rect, source: Rect) -> View {
        View {
            session: Some("s".into()),
            dest,
            source,
            smooth: false,
            background: [0, 0, 0],
        }
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_picture_filling_the_layer_spans_device_coordinates() {
        let p = Params::new(
            &view(rect(0.0, 0.0, 800.0, 600.0), rect(0.0, 0.0, 1600.0, 1200.0)),
            (800, 600),
            (1600, 1200),
        )
        .unwrap();
        assert_eq!(p.dst, [-1.0, 1.0, 1.0, -1.0]);
        assert_eq!(p.src, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn a_centered_fit_and_a_scrolled_native_view() {
        // Fit: 400x300 picture centred in 800x600, below a 50 px header.
        let fit = Params::new(
            &view(
                rect(200.0, 150.0, 400.0, 300.0),
                rect(0.0, 0.0, 1920.0, 1080.0),
            ),
            (800, 600),
            (1920, 1080),
        )
        .unwrap();
        assert_eq!(fit.dst, [-0.5, 0.5, 0.5, -0.5]);
        // Native, scrolled: the visible quarter of the desktop.
        let native = Params::new(
            &view(
                rect(0.0, 0.0, 800.0, 600.0),
                rect(960.0, 540.0, 960.0, 540.0),
            ),
            (800, 600),
            (1920, 1080),
        )
        .unwrap();
        assert_eq!(native.src, [0.5, 0.5, 1.0, 1.0]);
    }

    #[test]
    fn empty_or_degenerate_views_draw_nothing() {
        let v = view(rect(0.0, 0.0, 0.0, 10.0), rect(0.0, 0.0, 10.0, 10.0));
        assert!(Params::new(&v, (10, 10), (10, 10)).is_none());
        let v = view(rect(0.0, 0.0, 10.0, 10.0), rect(0.0, 0.0, 10.0, 10.0));
        assert!(Params::new(&v, (0, 10), (10, 10)).is_none());
        assert!(Params::new(&v, (10, 10), (0, 0)).is_none());
    }

    #[test]
    fn uniform_layout_matches_the_shader() {
        let p = Params {
            dst: [1.0, 2.0, 3.0, 4.0],
            src: [5.0, 6.0, 7.0, 8.0],
            smooth: true,
        };
        let bytes = p.bytes();
        assert_eq!(f32::from_le_bytes(bytes[0..4].try_into().unwrap()), 1.0);
        assert_eq!(f32::from_le_bytes(bytes[28..32].try_into().unwrap()), 8.0);
        assert_eq!(u32::from_le_bytes(bytes[32..36].try_into().unwrap()), 1);
    }

    // Spec rdp-h264-zero-copy 9.1: the clock stops at the present that
    // shows the oldest uploaded damage.
    #[test]
    fn the_clock_keeps_the_oldest_upload_until_a_present() {
        let mut clock = PresentClock::default();
        let early = Instant::now();
        let late = early + Duration::from_millis(1);
        clock.uploaded(Some(late));
        clock.uploaded(None);
        // A failed draw presents nothing; the next upload joins the wait.
        clock.uploaded(Some(early));
        assert_eq!(clock.presented(), Some(early));
        assert_eq!(clock.presented(), None, "one sample per wait");
        clock.uploaded(None);
        assert_eq!(clock.presented(), None, "damage without a receipt time");
    }

    // A minimized window has no size; the damage written meanwhile waited
    // on the window, not on the picture.
    #[test]
    fn damage_received_while_the_window_was_hidden_is_not_timed() {
        let mut clock = PresentClock::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        clock.uploaded(Some(at(0)));
        clock.hidden();
        clock.hidden();
        // Restored: the damage written while hidden comes up untimed.
        clock.uploaded(Some(at(1)));
        assert_eq!(clock.presented(), None);
        // The next upload is timed again.
        clock.uploaded(Some(at(2)));
        assert_eq!(clock.presented(), Some(at(2)));

        // Restored without damage written meanwhile: the first present ends
        // the hidden state.
        clock.hidden();
        assert_eq!(clock.presented(), None);
        clock.uploaded(Some(at(3)));
        assert_eq!(clock.presented(), Some(at(3)));
    }

    #[test]
    fn a_switch_of_session_drops_the_wait() {
        let mut clock = PresentClock::default();
        clock.uploaded(Some(Instant::now()));
        clock.discard();
        assert_eq!(clock.presented(), None);
    }

    #[test]
    fn setting_the_same_view_does_not_wake_the_render_thread() {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        let shared = RenderShared::new(Arc::clone(&stores));
        let start = stores.wake().wait(u64::MAX, Duration::ZERO);
        let v = view(rect(0.0, 0.0, 1.0, 1.0), rect(0.0, 0.0, 1.0, 1.0));
        shared.set_view(v.clone());
        let after_first = stores.wake().wait(u64::MAX, Duration::ZERO);
        assert_eq!(after_first, start + 1);
        shared.set_view(v);
        assert_eq!(stores.wake().wait(u64::MAX, Duration::ZERO), after_first);
    }
}

#[cfg(test)]
mod frames_tests;

#[cfg(test)]
pub(crate) mod stand_in;

//! Which path shows the remote picture: the native GPU layer or the web
//! canvas (spec rdp-native-renderer, requirement 1).
//!
//! The choice is a pure function of facts collected at startup, so every
//! fallback reason is tested without a GPU or a window. The canvas is always
//! possible; the native layer only where every fact allows it.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, Weak},
};

use serde::Serialize;

use super::native_layer::Wake;
use super::shared_frame::SharedFrame;

/// The environment variable that overrides the automatic choice.
pub const RENDERER_ENV: &str = "ONE_ONE_RENDERER";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Path {
    Native,
    Canvas,
}

/// `ONE_ONE_RENDERER`: unset chooses automatically, `canvas` forces the
/// canvas, `native` tries the native layer and falls back only on failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Override {
    Auto,
    Canvas,
    Native,
}

impl Override {
    /// Parses the variable; an unknown value is ignored with a warning.
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            None | Some("") | Some("auto") => Self::Auto,
            Some("canvas") => Self::Canvas,
            Some("native") => Self::Native,
            Some(other) => {
                log::warn!(
                    "{RENDERER_ENV}={other} is not canvas, native or auto; choosing automatically"
                );
                Self::Auto
            }
        }
    }

    /// `ONE_ONE_RENDERER` when set (for testing), otherwise the Settings
    /// choice.
    pub fn from_env_or(setting: &str) -> Self {
        match std::env::var(RENDERER_ENV) {
            Ok(value) if !value.trim().is_empty() => Self::parse(Some(&value)),
            _ => Self::parse(Some(setting)),
        }
    }
}

/// Where 1-1 runs. The native layer exists for Linux Wayland, for Windows
/// (DirectComposition, amendment 5a) and, by choice only, for macOS (Metal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Windows,
    MacOs,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Other
        }
    }
}

/// The kind of display GDK opened (Linux only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Display {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "Linux only"))]
    Wayland,
    /// An X11 session, or XWayland through `GDK_BACKEND=x11`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "Linux only"))]
    X11,
    Other,
}

/// Why the GPU part could not be set up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuFailure {
    NoAdapter,
}

/// What startup learned. `gpu` is `None` while the GPU has not been tried,
/// which happens only when an earlier fact already rules the layer out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub requested: Override,
    pub platform: Platform,
    /// Linux only; ignored elsewhere.
    pub display: Display,
    /// The first required Wayland global the compositor does not advertise.
    pub missing_interface: Option<&'static str>,
    pub gpu: Option<Result<(), GpuFailure>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    Available,
    ForcedNative,
    ForcedCanvas,
    /// Neither Linux, Windows nor macOS.
    UnsupportedPlatform,
    X11Display,
    OtherDisplay,
    MissingWaylandInterface(&'static str),
    NoAdapter,
    /// Windows: the DirectComposition device or target for the main window
    /// could not be created.
    #[cfg_attr(not(windows), allow(dead_code, reason = "Windows only"))]
    CompositionFailed(String),
    SurfaceFailed(String),
    /// Set when the layer fails while sessions run (requirement 1.3).
    RuntimeFailure(String),
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Available => write!(f, "native layer available"),
            Self::ForcedNative => write!(f, "native layer chosen in Settings or {RENDERER_ENV}"),
            Self::ForcedCanvas => write!(f, "canvas chosen in Settings or {RENDERER_ENV}"),
            Self::UnsupportedPlatform => {
                write!(
                    f,
                    "the native layer exists on Linux, Windows and macOS only"
                )
            }
            Self::CompositionFailed(error) => write!(f, "DirectComposition failed: {error}"),
            Self::X11Display => write!(f, "X11 or XWayland display"),
            Self::OtherDisplay => write!(f, "not a Wayland display"),
            Self::MissingWaylandInterface(name) => write!(f, "the compositor lacks {name}"),
            Self::NoAdapter => write!(f, "no usable GPU adapter"),
            Self::SurfaceFailed(error) => write!(f, "GPU surface failed: {error}"),
            Self::RuntimeFailure(error) => write!(f, "native layer failed: {error}"),
        }
    }
}

/// Whether the GPU should be tried at all: everything else allows the layer.
pub fn worth_trying_gpu(facts: &Facts) -> bool {
    precondition(facts).is_none()
}

/// Facts that rule the layer out before the GPU is touched.
fn precondition(facts: &Facts) -> Option<Reason> {
    if facts.requested == Override::Canvas {
        return Some(Reason::ForcedCanvas);
    }
    match facts.platform {
        Platform::Other => Some(Reason::UnsupportedPlatform),
        // Every Windows 10 and 11 has DirectComposition; what can fail is
        // found when the layer is built (CompositionFailed, SurfaceFailed).
        Platform::Windows => None,
        // The layer is built and its surface checked later, as on Windows.
        // Automatic since 22 November 2026 (maintainer: measured on the Mac).
        Platform::MacOs => None,
        Platform::Linux => {
            match facts.display {
                Display::Wayland => {}
                Display::X11 => return Some(Reason::X11Display),
                Display::Other => return Some(Reason::OtherDisplay),
            }
            // Any Wayland compositor that offers the interfaces: verified on
            // Hyprland and KDE (KWin); a failure falls back to the canvas
            // (maintainer decision, 22 November 2026).
            facts.missing_interface.map(Reason::MissingWaylandInterface)
        }
    }
}

/// The display path for these facts, and why.
pub fn choose(facts: &Facts) -> (Path, Reason) {
    if let Some(reason) = precondition(facts) {
        return (Path::Canvas, reason);
    }
    match &facts.gpu {
        Some(Ok(())) if facts.requested == Override::Native => (Path::Native, Reason::ForcedNative),
        Some(Ok(())) => (Path::Native, Reason::Available),
        Some(Err(GpuFailure::NoAdapter)) => (Path::Canvas, Reason::NoAdapter),
        None => (
            Path::Canvas,
            Reason::SurfaceFailed("the GPU was not tried".into()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wayland() -> Facts {
        Facts {
            requested: Override::Auto,
            platform: Platform::Linux,
            display: Display::Wayland,
            missing_interface: None,
            gpu: Some(Ok(())),
        }
    }

    /// What `decide` collects on Windows: no display or compositor facts.
    fn windows() -> Facts {
        Facts {
            requested: Override::Auto,
            platform: Platform::Windows,
            display: Display::Other,
            missing_interface: None,
            gpu: Some(Ok(())),
        }
    }

    #[test]
    fn a_wayland_session_with_a_gpu_gets_the_native_layer() {
        assert_eq!(choose(&wayland()), (Path::Native, Reason::Available));
        assert!(worth_trying_gpu(&wayland()));
    }

    /// Amendment 5a: Automatic chooses the layer on Windows, where the Linux
    /// display and compositor facts do not apply.
    #[test]
    fn windows_with_a_gpu_gets_the_native_layer_automatically() {
        assert!(worth_trying_gpu(&windows()));
        assert_eq!(choose(&windows()), (Path::Native, Reason::Available));
        assert_eq!(
            choose(&Facts {
                requested: Override::Native,
                ..windows()
            }),
            (Path::Native, Reason::ForcedNative)
        );
    }

    /// On macOS, as on Windows, Automatic chooses the layer (22 November
    /// 2026; it was by choice only until the canvas was measured there).
    #[test]
    fn macos_gets_the_native_layer_automatically() {
        let macos = Facts {
            platform: Platform::MacOs,
            ..windows()
        };
        assert!(worth_trying_gpu(&macos));
        assert_eq!(choose(&macos), (Path::Native, Reason::Available));
        assert_eq!(
            choose(&Facts {
                gpu: Some(Err(GpuFailure::NoAdapter)),
                ..macos
            }),
            (Path::Canvas, Reason::NoAdapter)
        );
    }

    #[test]
    fn windows_falls_back_to_the_canvas() {
        let forced = Facts {
            requested: Override::Canvas,
            ..windows()
        };
        assert!(!worth_trying_gpu(&forced));
        assert_eq!(choose(&forced), (Path::Canvas, Reason::ForcedCanvas));
        assert_eq!(
            choose(&Facts {
                gpu: Some(Err(GpuFailure::NoAdapter)),
                ..windows()
            }),
            (Path::Canvas, Reason::NoAdapter)
        );
    }

    #[test]
    fn every_fallback_reason_chooses_the_canvas() {
        let cases = [
            (
                Facts {
                    requested: Override::Canvas,
                    ..wayland()
                },
                Reason::ForcedCanvas,
            ),
            (
                Facts {
                    platform: Platform::Other,
                    ..wayland()
                },
                Reason::UnsupportedPlatform,
            ),
            (
                Facts {
                    display: Display::X11,
                    ..wayland()
                },
                Reason::X11Display,
            ),
            (
                Facts {
                    display: Display::Other,
                    ..wayland()
                },
                Reason::OtherDisplay,
            ),
            (
                Facts {
                    missing_interface: Some("wl_subcompositor"),
                    ..wayland()
                },
                Reason::MissingWaylandInterface("wl_subcompositor"),
            ),
            (
                Facts {
                    gpu: Some(Err(GpuFailure::NoAdapter)),
                    ..wayland()
                },
                Reason::NoAdapter,
            ),
            (
                Facts {
                    gpu: None,
                    ..wayland()
                },
                Reason::SurfaceFailed("the GPU was not tried".into()),
            ),
        ];
        for (facts, reason) in cases {
            assert_eq!(choose(&facts), (Path::Canvas, reason), "{facts:?}");
        }
    }

    #[test]
    fn the_gpu_is_not_tried_when_an_earlier_fact_rules_the_layer_out() {
        for facts in [
            Facts {
                requested: Override::Canvas,
                ..wayland()
            },
            Facts {
                platform: Platform::Other,
                ..wayland()
            },
            Facts {
                display: Display::X11,
                ..wayland()
            },
            Facts {
                missing_interface: Some("wl_compositor"),
                ..wayland()
            },
        ] {
            assert!(!worth_trying_gpu(&facts), "{facts:?}");
        }
    }

    #[test]
    fn forcing_native_still_falls_back_on_failure() {
        let forced = Facts {
            requested: Override::Native,
            ..wayland()
        };
        assert_eq!(choose(&forced), (Path::Native, Reason::ForcedNative));
        assert_eq!(
            choose(&Facts {
                display: Display::X11,
                ..forced.clone()
            }),
            (Path::Canvas, Reason::X11Display)
        );
        assert_eq!(
            choose(&Facts {
                gpu: Some(Err(GpuFailure::NoAdapter)),
                ..forced
            }),
            (Path::Canvas, Reason::NoAdapter)
        );
    }

    #[test]
    fn the_override_variable() {
        assert_eq!(Override::parse(None), Override::Auto);
        assert_eq!(Override::parse(Some("")), Override::Auto);
        assert_eq!(Override::parse(Some("auto")), Override::Auto);
        assert_eq!(Override::parse(Some("canvas")), Override::Canvas);
        assert_eq!(Override::parse(Some(" Native ")), Override::Native);
        assert_eq!(Override::parse(Some("gpu")), Override::Auto);
    }

    #[test]
    fn reasons_read_as_text_for_the_hud_and_log() {
        assert_eq!(Reason::X11Display.to_string(), "X11 or XWayland display");
        assert_eq!(
            Reason::MissingWaylandInterface("wl_subcompositor").to_string(),
            "the compositor lacks wl_subcompositor"
        );
        assert_eq!(
            serde_json::to_value(Path::Native).unwrap(),
            serde_json::json!("native")
        );
    }

    #[test]
    fn a_store_lives_as_long_as_its_session() {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        let store = SharedFrame::new(2, 2);
        stores.register("a", &store);
        assert!(Arc::ptr_eq(&stores.get("a").unwrap(), &store));
        assert!(stores.get("b").is_none());
        let seen = stores.wake().wait(u64::MAX, std::time::Duration::ZERO);
        store.mark_dirty();
        assert_eq!(
            stores.wake().wait(seen, std::time::Duration::from_secs(5)),
            seen + 1,
            "a change in a registered store wakes the render thread"
        );
        drop(store);
        assert!(stores.get("a").is_none(), "the session ended");
    }

    #[test]
    fn stores_lists_every_live_session_until_the_canvas_takes_over() {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        let (a, b) = (SharedFrame::new(1, 1), SharedFrame::new(1, 1));
        stores.register("a", &a);
        stores.register("b", &b);
        stores.register("gone", &SharedFrame::new(1, 1));
        let mut listed = stores.stores();
        listed.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            listed.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            ["a", "b"],
            "a closed session is not listed"
        );
        assert!(Arc::ptr_eq(&listed[0].1, &a) && Arc::ptr_eq(&listed[1].1, &b));
        drop(listed);
        stores.fall_back(Reason::RuntimeFailure("lost device".into()));
        assert!(stores.stores().is_empty());
    }

    // Spec rdp-h264-zero-copy, task 7.2: the render thread publishes the
    // layer's adapter once its device is made; a connection reads it with
    // the path. Before that, after a fallback to the canvas and after the
    // render thread ended, no adapter renders the layer.
    #[test]
    fn the_adapter_is_known_from_the_layers_device_until_the_layer_ends() {
        let not_yet = |path| Showing {
            path,
            adapter: RenderAdapter::NotYet,
        };
        for end in [
            |stores: &DisplayPathState| stores.fall_back(Reason::RuntimeFailure("lost".into())),
            |stores: &DisplayPathState| stores.renderer_ended(),
        ] {
            let stores = DisplayPathState::new(Path::Native, Reason::Available);
            assert_eq!(stores.showing(), not_yet(Path::Native), "no device yet");
            stores.publish_adapter(RenderAdapter::Unnamed);
            assert_eq!(
                stores.showing(),
                Showing {
                    path: Path::Native,
                    adapter: RenderAdapter::Unnamed,
                }
            );
            end(&stores);
            assert_eq!(stores.showing().adapter, RenderAdapter::NotYet);
        }
        let canvas = DisplayPathState::new(Path::Canvas, Reason::ForcedCanvas);
        assert_eq!(canvas.showing(), not_yet(Path::Canvas));
    }

    // Task 7.2: on Windows the layer's adapter is named by its LUID, read
    // through the hal; the same adapter reads the same LUID, and each
    // adapter of the system reads its own. Elsewhere it is not named yet.
    // Skips without an adapter.
    #[test]
    fn the_layers_adapter_is_named_by_its_luid_on_windows() {
        let instance = wgpu::Instance::new(instance_descriptor(layer_backends()));
        let adapters = pollster::block_on(instance.enumerate_adapters(layer_backends()));
        if adapters.is_empty() {
            eprintln!("skipped: no adapter for the layer's backends");
            return;
        }
        let names: Vec<RenderAdapter> = adapters.iter().map(RenderAdapter::of).collect();
        for (adapter, name) in adapters.iter().zip(&names) {
            eprintln!("GPU: {} -> {name:?}", adapter.get_info().name);
            assert_eq!(RenderAdapter::of(adapter), *name, "read twice");
            #[cfg(windows)]
            assert!(matches!(name, RenderAdapter::Luid(_)), "{name:?}");
            #[cfg(not(windows))]
            assert_eq!(*name, RenderAdapter::Unnamed);
        }
        #[cfg(windows)]
        for (i, a) in names.iter().enumerate() {
            for b in &names[i + 1..] {
                assert_ne!(a, b, "two adapters, two LUIDs");
            }
        }
    }

    #[test]
    fn closed_sessions_are_pruned_when_another_registers() {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        stores.register("a", &SharedFrame::new(1, 1));
        let b = SharedFrame::new(1, 1);
        stores.register("b", &b);
        assert_eq!(stores.in_force.lock().unwrap().1.as_ref().unwrap().len(), 1);
    }

    /// Two registered sessions with decoder surfaces queued, the pictures to
    /// see released.
    fn queued_surfaces(
        stores: &DisplayPathState,
    ) -> (
        [Arc<SharedFrame>; 2],
        Vec<std::sync::Weak<crate::renderer::picture::Picture>>,
    ) {
        use crate::renderer::session_picture::testing::{
            FakeSurface, Step, Writer, i420, nv12, surface_op, surface_rect,
        };
        let sessions = [SharedFrame::new(8, 8), SharedFrame::new(8, 8)];
        let mut queued = Vec::new();
        for (id, store) in ["a", "b"].iter().zip(&sessions) {
            assert!(stores.register(id, store));
            let steps = (1..=3)
                .map(|seed| {
                    let op = surface_op(
                        FakeSurface::new(nv12(&i420(8, 8, seed))),
                        (0, 0),
                        &[surface_rect(0, 0, 8, 8)],
                    );
                    queued.push(Arc::downgrade(
                        &crate::renderer::session_picture::testing::avc420(&op).picture,
                    ));
                    Step::Picture(op)
                })
                .collect();
            Writer::new(8, 8).section(&[store], steps);
            assert!(store.has_queued_pictures());
        }
        (sessions, queued)
    }

    /// Task 7.1 review: the fallback to the canvas lets go of the layer's
    /// stores; their queued decoder surfaces go back to their decoders at
    /// once, not when the sessions end.
    #[test]
    fn the_fallback_releases_queued_surfaces() {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        let (sessions, queued) = queued_surfaces(&stores);
        stores.fall_back(Reason::RuntimeFailure("lost device".into()));
        assert!(queued.iter().all(|picture| picture.upgrade().is_none()));
        assert!(sessions.iter().all(|store| !store.has_queued_pictures()));
    }

    /// Task 7.1 review: so does the end of the render thread, by any path
    /// (a failed pass leaves the sessions after the failing one untaken).
    #[test]
    fn the_end_of_the_renderer_releases_queued_surfaces() {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        let (sessions, queued) = queued_surfaces(&stores);
        stores.renderer_ended();
        assert!(queued.iter().all(|picture| picture.upgrade().is_none()));
        assert!(sessions.iter().all(|store| !store.has_queued_pictures()));
    }
}

/// The GPU adapter that renders the native layer, as a platform's hardware
/// H.264 decoder needs to know it (spec rdp-h264-zero-copy, task 7.2): the
/// decoder makes its pictures on that adapter, because a picture can be
/// imported only on the adapter that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderAdapter {
    /// No adapter renders the layer: the render thread has not made its
    /// device yet, the canvas shows the sessions, or the layer ended.
    NotYet,
    /// The layer renders on an adapter this platform does not name yet:
    /// macOS and Linux until tasks 9.2 and 10.1 decide what names it (a
    /// Metal device's registry id; a DRM render node or the Vulkan device's
    /// ids), and Windows when the adapter's LUID could not be read.
    Unnamed,
    /// Windows: the DXGI adapter's locally unique identifier, by which the
    /// decoder's D3D11 device is made on the same adapter (task 8.2).
    #[cfg(windows)]
    Luid(AdapterLuid),
}

impl RenderAdapter {
    /// The identity of `adapter`, the layer's: its LUID on Windows, read
    /// through the hal (wgpu's adapter info has none); unnamed elsewhere.
    pub fn of(adapter: &wgpu::Adapter) -> Self {
        #[cfg(windows)]
        {
            super::import::dx12::adapter_luid(adapter).map_or(Self::Unnamed, Self::Luid)
        }
        #[cfg(not(windows))]
        {
            let _ = adapter;
            Self::Unnamed
        }
    }
}

/// A DXGI adapter's LUID (`DXGI_ADAPTER_DESC2::AdapterLuid`), as its two
/// parts: unique among the adapters until the system restarts.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterLuid {
    pub low: u32,
    pub high: i32,
}

/// What shows the sessions now, as a connection reads it when it starts
/// (spec rdp-h264-zero-copy, task 7.2): the path, and the adapter that
/// renders the native layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Showing {
    pub path: Path,
    pub adapter: RenderAdapter,
}

/// The path in force, shared with the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayPathInfo {
    pub path: Path,
    pub reason: String,
}

/// App state: the path in force and why (spec rdp-native-renderer, task 2.1);
/// on the layer, its sessions' weak frame stores, taken under the fallback's lock.
pub struct DisplayPathState {
    in_force: Mutex<(Reason, Option<Stores>)>,
    /// The render thread's signal; every registered store rings it.
    wake: Arc<Wake>,
    /// The adapter the layer renders with, once its device is made (spec
    /// rdp-h264-zero-copy, task 7.2).
    adapter: Mutex<RenderAdapter>,
}

type Stores = HashMap<String, Weak<SharedFrame>>;

/// Emitted when the path changes while the app runs.
pub const DISPLAY_PATH_EVENT: &str = "display-path";

impl DisplayPathState {
    pub fn new(path: Path, reason: Reason) -> Arc<Self> {
        Arc::new(Self {
            in_force: Mutex::new((reason, (path == Path::Native).then(HashMap::new))),
            wake: Arc::default(),
            adapter: Mutex::new(RenderAdapter::NotYet),
        })
    }

    /// Render thread: the layer's device is made on `adapter` (spec
    /// rdp-h264-zero-copy, task 7.2); connections that start from now on
    /// create a hardware decoder for it. A connection that started before
    /// saw [`RenderAdapter::NotYet`] and tried none.
    pub fn publish_adapter(&self, adapter: RenderAdapter) {
        *self.lock_adapter() = adapter;
    }

    /// What shows the sessions now, for a connection that starts.
    pub fn showing(&self) -> Showing {
        Showing {
            path: self.path(),
            adapter: *self.lock_adapter(),
        }
    }

    /// The adapter's lock; a poisoned one still holds a whole value.
    fn lock_adapter(&self) -> std::sync::MutexGuard<'_, RenderAdapter> {
        self.adapter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn info(&self) -> DisplayPathInfo {
        let guard = self.in_force.lock().unwrap();
        DisplayPathInfo {
            path: if guard.1.is_some() {
                Path::Native
            } else {
                Path::Canvas
            },
            reason: guard.0.to_string(),
        }
    }

    pub fn path(&self) -> Path {
        self.info().path
    }

    /// Records a fallback after startup (the layer could not be built, or
    /// failed while running); the layer lets go of its stores
    /// ([`SharedFrame::let_go`]): their read-backs end (the canvas reads
    /// nothing back) and their queued pictures, decoder surfaces among them,
    /// are dropped. No adapter renders the sessions from now on.
    pub fn fall_back(&self, reason: Reason) {
        self.publish_adapter(RenderAdapter::NotYet);
        let left = std::mem::replace(&mut *self.in_force.lock().unwrap(), (reason, None)).1;
        // A store registered from now on is refused; one of `left` that
        // files from now on sees the ended wake.
        self.wake.end();
        let_go(
            left.into_iter()
                .flat_map(HashMap::into_values)
                .filter_map(|store| store.upgrade()),
        );
    }

    /// Takes a session's store for the layer; false once the canvas is in force.
    pub fn register(&self, id: &str, store: &Arc<SharedFrame>) -> bool {
        let Some(stores) = &mut self.in_force.lock().unwrap().1 else {
            return false;
        };
        store.set_wake(Arc::clone(&self.wake));
        stores.retain(|_, weak| weak.strong_count() > 0);
        stores.insert(id.to_owned(), Arc::downgrade(store));
        true
    }

    /// The live store of a session, if it is still open and on the layer.
    pub fn get(&self, id: &str) -> Option<Arc<SharedFrame>> {
        self.in_force.lock().unwrap().1.as_ref()?.get(id)?.upgrade()
    }

    /// The live stores of every session on the layer, in no order; none
    /// once the canvas is in force. The render thread takes the pictures of
    /// hidden sessions too (spec rdp-h264-zero-copy, task 3.4).
    pub fn stores(&self) -> Vec<(String, Arc<SharedFrame>)> {
        live_stores(&self.in_force.lock().expect("display path lock poisoned").1)
    }

    /// The signal the render thread waits on.
    pub fn wake(&self) -> Arc<Wake> {
        Arc::clone(&self.wake)
    }

    /// The render thread ended, by any path, a failed pass included:
    /// nothing takes from the stores any more (spec rdp-h264-zero-copy,
    /// tasks 3.5 and 7.1). The layer lets go of them
    /// ([`SharedFrame::let_go`]): a waiting read-back fails at once, and so
    /// does every later one, of these stores and of stores registered from
    /// now on; their queued pictures, decoder surfaces among them, are
    /// dropped, those of sessions a failed pass never reached too. No
    /// adapter renders the layer from now on.
    ///
    /// Runs while the render thread unwinds, so a poisoned lock is not a
    /// panic here: the stores then are not reached, and their waits end at
    /// their own bound.
    pub fn renderer_ended(&self) {
        self.publish_adapter(RenderAdapter::NotYet);
        // The wake first: a store registered after the list is taken sees it
        // ended.
        self.wake.end();
        let live = match self.in_force.lock() {
            Ok(in_force) => live_stores(&in_force.1),
            Err(_) => Vec::new(),
        };
        let_go(live.into_iter().map(|(_, store)| store));
    }
}

/// The live stores of `stores`, with their session ids.
fn live_stores(stores: &Option<Stores>) -> Vec<(String, Arc<SharedFrame>)> {
    stores
        .iter()
        .flatten()
        .filter_map(|(id, store)| Some((id.clone(), store.upgrade()?)))
        .collect()
}

/// Lets go of `stores` ([`SharedFrame::let_go`]). The wake they share must
/// have ended before: a store that files a read-back later sees that, so no
/// request is missed.
fn let_go(stores: impl IntoIterator<Item = Arc<SharedFrame>>) {
    for store in stores {
        store.let_go();
    }
}

/// The native layer failed while the app runs (requirement 1.3): record it,
/// tell the page, and move every session to the canvas without dropping it.
pub fn runtime_fallback(app: &tauri::AppHandle, error: String) {
    use tauri::{Emitter, Manager};
    log::warn!("Native layer failed, switching to the web canvas: {error}");
    let state = app.state::<Arc<DisplayPathState>>();
    state.fall_back(Reason::RuntimeFailure(error));
    let _ = app.emit(DISPLAY_PATH_EVENT, state.info());
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let sessions = app.state::<crate::rdp::session::SessionManager>();
        let told = sessions.use_canvas_everywhere().await;
        log::info!("{told} session(s) moved to the web canvas");
    });
}

#[tauri::command]
pub fn get_display_path(state: tauri::State<'_, Arc<DisplayPathState>>) -> DisplayPathInfo {
    state.info()
}

/// Collects the startup facts and chooses the path. Runs before the main
/// window exists: the window is transparent only on the native path.
pub fn decide(setting: &str) -> (Path, Reason) {
    let mut facts = Facts {
        requested: Override::from_env_or(setting),
        platform: Platform::current(),
        display: Display::Other,
        missing_interface: None,
        gpu: None,
    };
    #[cfg(target_os = "linux")]
    linux::collect(&mut facts);
    if worth_trying_gpu(&facts) {
        facts.gpu = Some(try_gpu());
    }
    let (path, reason) = choose(&facts);
    log::info!("Remote picture: {path:?} path ({reason})");
    (path, reason)
}

/// The wgpu backends the layer uses: Vulkan (or GL) on Wayland, DX12 for a
/// DirectComposition visual on Windows, Metal on macOS.
pub fn layer_backends() -> wgpu::Backends {
    if cfg!(windows) {
        wgpu::Backends::DX12
    } else if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN | wgpu::Backends::GL
    }
}

/// The instance options of the layer and of the GPU tests: `backends`, no
/// display handle, and FXC for DX12 shaders as in wgpu 24. wgpu 31's default
/// compiler (`Auto`) loads a `dxcompiler.dll` found on the DLL search path,
/// PATH included, and fails the DX12 instance when that DLL cannot make a
/// compiler. Likewise without wgpu 31's validation of indirect draws, on in
/// every build by default: each device would compile its pipelines, and the
/// layer draws nothing indirect.
pub fn instance_descriptor(backends: wgpu::Backends) -> wgpu::InstanceDescriptor {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = backends;
    descriptor.flags = wgpu::InstanceFlags::from_build_config()
        .difference(wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL);
    descriptor.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    descriptor
}

/// An adapter exists. The surface itself is checked when the layer is built
/// (spec task 3.1); a failure there falls back like a runtime failure.
fn try_gpu() -> Result<(), GpuFailure> {
    let instance = wgpu::Instance::new(instance_descriptor(layer_backends()));
    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        ..Default::default()
    }))
    .map(drop)
    .map_err(|_| GpuFailure::NoAdapter)
}

#[cfg(target_os = "linux")]
mod linux {
    use gtk::glib::translate::ToGlibPtr;
    use gtk::prelude::*;
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

    use super::{Display, Facts};

    /// Globals the layer needs from the compositor.
    const REQUIRED: [&str; 2] = ["wl_compositor", "wl_subcompositor"];

    struct Registry;
    impl Dispatch<WlRegistry, GlobalListContents> for Registry {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    pub(super) fn collect(facts: &mut Facts) {
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let kind = display.type_().name();
        facts.display = if kind.contains("Wayland") {
            Display::Wayland
        } else if kind.contains("X11") {
            Display::X11
        } else {
            Display::Other
        };
        if facts.display != Display::Wayland {
            return;
        }
        // SAFETY: GDK owns the wl_display for the app's lifetime; the foreign
        // connection only adds our own event queue to it.
        let conn = unsafe {
            let ptr: *mut gtk::gdk::ffi::GdkDisplay = display.to_glib_none().0;
            let wl_display = gdk_wayland_sys::gdk_wayland_display_get_wl_display(ptr as *mut _);
            Connection::from_backend(wayland_backend::client::Backend::from_foreign_display(
                wl_display as *mut _,
            ))
        };
        let Ok((globals, _queue)) = registry_queue_init::<Registry>(&conn) else {
            facts.missing_interface = Some("wl_registry");
            return;
        };
        let advertised = globals.contents().clone_list();
        facts.missing_interface = REQUIRED
            .into_iter()
            .find(|name| !advertised.iter().any(|global| global.interface == *name));
    }
}

// Tests written to protect this file before it is reduced live in a file of their own.
#[cfg(test)]
mod protect;

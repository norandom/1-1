//! The GStreamer C functions the VA-API decoder calls, opened at run time
//! (requirement 6.4). `gstreamer-rs` links GStreamer at build time, which
//! would make the package depend on it; 1-1 opens `libgstreamer-1.0.so.0`
//! and `libgstapp-1.0.so.0` with `libloading` instead, so it starts and
//! connects without them. The surfaces mode of step 2 (spec
//! `rdp-h264-zero-copy`, task 10.1) also opens `libgstvideo-1.0.so.0` and
//! `libgstallocators-1.0.so.0`, for the DMA-BUF of a decoded picture; when
//! either is missing the decoder falls back to its read-back mode, which
//! needs nothing of them.
//!
//! The prototypes and the structures below are GStreamer 1.x's stable C ABI
//! (`gst/gst*.h`, `gst/app/gstapp*.h`, `gst/video/video*.h`,
//! `glib/gerror.h`). The structure layouts are those of `gstreamer-sys` and
//! `gstreamer-video-sys` 0.25.4, which check them against the C headers on
//! 64-bit Linux at build time; the `const` block below pins the offsets
//! this code reads. All `unsafe` of the VA-API decoder is in this file.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::ptr::{self, NonNull};
use std::sync::OnceLock;
use std::time::Duration;

use libloading::Library;

/// The libraries to open, by file name.
pub struct Libraries<'a> {
    pub core: &'a str,
    pub app: &'a str,
    /// The video library of the DMA-BUF mode (`gst_buffer_get_video_meta`,
    /// `GstVideoInfoDmaDrm`).
    pub video: &'a str,
    /// The allocators library of the DMA-BUF mode
    /// (`gst_dmabuf_memory_get_fd`).
    pub allocators: &'a str,
    /// The `va` plugin's library of the DMA-BUF mode (the surface and the
    /// display of a decoded buffer).
    pub va_plugin: &'a str,
    /// libva, the system's VA-API, already loaded in this process by the
    /// `va` plugin; the surfaces mode reads a picture through it (its image
    /// copy, the same one the read-back decoder uses).
    pub va: &'a str,
}

/// The sonames GStreamer 1.x installs.
pub const LIBRARIES: Libraries<'static> = Libraries {
    core: "libgstreamer-1.0.so.0",
    app: "libgstapp-1.0.so.0",
    video: "libgstvideo-1.0.so.0",
    allocators: "libgstallocators-1.0.so.0",
    va_plugin: "libgstva-1.0.so.0",
    va: "libva.so.2",
};

// Enum values (GstState, GstStateChangeReturn, GstMessageType, GstMapFlags,
// GstFlowReturn, GST_CLOCK_TIME_NONE).
const STATE_NULL: c_int = 1;
const STATE_PLAYING: c_int = 4;
const STATE_CHANGE_FAILURE: c_int = 0;
const MESSAGE_ERROR: c_uint = 1 << 1;
const MAP_READ: c_uint = 1;
const FLOW_OK: c_int = 0;
const CLOCK_TIME_NONE: u64 = u64::MAX;

/// The DRM fourcc of NV12, as C's `fourcc_code` builds it: the plane layout
/// of the surfaces mode's pictures.
const DRM_NV12: u32 = u32::from_le_bytes(*b"NV12");
/// `VA_FOURCC_NV12`, the image format the download asks VA-API for.
const VA_NV12: u32 = DRM_NV12;
/// `VA_STATUS_SUCCESS`.
const VA_SUCCESS: c_int = 0;
/// `GST_QUERY_ALLOCATION`, the query the allocation probe answers.
const QUERY_ALLOCATION: c_int = 35_846;
/// `GST_PAD_PROBE_TYPE_QUERY_DOWNSTREAM`, what the probe is registered for.
const PROBE_QUERY_DOWNSTREAM: c_uint = 512;
/// `GST_PAD_PROBE_OK`: the query goes on to the pad's own handler.
const PROBE_OK: c_int = 1;

/// `GError`.
#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *mut c_char,
}

/// `GstMapInfo`: the caller allocates it, so its size is ABI.
#[repr(C)]
struct MapInfo {
    memory: *mut c_void,
    flags: c_uint,
    data: *mut u8,
    size: usize,
    maxsize: usize,
    user_data: [*mut c_void; 4],
    reserved: [*mut c_void; 4],
}

impl MapInfo {
    const EMPTY: Self = Self {
        memory: ptr::null_mut(),
        flags: 0,
        data: ptr::null_mut(),
        size: 0,
        maxsize: 0,
        user_data: [ptr::null_mut(); 4],
        reserved: [ptr::null_mut(); 4],
    };
}

/// The public head of `GstBuffer` (its `GstMiniObject`, pool and
/// timestamps), which C code reads and writes with `GST_BUFFER_PTS`.
#[repr(C)]
struct BufferHead {
    mini_object_type: usize,
    refcount: c_int,
    lockstate: c_int,
    flags: c_uint,
    copy: *mut c_void,
    dispose: *mut c_void,
    free: *mut c_void,
    priv_uint: c_uint,
    priv_pointer: *mut c_void,
    pool: *mut c_void,
    pts: u64,
    dts: u64,
}

/// `GstMeta`, the head of every meta: `GstVideoMeta` starts with it.
#[repr(C)]
struct Meta {
    flags: c_uint,
    info: *const c_void,
}

/// `GstVideoAlignment`, the tail of `GstVideoMeta`.
#[repr(C)]
struct VideoAlignment {
    padding_top: c_uint,
    padding_bottom: c_uint,
    padding_left: c_uint,
    padding_right: c_uint,
    stride_align: [c_uint; 4],
}

/// `GstVideoMeta`: where a buffer's planes are and how they are read. A
/// decoder puts one on every DMA-BUF picture; `map` and `unmap`, when the
/// decoder sets them, read a plane (VA-API copies a tiled surface into
/// rows), and `gst_buffer_get_video_meta` hands the meta out.
#[repr(C)]
struct VideoMeta {
    meta: Meta,
    buffer: *mut c_void,
    flags: c_uint,
    format: c_int,
    id: c_int,
    width: c_uint,
    height: c_uint,
    n_planes: c_uint,
    offset: [usize; 4],
    stride: [c_int; 4],
    map: Option<
        unsafe extern "C" fn(
            *mut VideoMeta,
            c_uint,
            *mut MapInfo,
            *mut *mut c_void,
            *mut c_int,
            c_uint,
        ) -> c_int,
    >,
    unmap: Option<unsafe extern "C" fn(*mut VideoMeta, c_uint, *mut MapInfo) -> c_int>,
    alignment: VideoAlignment,
}

/// `GstVideoInfo`, the head of `GstVideoInfoDmaDrm`; no field of it is
/// read here.
#[repr(C)]
struct VideoInfo {
    finfo: *const c_void,
    interlace_mode: c_int,
    flags: c_int,
    width: c_int,
    height: c_int,
    size: usize,
    views: c_int,
    chroma_site: c_int,
    colorimetry: [c_int; 4],
    par_n: c_int,
    par_d: c_int,
    fps_n: c_int,
    fps_d: c_int,
    offset: [usize; 4],
    stride: [c_int; 4],
    abi: [*mut c_void; 4],
}

/// `GstVideoInfoDmaDrm`: the DRM fourcc and modifier of caps
/// `video/x-raw(memory:DMABuf),format=DMA_DRM`. Allocated and freed by the
/// C side; this side reads the two DRM fields.
#[repr(C)]
struct VideoInfoDrm {
    info: VideoInfo,
    drm_fourcc: u32,
    drm_modifier: u64,
}

/// `GstMiniObject`, the head of every mini object, `GstQuery`'s included.
#[repr(C)]
struct MiniObject {
    mini_object_type: usize,
    refcount: c_int,
    lockstate: c_int,
    flags: c_uint,
    copy: *mut c_void,
    dispose: *mut c_void,
    free: *mut c_void,
    priv_uint: c_uint,
    priv_pointer: *mut c_void,
}

/// `GstQuery`: only its type is read, by the allocation probe.
#[repr(C)]
struct Query {
    mini_object: MiniObject,
    type_: c_int,
}

/// `GstPadProbeInfo`, as the allocation probe reads it: `data` is the
/// query travelling downstream.
#[repr(C)]
struct PadProbeInfo {
    type_: c_uint,
    id: c_ulong,
    data: *mut c_void,
    offset: u64,
    size: c_uint,
    flow_ret: c_int,
}

/// `VAImageFormat` as `vaCreateImage` reads it: for NV12 only the fourcc
/// counts; the masks and the byte order are for RGB formats. The reserved
/// words are the padding that makes the format 48 bytes in libva 2.23,
/// and they must be zero.
#[repr(C)]
#[derive(Default)]
struct VaImageFormat {
    fourcc: u32,
    byte_order: u32,
    bits_per_pixel: u32,
    depth: u32,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
    alpha_mask: u32,
    va_reserved: [u32; 4],
}

/// `VAImage` as the download reads it, the layout libva 2.23's `va.h`
/// pins: the image id, the echoed format, the buffer id, the visible
/// size, the image's size, the plane count, the pitches and each plane's
/// offset in the image's buffer — luma at the first, chroma at the
/// second. The words after the offsets, the palette fields and libva's
/// reserved ones, are not read; the struct is sized to C's whole struct
/// so the driver's write stays within it.
#[repr(C)]
#[derive(Default)]
struct VaImage {
    /// The image's id, for `vaGetImage` and `vaDestroyImage`.
    id: u32,
    /// The format `vaCreateImage` echoes back.
    format: VaImageFormat,
    /// The buffer that holds the image's pixels, for `vaMapBuffer`.
    buf: u32,
    width: u16,
    height: u16,
    /// The image's bytes.
    data_size: u32,
    num_planes: u32,
    /// The planes' pitches; two are set for NV12.
    pitches: [u32; 3],
    /// The planes' offsets into the image's buffer.
    offsets: [u32; 3],
    /// The palette fields and libva's reserved words, which the download
    /// does not read.
    unread: [u32; 7],
}

impl VaImage {
    /// A zeroed `VAImage` with room for C's whole struct.
    fn new() -> Self {
        // `VAImage` is 120 bytes in libva 2.23, the layout this side
        // transcribes; the assert pins the room the C side writes.
        const _: () = assert!(std::mem::size_of::<VaImage>() == 120);
        Self::default()
    }
}

// The layouts `gstreamer-sys`, `gstreamer-video-sys` and libva 2.23's
// `va.h` check against the C headers on 64-bit Linux.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<MapInfo>() == 104);
    assert!(std::mem::offset_of!(BufferHead, pts) == 72);
    assert!(std::mem::offset_of!(BufferHead, dts) == 80);
    assert!(std::mem::size_of::<VideoMeta>() == 144);
    assert!(std::mem::offset_of!(VideoMeta, offset) == 48);
    assert!(std::mem::offset_of!(VideoMeta, stride) == 80);
    assert!(std::mem::offset_of!(VideoMeta, map) == 96);
    assert!(std::mem::offset_of!(VideoMeta, unmap) == 104);
    assert!(std::mem::size_of::<VideoInfo>() == 152);
    assert!(std::mem::offset_of!(VideoInfoDrm, drm_fourcc) == 152);
    assert!(std::mem::offset_of!(VideoInfoDrm, drm_modifier) == 160);
    assert!(std::mem::size_of::<MiniObject>() == 64);
    assert!(std::mem::offset_of!(Query, type_) == 64);
    assert!(std::mem::offset_of!(PadProbeInfo, data) == 16);
    assert!(std::mem::size_of::<PadProbeInfo>() == 40);
    assert!(std::mem::size_of::<VaImageFormat>() == 48);
    assert!(std::mem::offset_of!(VaImage, format) == 4);
    assert!(std::mem::offset_of!(VaImage, buf) == 52);
    assert!(std::mem::offset_of!(VaImage, width) == 56);
    assert!(std::mem::offset_of!(VaImage, data_size) == 60);
    assert!(std::mem::offset_of!(VaImage, num_planes) == 64);
    assert!(std::mem::offset_of!(VaImage, pitches) == 68);
    assert!(std::mem::offset_of!(VaImage, offsets) == 80);
};

/// The functions of `libgstvideo-1.0`, `libgstallocators-1.0`,
/// `libgstva-1.0` and `libva` that the surfaces mode needs (task 10.1):
/// reading a decoded picture's DMA-BUF and copying the picture to main
/// memory through VA-API's image copy, the same one the read-back decoder
/// uses. Loaded on demand: a partial GStreamer install can lack one of
/// them, and the read-back mode works without them.
struct Dma {
    buffer_get_video_meta: unsafe extern "C" fn(*mut c_void) -> *mut VideoMeta,
    info_dma_drm_new_from_caps: unsafe extern "C" fn(*const c_void) -> *mut VideoInfoDrm,
    info_dma_drm_free: unsafe extern "C" fn(*mut VideoInfoDrm),
    dmabuf_memory_get_fd: unsafe extern "C" fn(*mut c_void) -> c_int,
    is_dmabuf_memory: unsafe extern "C" fn(*const c_void) -> c_int,
    video_meta_api_get_type: unsafe extern "C" fn() -> usize,
    buffer_get_surface: unsafe extern "C" fn(*mut c_void) -> c_uint,
    /// The buffer's display, GStreamer's object (`GstVaDisplay`), its raw
    /// VA handle below.
    buffer_peek_display: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    /// `gst_va_display_get_va_dpy`: the raw `VADisplay` of GStreamer's
    /// display object, the one libva's functions take.
    display_get_va_dpy: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    va_sync_surface: unsafe extern "C" fn(*mut c_void, c_uint) -> c_int,
    va_create_image: unsafe extern "C" fn(
        *mut c_void,
        *const VaImageFormat,
        c_int,
        c_int,
        *mut VaImage,
    ) -> c_int,
    va_get_image:
        unsafe extern "C" fn(*mut c_void, c_uint, c_int, c_int, c_uint, c_uint, c_uint) -> c_int,
    va_map_buffer: unsafe extern "C" fn(*mut c_void, c_uint, *mut *mut c_void) -> c_int,
    va_unmap_buffer: unsafe extern "C" fn(*mut c_void, c_uint) -> c_int,
    va_destroy_image: unsafe extern "C" fn(*mut c_void, c_uint) -> c_int,
    _video: Library,
    _allocators: Library,
    _va_plugin: Library,
    _va: Library,
}

impl Dma {
    /// All four libraries and their functions, or `None` when one is
    /// missing: the decoder then stays with the read-back mode.
    fn open(libraries: &Libraries) -> Option<Self> {
        // SAFETY: opening runs the libraries' initialisers, which have no
        // preconditions; a file that does not exist fails here, which is
        // this function's answer. libva is already loaded in this process
        // by the `va` plugin, so opening it again finds that instance.
        // Each symbol's type is the C prototype of the function it is named
        // after, and `Dma` owns the libraries, so they stay loaded while
        // the pointers can be called.
        unsafe {
            let video = Library::new(libraries.video).ok()?;
            let allocators = Library::new(libraries.allocators).ok()?;
            let va_plugin = Library::new(libraries.va_plugin).ok()?;
            let va = Library::new(libraries.va).ok()?;
            Some(Self {
                buffer_get_video_meta: symbol(&video, "gst_buffer_get_video_meta").ok()?,
                info_dma_drm_new_from_caps: symbol(&video, "gst_video_info_dma_drm_new_from_caps")
                    .ok()?,
                info_dma_drm_free: symbol(&video, "gst_video_info_dma_drm_free").ok()?,
                dmabuf_memory_get_fd: symbol(&allocators, "gst_dmabuf_memory_get_fd").ok()?,
                is_dmabuf_memory: symbol(&allocators, "gst_is_dmabuf_memory").ok()?,
                video_meta_api_get_type: symbol(&video, "gst_video_meta_api_get_type").ok()?,
                buffer_get_surface: symbol(&va_plugin, "gst_va_buffer_get_surface").ok()?,
                buffer_peek_display: symbol(&va_plugin, "gst_va_buffer_peek_display").ok()?,
                display_get_va_dpy: symbol(&va_plugin, "gst_va_display_get_va_dpy").ok()?,
                va_sync_surface: symbol(&va, "vaSyncSurface").ok()?,
                va_create_image: symbol(&va, "vaCreateImage").ok()?,
                va_get_image: symbol(&va, "vaGetImage").ok()?,
                va_map_buffer: symbol(&va, "vaMapBuffer").ok()?,
                va_unmap_buffer: symbol(&va, "vaUnmapBuffer").ok()?,
                va_destroy_image: symbol(&va, "vaDestroyImage").ok()?,
                _video: video,
                _allocators: allocators,
                _va_plugin: va_plugin,
                _va: va,
            })
        }
    }
}

/// GStreamer's functions, from libraries that stay loaded as long as this.
pub struct Gst {
    init_check: unsafe extern "C" fn(*mut c_int, *mut c_void, *mut *mut GError) -> c_int,
    element_factory_find: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    object_ref_sink: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    object_unref: unsafe extern "C" fn(*mut c_void),
    mini_object_unref: unsafe extern "C" fn(*mut c_void),
    parse_launch: unsafe extern "C" fn(*const c_char, *mut *mut GError) -> *mut c_void,
    bin_get_by_name: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    element_set_state: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    element_get_bus: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    bus_pop_filtered: unsafe extern "C" fn(*mut c_void, c_uint) -> *mut c_void,
    message_parse_error: unsafe extern "C" fn(*mut c_void, *mut *mut GError, *mut *mut c_char),
    buffer_new_allocate: unsafe extern "C" fn(*mut c_void, usize, *mut c_void) -> *mut c_void,
    buffer_fill: unsafe extern "C" fn(*mut c_void, usize, *const c_void, usize) -> usize,
    buffer_map: unsafe extern "C" fn(*mut c_void, *mut MapInfo, c_uint) -> c_int,
    buffer_unmap: unsafe extern "C" fn(*mut c_void, *mut MapInfo),
    sample_get_buffer: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    sample_get_caps: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    caps_get_structure: unsafe extern "C" fn(*mut c_void, c_uint) -> *mut c_void,
    structure_get_int: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_int) -> c_int,
    structure_get_string: unsafe extern "C" fn(*mut c_void, *const c_char) -> *const c_char,
    buffer_n_memory: unsafe extern "C" fn(*const c_void) -> c_uint,
    buffer_peek_memory: unsafe extern "C" fn(*const c_void, c_uint) -> *mut c_void,
    element_get_static_pad: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    pad_add_probe: unsafe extern "C" fn(
        *mut c_void,
        c_uint,
        Option<unsafe extern "C" fn(*mut c_void, *mut PadProbeInfo, *mut c_void) -> c_int>,
        *mut c_void,
        Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_ulong,
    query_add_allocation_meta: unsafe extern "C" fn(*mut c_void, usize, *mut c_void),
    g_error_free: unsafe extern "C" fn(*mut GError),
    g_free: unsafe extern "C" fn(*mut c_void),
    app_src_push_buffer: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    app_sink_try_pull_sample: unsafe extern "C" fn(*mut c_void, u64) -> *mut c_void,
    /// The DMA-BUF functions, when their libraries are installed.
    dma: Option<Dma>,
    _core: Library,
    _app: Library,
}

/// The function `name` of `library`, as `T`.
///
/// # Safety
/// `T` must be the `unsafe extern "C" fn` type of the C prototype of `name`,
/// and the pointer must not be called after `library` is unloaded.
unsafe fn symbol<T: Copy>(library: &Library, name: &str) -> Result<T, String> {
    let symbol = format!("{name}\0");
    // SAFETY: the caller guarantees `T` matches the prototype and keeps the
    // library loaded while the copy is used.
    unsafe { library.get::<T>(symbol.as_bytes()) }
        .map(|symbol| *symbol)
        .map_err(|error| format!("{name}: {error}"))
}

impl Gst {
    /// Opens the libraries and finds every function. Fails when GStreamer is
    /// not installed (or too old to have one of them).
    pub fn open(libraries: &Libraries) -> Result<Self, String> {
        // SAFETY: opening runs the libraries' initialisers; GStreamer's and
        // GLib's have no preconditions. A path that does not exist fails here.
        let core = unsafe { Library::new(libraries.core) }.map_err(|error| error.to_string())?;
        // SAFETY: as above.
        let app = unsafe { Library::new(libraries.app) }.map_err(|error| error.to_string())?;
        // SAFETY (every `symbol` call): each field's type is the C prototype
        // of the function it is named after, and `Gst` owns both libraries,
        // so they stay loaded while the pointers can be called. GLib's
        // `g_free` and `g_error_free` are found through libgstreamer, which
        // depends on GLib (`dlsym` searches a library's dependencies).
        unsafe {
            Ok(Self {
                init_check: symbol(&core, "gst_init_check")?,
                element_factory_find: symbol(&core, "gst_element_factory_find")?,
                object_ref_sink: symbol(&core, "gst_object_ref_sink")?,
                object_unref: symbol(&core, "gst_object_unref")?,
                mini_object_unref: symbol(&core, "gst_mini_object_unref")?,
                parse_launch: symbol(&core, "gst_parse_launch")?,
                bin_get_by_name: symbol(&core, "gst_bin_get_by_name")?,
                element_set_state: symbol(&core, "gst_element_set_state")?,
                element_get_bus: symbol(&core, "gst_element_get_bus")?,
                bus_pop_filtered: symbol(&core, "gst_bus_pop_filtered")?,
                message_parse_error: symbol(&core, "gst_message_parse_error")?,
                buffer_new_allocate: symbol(&core, "gst_buffer_new_allocate")?,
                buffer_fill: symbol(&core, "gst_buffer_fill")?,
                buffer_map: symbol(&core, "gst_buffer_map")?,
                buffer_unmap: symbol(&core, "gst_buffer_unmap")?,
                sample_get_buffer: symbol(&core, "gst_sample_get_buffer")?,
                sample_get_caps: symbol(&core, "gst_sample_get_caps")?,
                caps_get_structure: symbol(&core, "gst_caps_get_structure")?,
                structure_get_int: symbol(&core, "gst_structure_get_int")?,
                structure_get_string: symbol(&core, "gst_structure_get_string")?,
                buffer_n_memory: symbol(&core, "gst_buffer_n_memory")?,
                buffer_peek_memory: symbol(&core, "gst_buffer_peek_memory")?,
                element_get_static_pad: symbol(&core, "gst_element_get_static_pad")?,
                pad_add_probe: symbol(&core, "gst_pad_add_probe")?,
                query_add_allocation_meta: symbol(&core, "gst_query_add_allocation_meta")?,
                g_error_free: symbol(&core, "g_error_free")?,
                g_free: symbol(&core, "g_free")?,
                app_src_push_buffer: symbol(&app, "gst_app_src_push_buffer")?,
                app_sink_try_pull_sample: symbol(&app, "gst_app_sink_try_pull_sample")?,
                dma: Dma::open(libraries),
                _core: core,
                _app: app,
            })
        }
    }

    /// `gst_init_check`: loads the plugin registry. Safe to call again, and
    /// next to WebKitGTK, which uses the same GStreamer in this process.
    pub fn init(&self) -> Result<(), String> {
        let mut error = ptr::null_mut();
        // SAFETY: GStreamer accepts no arguments (null argc/argv); `error`
        // is a valid out-pointer, and what it receives is ours to free.
        let (ok, message) = unsafe {
            let ok = (self.init_check)(ptr::null_mut(), ptr::null_mut(), &mut error);
            (ok, self.take_error(error))
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(message.unwrap_or_else(|| "gst_init_check failed".into()))
        }
    }

    /// Whether the element factory `name` is registered (its plugin is
    /// installed and, for VA-API, found a device that decodes H.264).
    pub fn has_element(&self, name: &str) -> bool {
        let Ok(name) = CString::new(name) else {
            return false;
        };
        // SAFETY: `name` is a NUL-terminated string; the factory returned
        // (transfer full) is released at once.
        unsafe {
            let factory = (self.element_factory_find)(name.as_ptr());
            if factory.is_null() {
                return false;
            }
            (self.object_unref)(factory);
        }
        true
    }

    /// The message of `error`, freeing it.
    ///
    /// # Safety
    /// `error` is null or a GError GStreamer handed over (transfer full)
    /// that nothing else frees.
    unsafe fn take_error(&self, error: *mut GError) -> Option<String> {
        if error.is_null() {
            return None;
        }
        // SAFETY: a GError's message is NUL-terminated or null; the caller
        // hands us the only reference, freed once.
        unsafe {
            let message = (*error).message;
            let text = (!message.is_null())
                .then(|| CStr::from_ptr(message).to_string_lossy().into_owned());
            (self.g_error_free)(error);
            text
        }
    }
}

/// A launched pipeline with an `appsrc` named `src` and an `appsink` named
/// `sink`; set to NULL and released when dropped.
pub struct Pipeline {
    gst: &'static Gst,
    pipeline: NonNull<c_void>,
    src: NonNull<c_void>,
    sink: NonNull<c_void>,
    bus: NonNull<c_void>,
}

// SAFETY: GStreamer objects are reference counted atomically, and element
// state changes, appsrc pushes, appsink pulls and bus pops are thread-safe;
// the decoder that owns a `Pipeline` uses it from one thread at a time.
unsafe impl Send for Pipeline {}

impl Pipeline {
    /// `gst_parse_launch` of `description`, with its `src`, `sink` and bus.
    pub fn launch(gst: &'static Gst, description: &str) -> Result<Self, String> {
        let description = CString::new(description).map_err(|error| error.to_string())?;
        let mut error = ptr::null_mut();
        // SAFETY: `description` is NUL-terminated and `error` a valid
        // out-pointer whose GError is ours. The pipeline is returned
        // floating; `ref_sink` makes the one reference ours.
        let (pipeline, message) = unsafe {
            let pipeline = (gst.parse_launch)(description.as_ptr(), &mut error);
            let pipeline =
                NonNull::new(pipeline).map(|pipeline| (gst.object_ref_sink)(pipeline.as_ptr()));
            (pipeline.and_then(NonNull::new), gst.take_error(error))
        };
        let pipeline = match (pipeline, message) {
            (Some(pipeline), None) => pipeline,
            (pipeline, message) => {
                if let Some(pipeline) = pipeline {
                    // SAFETY: our reference from above, released once.
                    unsafe { (gst.object_unref)(pipeline.as_ptr()) };
                }
                return Err(message.unwrap_or_else(|| "gst_parse_launch failed".into()));
            }
        };
        let child = |name: &CStr| {
            // SAFETY: `pipeline` is a live bin (parse_launch builds one for
            // more than one element); the child is transfer full.
            NonNull::new(unsafe { (gst.bin_get_by_name)(pipeline.as_ptr(), name.as_ptr()) })
        };
        // SAFETY: `pipeline` is a live element; the bus is transfer full.
        let bus = NonNull::new(unsafe { (gst.element_get_bus)(pipeline.as_ptr()) });
        let (src, sink) = (child(c"src"), child(c"sink"));
        match (src, sink, bus) {
            (Some(src), Some(sink), Some(bus)) => Ok(Self {
                gst,
                pipeline,
                src,
                sink,
                bus,
            }),
            (src, sink, bus) => {
                for object in [src, sink, bus, Some(pipeline)].into_iter().flatten() {
                    // SAFETY: each is our own reference, released once.
                    unsafe { (gst.object_unref)(object.as_ptr()) };
                }
                Err("the pipeline has no appsrc, appsink or bus".into())
            }
        }
    }

    /// Sets the pipeline to PLAYING. The source is live, so this returns
    /// when every element has opened (a VA-API decoder its device).
    pub fn play(&self) -> Result<(), String> {
        // SAFETY: `pipeline` is a live element.
        let result = unsafe { (self.gst.element_set_state)(self.pipeline.as_ptr(), STATE_PLAYING) };
        match self.error() {
            Some(error) => Err(error),
            None if result == STATE_CHANGE_FAILURE => Err("the pipeline did not start".into()),
            None => Ok(()),
        }
    }

    /// Pushes `data` as one buffer with presentation and decoding time `pts`.
    pub fn push(&self, data: &[u8], pts: u64) -> Result<(), String> {
        if data.is_empty() {
            return Err("no data".into());
        }
        // SAFETY: a new buffer of `data.len()` bytes (transfer full, null on
        // failure); `fill` copies `data` into it. A new buffer is writable,
        // so its timestamps may be set through the ABI-stable head, and
        // `push_buffer` takes our reference whatever it returns.
        let flow = unsafe {
            let buffer =
                (self.gst.buffer_new_allocate)(ptr::null_mut(), data.len(), ptr::null_mut());
            if buffer.is_null() {
                return Err("no memory for the buffer".into());
            }
            let filled = (self.gst.buffer_fill)(buffer, 0, data.as_ptr().cast(), data.len());
            if filled != data.len() {
                (self.gst.mini_object_unref)(buffer);
                return Err("the buffer is too short".into());
            }
            let head = buffer.cast::<BufferHead>();
            (*head).pts = pts;
            (*head).dts = pts;
            (self.gst.app_src_push_buffer)(self.src.as_ptr(), buffer)
        };
        if flow == FLOW_OK {
            Ok(())
        } else {
            Err(self
                .error()
                .unwrap_or_else(|| format!("push returned flow {flow}")))
        }
    }

    /// The next picture, waiting up to `timeout`.
    pub fn pull(&self, timeout: Duration) -> Option<Sample> {
        let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX - 1);
        // SAFETY: `sink` is a live appsink; the sample is transfer full.
        let sample = unsafe { (self.gst.app_sink_try_pull_sample)(self.sink.as_ptr(), nanos) };
        NonNull::new(sample).map(|sample| Sample {
            gst: self.gst,
            sample,
        })
    }

    /// The first error an element has posted since the last call.
    pub fn error(&self) -> Option<String> {
        // SAFETY: `bus` is live; a message is transfer full and released
        // below, and `parse_error` hands us the GError and debug string.
        unsafe {
            let message = (self.gst.bus_pop_filtered)(self.bus.as_ptr(), MESSAGE_ERROR);
            if message.is_null() {
                return None;
            }
            let (mut error, mut debug) = (ptr::null_mut(), ptr::null_mut());
            (self.gst.message_parse_error)(message, &mut error, &mut debug);
            (self.gst.mini_object_unref)(message);
            let mut text = self.gst.take_error(error).unwrap_or_else(|| "error".into());
            if !debug.is_null() {
                text = format!("{text} ({})", CStr::from_ptr(debug).to_string_lossy());
                (self.gst.g_free)(debug.cast());
            }
            Some(text)
        }
    }

    /// Makes the appsink answer allocation queries with the buffer's video
    /// meta: a decoder of DMA-BUF pictures requires a downstream that
    /// declares it before it allocates, and an appsink answers nothing, so
    /// a pad probe on its sink pad declares it (the read-back mode's appsink
    /// stays as it is: its decoder must hand out the default layout).
    ///
    /// # Errors
    ///
    /// GStreamer is installed without `libgstvideo` or `libgstallocators`
    /// (no video meta type to declare), or the appsink has no sink pad.
    pub fn declare_video_meta(&self) -> Result<(), String> {
        let Some(dma) = self.gst.dma.as_ref() else {
            return Err(
                "GStreamer without libgstvideo or libgstallocators cannot decode into DMA-BUF"
                    .into(),
            );
        };
        // SAFETY: `sink` is a live element with a static `sink` pad; the
        // pad returned is transfer full and released once below, and the
        // probe holds no state of its own.
        unsafe {
            let pad = (self.gst.element_get_static_pad)(self.sink.as_ptr(), c"sink".as_ptr());
            if pad.is_null() {
                return Err("the appsink has no sink pad".into());
            }
            let api = (dma.video_meta_api_get_type)();
            ALLOCATION_PROBE.get_or_init(|| (self.gst, api));
            (self.gst.pad_add_probe)(
                pad,
                PROBE_QUERY_DOWNSTREAM,
                Some(allocation_probe),
                ptr::null_mut(),
                None,
            );
            (self.gst.object_unref)(pad);
        }
        Ok(())
    }
}

/// The GStreamer whose allocation probe runs, with the video meta's API
/// type: taken once, when the first appsink declares it. Every appsink of
/// the surfaces mode shares it; the functions and the type are the
/// process's.
static ALLOCATION_PROBE: OnceLock<(&'static Gst, usize)> = OnceLock::new();

/// The pad probe that answers allocation queries with the video meta: only
/// those, and the query goes on to the pad's own handler either way.
unsafe extern "C" fn allocation_probe(
    _pad: *mut c_void,
    info: *mut PadProbeInfo,
    _user_data: *mut c_void,
) -> c_int {
    // SAFETY: the probe info is live for this call and its `data` the query
    // travelling downstream; reading its type and adding an allocation meta
    // to an allocation query is the probe's purpose, and nothing is kept.
    unsafe {
        let query = (*info).data.cast::<Query>();
        if (*query).type_ != QUERY_ALLOCATION {
            return PROBE_OK;
        }
        if let Some((gst, api)) = ALLOCATION_PROBE.get() {
            (gst.query_add_allocation_meta)(query.cast::<c_void>(), *api, ptr::null_mut());
        }
    }
    PROBE_OK
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // SAFETY: NULL stops the streaming threads before the last
        // references, all ours, are released once each.
        unsafe {
            (self.gst.element_set_state)(self.pipeline.as_ptr(), STATE_NULL);
            for object in [self.src, self.sink, self.bus, self.pipeline] {
                (self.gst.object_unref)(object.as_ptr());
            }
        }
    }
}

/// One plane of a DMA-BUF: the plane's own duplicate of the buffer's
/// descriptor, where the plane starts in the buffer and the distance
/// between its rows, both in bytes.
#[derive(Debug)]
pub struct DmaPlane {
    pub fd: OwnedFd,
    pub offset: u64,
    pub stride: u64,
}

/// The DMA-BUF of a decoded NV12 picture (the surfaces mode, task 10.1):
/// luma and chroma plane, the DRM format modifier of the buffer, and the
/// picture's visible size from the caps, which can be smaller than the
/// planes (cropped).
#[derive(Debug)]
pub struct DmaNv12 {
    pub luma: DmaPlane,
    pub chroma: DmaPlane,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
}

/// A decoded picture from the appsink; released when dropped.
pub struct Sample {
    gst: &'static Gst,
    sample: NonNull<c_void>,
}

impl Sample {
    fn buffer(&self) -> Option<NonNull<c_void>> {
        // SAFETY: `sample` is live; the buffer is transfer none and lives as
        // long as the sample.
        NonNull::new(unsafe { (self.gst.sample_get_buffer)(self.sample.as_ptr()) })
    }

    /// The presentation time the decoder kept from the pushed buffer.
    pub fn pts(&self) -> Option<u64> {
        let buffer = self.buffer()?;
        // SAFETY: a live buffer starts with the ABI-stable head.
        let pts = unsafe { (*buffer.as_ptr().cast::<BufferHead>()).pts };
        (pts != CLOCK_TIME_NONE).then_some(pts)
    }

    /// Format name, width and height from the sample's video caps.
    pub fn video(&self) -> Option<(String, u32, u32)> {
        // SAFETY: caps and structure are transfer none and live as long as
        // the sample; field names are NUL-terminated, the format string is
        // owned by the structure and copied before the sample is released.
        unsafe {
            let caps = NonNull::new((self.gst.sample_get_caps)(self.sample.as_ptr()))?;
            let structure = NonNull::new((self.gst.caps_get_structure)(caps.as_ptr(), 0))?;
            let int = |field: &CStr| {
                let mut value = 0;
                ((self.gst.structure_get_int)(structure.as_ptr(), field.as_ptr(), &mut value) != 0)
                    .then_some(value)
            };
            let (width, height) = (int(c"width")?, int(c"height")?);
            let format = (self.gst.structure_get_string)(structure.as_ptr(), c"format".as_ptr());
            let format = (!format.is_null()).then(|| CStr::from_ptr(format))?;
            Some((
                format.to_string_lossy().into_owned(),
                u32::try_from(width).ok()?,
                u32::try_from(height).ok()?,
            ))
        }
    }

    /// Runs `read` on the picture's bytes, mapped for reading.
    pub fn with_data<R>(&self, read: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let buffer = self.buffer()?;
        let mut info = MapInfo::EMPTY;
        // SAFETY: `buffer` is live; a successful map makes `info.data` point
        // to `info.size` readable bytes until the unmap below, and `read`
        // cannot keep the slice past it.
        unsafe {
            if (self.gst.buffer_map)(buffer.as_ptr(), &mut info, MAP_READ) == 0 {
                return None;
            }
            let data = if info.data.is_null() {
                &[][..]
            } else {
                std::slice::from_raw_parts(info.data, info.size)
            };
            let result = read(data);
            (self.gst.buffer_unmap)(buffer.as_ptr(), &mut info);
            Some(result)
        }
    }

    /// The DMA-BUF of this sample's picture, as NV12 (the surfaces mode,
    /// task 10.1): the descriptor of each plane (a duplicate the plane
    /// owns, so both keep the buffer's descriptor open), where the plane
    /// starts in it and the distance between its rows, the DRM format
    /// modifier of the buffer, and the visible size from the caps.
    ///
    /// `None` when this is no DMA-BUF sample: the caps are not
    /// `video/x-raw(memory:DMABuf)`, or GStreamer is installed without the
    /// libraries of the surfaces mode. `Err` when the caps are and the
    /// buffer is not the expected NV12 shape.
    pub fn dma_nv12(&self) -> Option<Result<DmaNv12, String>> {
        let dma = self.gst.dma.as_ref()?;
        let buffer = self.buffer()?;
        let (format, width, height) = self.video()?;
        if format != "DMA_DRM" {
            return None;
        }
        // SAFETY: the caps are transfer none and live as long as the
        // sample, read here only. `gst_video_info_dma_drm_new_from_caps`
        // returns its own allocation (transfer full), read below and freed
        // once.
        let fourcc_and_modifier = unsafe {
            let caps = (self.gst.sample_get_caps)(self.sample.as_ptr());
            let info = (dma.info_dma_drm_new_from_caps)(caps);
            if info.is_null() {
                return Some(Err(
                    "the DMA_DRM caps do not parse as a DRM format".to_owned()
                ));
            }
            let fields = ((*info).drm_fourcc, (*info).drm_modifier);
            (dma.info_dma_drm_free)(info);
            fields
        };
        let (fourcc, modifier) = fourcc_and_modifier;
        if fourcc != DRM_NV12 {
            return Some(Err(format!(
                "the buffer's DRM format is {}, not NV12",
                String::from_utf8_lossy(&fourcc.to_le_bytes())
            )));
        }
        // SAFETY: the buffer is live; the video meta is transfer none and
        // lives as long as it, read here only.
        let meta = unsafe { (dma.buffer_get_video_meta)(buffer.as_ptr()) };
        if meta.is_null() {
            return Some(Err("the buffer has no video meta".to_owned()));
        }
        // SAFETY: as above; the fields read are the meta's own.
        let meta = unsafe { &*meta };
        if meta.n_planes != 2 {
            return Some(Err(format!(
                "the buffer has {} planes, not 2",
                meta.n_planes
            )));
        }
        // SAFETY: the buffer is live; `gst_buffer_n_memory` reads its
        // memory count and `gst_buffer_peek_memory` hands out transfer-none
        // memories that live as long as the buffer, read here only.
        let memories = unsafe { (self.gst.buffer_n_memory)(buffer.as_ptr()) };
        if memories != 1 && memories != 2 {
            return Some(Err(format!(
                "the buffer has {memories} memories, not one or two"
            )));
        }
        // The memory of `plane`: the one buffer holds both planes, or each
        // plane its own.
        let memory_of = |plane: usize| c_uint::from(memories == 2 && plane == 1);
        // SAFETY: the memory is the buffer's, a live DMA-BUF memory that
        // `gst_is_dmabuf_memory` and `gst_dmabuf_memory_get_fd` only read;
        // the descriptor they answer with is duplicated into an owned one,
        // so the memory keeps its own however long the duplicate is held.
        let descriptor = |plane: usize| -> Result<OwnedFd, String> {
            let memory =
                unsafe { (self.gst.buffer_peek_memory)(buffer.as_ptr(), memory_of(plane)) };
            if memory.is_null() {
                return Err("the buffer has no memory for the plane".to_owned());
            }
            if unsafe { (dma.is_dmabuf_memory)(memory) } == 0 {
                return Err("the buffer's memory is not a DMA-BUF".to_owned());
            }
            let fd = unsafe { (dma.dmabuf_memory_get_fd)(memory) };
            if fd < 0 {
                return Err("the DMA-BUF memory has no descriptor".to_owned());
            }
            // SAFETY: `fd` is the memory's live descriptor; duplicating it
            // does not close the memory's.
            unsafe { BorrowedFd::borrow_raw(fd) }
                .try_clone_to_owned()
                .map_err(|error| format!("duplicating the DMA-BUF's descriptor: {error}"))
        };
        let plane = |index: usize| -> Result<DmaPlane, String> {
            Ok(DmaPlane {
                fd: descriptor(index)?,
                offset: u64::try_from(meta.offset[index])
                    .map_err(|_| format!("plane {index} starts past 2^64"))?,
                stride: u64::try_from(meta.stride[index])
                    .map_err(|_| format!("plane {index} has a negative stride"))?,
            })
        };
        let (luma, chroma) = match (plane(0), plane(1)) {
            (Ok(luma), Ok(chroma)) => (luma, chroma),
            (Err(why), _) | (_, Err(why)) => return Some(Err(why)),
        };
        Some(Ok(DmaNv12 {
            luma,
            chroma,
            modifier,
            width,
            height,
        }))
    }

    /// The picture's bytes as tightly packed NV12 planes of the visible
    /// size `width`x`height`: luma, then interleaved chroma. Read through
    /// VA-API's image copy, on the buffer's surface and through the display
    /// it was decoded on — the same copy the read-back mode takes out of
    /// its decoder, for a buffer whose DMA-BUF is not readable as rows:
    /// VA-API's decoder allocates tiled memory (Intel) that mmap would
    /// read as garbage, and GStreamer's own allocator refuses to map.
    ///
    /// # Errors
    ///
    /// The buffer carries no VA surface, or VA-API refused the copy.
    pub fn nv12_planes(&self, width: u32, height: u32) -> Result<(Vec<u8>, Vec<u8>), String> {
        let dma = self.gst.dma.as_ref().ok_or_else(|| {
            "GStreamer without libgstvideo or libva cannot download a picture".to_owned()
        })?;
        let buffer = self
            .buffer()
            .ok_or_else(|| "the sample has no buffer".to_owned())?;
        // SAFETY: the buffer is live for this call; its VA surface and the
        // GStreamer display object it was decoded on (transfer none) are
        // used for the copy below, the object unwrapped to libva's raw
        // display, and nothing is kept of them.
        let (surface, display) = unsafe {
            let display = (dma.buffer_peek_display)(buffer.as_ptr());
            (
                (dma.buffer_get_surface)(buffer.as_ptr()),
                if display.is_null() {
                    display
                } else {
                    (dma.display_get_va_dpy)(display)
                },
            )
        };
        if display.is_null() || surface == u32::MAX {
            return Err("the buffer carries no VA surface".to_owned());
        }
        let mut image = VaImage::new();
        let format = VaImageFormat {
            fourcc: VA_NV12,
            ..VaImageFormat::default()
        };
        // SAFETY: `display` is the buffer's own; `format` asks for NV12;
        // the sizes are the picture's visible ones; `image` has room for
        // C's whole struct, of which only the first fields are read below.
        let made = unsafe {
            (dma.va_sync_surface)(display, surface);
            (dma.va_create_image)(
                display,
                &format,
                width as c_int,
                height as c_int,
                &mut image,
            )
        };
        if made != VA_SUCCESS {
            return Err(format!(
                "VA-API made no image for the picture (status {made})"
            ));
        }
        let read = self.va_image_bytes(dma, display, surface, &image, width, height);
        // SAFETY: the image of the `made` call above is destroyed exactly
        // once, whatever the read found.
        unsafe { (dma.va_destroy_image)(display, image.id) };
        read
    }

    /// The copied bytes of `image`: the surface copied into it, its buffer
    /// mapped, and the visible rows of both planes taken out, tightly
    /// packed. The planes sit at the image's own offsets — luma at the
    /// first, chroma at the second — both checked to fit the image's size.
    fn va_image_bytes(
        &self,
        dma: &Dma,
        display: *mut c_void,
        surface: c_uint,
        image: &VaImage,
        width: u32,
        height: u32,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        let rows = [height as usize, height.div_ceil(2) as usize];
        let row_bytes = [width as usize, width.div_ceil(2) as usize * 2];
        if image.num_planes != 2 {
            return Err(format!(
                "the picture's image has {} planes, not 2",
                image.num_planes
            ));
        }
        let pitches = [
            usize::try_from(image.pitches[0]),
            usize::try_from(image.pitches[1]),
        ];
        let pitches = [
            pitches[0]
                .ok()
                .filter(|pitch| *pitch >= row_bytes[0])
                .ok_or("the picture's image has no luma pitch")?,
            pitches[1]
                .ok()
                .filter(|pitch| *pitch >= row_bytes[1])
                .ok_or("the picture's image has no chroma pitch")?,
        ];
        let starts =
            [image.offsets[0], image.offsets[1]].map(|offset| usize::try_from(offset).ok());
        let starts = [
            starts[0].ok_or("the picture's image has no luma offset")?,
            starts[1].ok_or("the picture's image has no chroma offset")?,
        ];
        let data_size = usize::try_from(image.data_size)
            .ok()
            .filter(|size| {
                *size >= starts[0] + pitches[0] * rows[0]
                    && *size >= starts[1] + pitches[1] * rows[1]
            })
            .ok_or("the picture's image is smaller than its planes")?;
        // SAFETY: `display` and `surface` are the picture's own; the image
        // is the one `nv12_planes` made for this size.
        let copied = unsafe { (dma.va_get_image)(display, surface, 0, 0, width, height, image.id) };
        if copied != VA_SUCCESS {
            return Err(format!(
                "VA-API copied no image of the picture (status {copied})"
            ));
        }
        let mut data = ptr::null_mut();
        // SAFETY: the image's buffer is the one VA-API filled; a successful
        // map makes `data` point at `data_size` readable bytes until the
        // unmap below.
        let mapped = unsafe { (dma.va_map_buffer)(display, image.buf, &mut data) };
        if mapped != VA_SUCCESS || data.is_null() {
            // SAFETY: the unmap pairs with the map whenever it succeeded;
            // when it did not, there is nothing to unmap.
            unsafe { (dma.va_unmap_buffer)(display, image.buf) };
            return Err("VA-API did not map the picture's image".to_owned());
        }
        // SAFETY: `data` points at `data_size` readable bytes, and both
        // planes' rows were checked to be within them.
        let picture = unsafe {
            let plane = |start: usize, pitch: usize, index: usize| -> Vec<u8> {
                std::slice::from_raw_parts(data.cast::<u8>().add(start), data_size - start)
                    .chunks(pitch)
                    .take(rows[index])
                    .flat_map(|row| row[..row_bytes[index]].to_vec())
                    .collect()
            };
            (
                plane(starts[0], pitches[0], 0),
                plane(starts[1], pitches[1], 1),
            )
        };
        // SAFETY: the unmap ends the read with the buffer the map handed.
        unsafe { (dma.va_unmap_buffer)(display, image.buf) };
        Ok(picture)
    }
}

impl Drop for Sample {
    fn drop(&mut self) {
        // SAFETY: our reference from the pull, released once.
        unsafe { (self.gst.mini_object_unref)(self.sample.as_ptr()) };
    }
}

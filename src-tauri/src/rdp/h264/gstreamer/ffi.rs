//! The GStreamer C functions the VA-API decoder calls, opened at run time
//! (requirement 6.4). `gstreamer-rs` links GStreamer at build time, which
//! would make the package depend on it; 1-1 opens `libgstreamer-1.0.so.0`
//! and `libgstapp-1.0.so.0` with `libloading` instead, so it starts and
//! connects without them.
//!
//! The prototypes and the three structures below are GStreamer 1.x's stable
//! C ABI (`gst/gst*.h`, `gst/app/gstapp*.h`, `glib/gerror.h`). All `unsafe`
//! of the VA-API decoder is in this file.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::time::Duration;

use libloading::Library;

/// The libraries to open, by file name.
pub struct Libraries<'a> {
    pub core: &'a str,
    pub app: &'a str,
}

/// The sonames GStreamer 1.x installs.
pub const LIBRARIES: Libraries<'static> = Libraries {
    core: "libgstreamer-1.0.so.0",
    app: "libgstapp-1.0.so.0",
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

// The layouts `gstreamer-sys` checks against the C headers on 64-bit Linux.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<MapInfo>() == 104);
    assert!(std::mem::offset_of!(BufferHead, pts) == 72);
    assert!(std::mem::offset_of!(BufferHead, dts) == 80);
};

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
    g_error_free: unsafe extern "C" fn(*mut GError),
    g_free: unsafe extern "C" fn(*mut c_void),
    app_src_push_buffer: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    app_sink_try_pull_sample: unsafe extern "C" fn(*mut c_void, u64) -> *mut c_void,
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
                g_error_free: symbol(&core, "g_error_free")?,
                g_free: symbol(&core, "g_free")?,
                app_src_push_buffer: symbol(&app, "gst_app_src_push_buffer")?,
                app_sink_try_pull_sample: symbol(&app, "gst_app_sink_try_pull_sample")?,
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
}

impl Drop for Sample {
    fn drop(&mut self) {
        // SAFETY: our reference from the pull, released once.
        unsafe { (self.gst.mini_object_unref)(self.sample.as_ptr()) };
    }
}

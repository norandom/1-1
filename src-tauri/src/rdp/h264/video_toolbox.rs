//! The macOS hardware H.264 decoder (spec rdp-h264-zero-copy, step 2,
//! task 9.2): a synchronous VideoToolbox decompression session with
//! IOSurface-backed NV12 output, its pictures handed over as surfaces that
//! keep their pixel buffer alive. The probe of task 9.1
//! (`probes/macos-vt-h264/results-2026-12-10.md`) is the recipe: one
//! picture per access unit, delivered within the decode call, equal to
//! Cisco's bit for bit with video-range output, one IOSurface per stream.
//!
//! VideoToolbox needs no adapter: it picks the GPU itself, so the search's
//! `RenderAdapter::Unnamed` is accepted (the decision task 9.2 owed); a
//! layer that has no device yet still gets no decoder.
//!
//! The pixel format is video-range NV12 (`'420v'`): the samples as coded.
//! MS-RDPEGFX converts its H.264 with the full-range BT.709 matrix, so the
//! samples mean that range whatever the stream's VUI says; asking for
//! full range (`'420f'`) would make VideoToolbox remap limited-range
//! samples (the probe: `(y - 16) * 255 / 219`), which Cisco's, Media
//! Foundation's and the canvas path never do. The fourcc note: `'f420'`
//! is the planar three-plane format, not NV12.
//!
//! The session cannot be made when the decoder is made: it needs the
//! stream's parameter sets, which the first access unit carries. So the
//! first access unit that carries SPS and PPS makes it (a later one with
//! other parameter sets, as a resolution change sends, makes it anew),
//! and a session that fails then is a decode failure of the session, not
//! of the connection's setup: the host is marked and the session
//! reconnects without the decoder, as after any failure (task 7.3).
//!
//! objc2 publishes no bindings for VideoToolbox, CoreMedia or CoreVideo
//! (the design's `objc2-video-toolbox` does not exist), so this module
//! declares the C functions it calls and links the frameworks that ship
//! with macOS. All `unsafe` of the decoder is here, behind safe
//! functions, each block with its `// SAFETY:` comment.

use std::ffi::c_void;
use std::fmt;
use std::ptr;
use std::sync::Mutex;

use ironrdp_egfx::decode::{DecoderError, DecoderResult};
use objc2::rc::Retained;
use objc2_io_surface::IOSurface;

use crate::rdp::h264::hardware::NotAvailable;
use crate::rdp::h264::picture::{PictureDecoder, PictureOutput};
use crate::renderer::display_path::RenderAdapter;
use crate::renderer::import::metal::IoSurfaceNv12;
use crate::renderer::picture::{DecoderSurface, Picture, PictureError, PictureSize, SurfaceHandle};
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

/// A four-character code as CoreVideo reads it: `'420v'`, video-range NV12.
const NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");

/// Why the macOS decoder was not made for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The layer has no GPU device yet, so no adapter is known.
    NoAdapter,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAdapter => f.write_str("the native layer has no GPU device yet"),
        }
    }
}

impl From<Unavailable> for NotAvailable {
    fn from(why: Unavailable) -> Self {
        Self::VideoToolbox(why)
    }
}

/// The hook of the decoder search (task 7.2): the system's H.264 decoder
/// through VideoToolbox. The adapter is not named: VideoToolbox picks the
/// GPU itself, so `Unnamed` is accepted.
///
/// # Errors
///
/// "Not available", with the reason ([`Unavailable`]).
pub fn hardware_decoder(adapter: RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable> {
    if !matches!(adapter, RenderAdapter::Unnamed) {
        return Err(Unavailable::NoAdapter.into());
    }
    Ok(Box::new(Decoder {
        name: "VideoToolbox H.264 (hardware)".to_owned(),
        session: None,
        sets: Vec::new(),
        output: PictureOutput::Surfaces,
    }))
}

/// The system's H.264 decoder through VideoToolbox, as the graphics tap
/// drives it. The session is made by the first access unit that carries
/// parameter sets (see the module's doc).
pub struct Decoder {
    name: String,
    /// The session of the stream's current parameter sets; `None` before
    /// the first ones and after a `reset`.
    session: Option<Session>,
    /// The parameter sets (SPS, then PPS) the session was made from, to
    /// see a stream change.
    sets: Vec<Vec<u8>>,
    output: PictureOutput,
}

impl PictureDecoder for Decoder {
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture> {
        let sets: Vec<Vec<u8>> = nal_units(access_unit)
            .into_iter()
            .filter(|nal| matches!(nal.first().map(|byte| byte & 0x1f), Some(7 | 8)))
            .map(|nal| nal.to_vec())
            .collect();
        if !sets.is_empty() && (self.session.is_none() || sets != self.sets) {
            let session = Session::new(&sets)
                .map_err(|why| DecoderError::msg(format!("the VideoToolbox session: {why}")))?;
            self.session = Some(session);
            self.sets = sets;
        }
        let Some(session) = self.session.as_mut() else {
            return Err(DecoderError::msg(
                "the hardware H.264 decoder has no parameter sets before the first picture",
            ));
        };
        let decoded = session
            .decode(access_unit)
            .map_err(|why| DecoderError::msg(format!("the hardware H.264 decode: {why}")))?;
        let Some(picture) = decoded else {
            return Err(DecoderError::msg(
                "the hardware H.264 decoder gave no picture for the access unit",
            ));
        };
        let visible = picture.visible_size();
        match self.output {
            PictureOutput::Surfaces => {
                Ok(Picture::Surface(Box::new(Surface::new(picture, visible))))
            }
            PictureOutput::Planes => Ok(Picture::Planes(planes(picture.retain(), visible)?)),
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn output(&self) -> PictureOutput {
        self.output
    }

    /// Planes from now on, for good: each picture downloaded here. The
    /// session stays; only the handover changes.
    fn use_planes(&mut self) -> PictureOutput {
        self.output = PictureOutput::Planes;
        PictureOutput::Planes
    }

    /// The decoder is set up when it was made; the session comes with the
    /// first access unit's parameter sets.
    fn wait_until_ready(&mut self) -> bool {
        true
    }

    /// Ends the session: the host starts again with an IDR picture, whose
    /// access unit carries the parameter sets that make the next one.
    fn reset(&mut self) {
        self.session = None;
        self.sets.clear();
    }
}

/// One decoded picture: a retained pixel buffer with its IOSurface as the
/// handle the layer imports by, its visible size and its bytes as planes.
pub struct Surface {
    picture: PixelBuffer,
    handle: SurfaceHandle,
    visible: PictureSize,
}

impl Surface {
    fn new(picture: PixelBuffer, visible: PictureSize) -> Self {
        let handle = SurfaceHandle::IoSurface(IoSurfaceNv12::new(picture.io_surface()));
        Self {
            picture,
            handle,
            visible,
        }
    }
}

impl DecoderSurface for Surface {
    fn handle(&self) -> Option<&SurfaceHandle> {
        Some(&self.handle)
    }

    fn visible_size(&self) -> PictureSize {
        self.visible
    }

    fn matrix(&self) -> YuvMatrix {
        YuvMatrix::Bt709FullRdpegfx
    }

    /// The picture's bytes: luma and interleaved CbCr, tightly packed, of
    /// the visible size and in the matrix announced above.
    ///
    /// # Errors
    ///
    /// When the buffer is not the two NV12 planes or cannot be read.
    fn download(&self) -> Result<YuvFrame, PictureError> {
        planes(self.picture.retain(), self.visible)
            .map_err(|error| PictureError::Download(error.to_string()))
    }
}

impl fmt::Debug for Surface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoToolboxSurface")
            .field("visible", &self.visible)
            .finish_non_exhaustive()
    }
}

/// `picture`'s bytes as tight NV12 planes, the picture locked read-only
/// for the read (the probe of task 9.1's recipe).
///
/// # Errors
///
/// When the picture is not the two NV12 planes, cannot be locked, or a
/// plane's stride is below its row.
fn planes(picture: PixelBuffer, visible: PictureSize) -> DecoderResult<YuvFrame> {
    let (width, height) = (visible.width, visible.height);
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let lock = picture.lock_for_reading().map_err(DecoderError::msg)?;
    let y = lock.rows(&picture, 0, width as usize, height as usize, "luma")?;
    let uv = lock.rows(
        &picture,
        1,
        chroma_width as usize * 2,
        chroma_height as usize,
        "chroma",
    )?;
    Ok(YuvFrame {
        width,
        height,
        y,
        y_stride: width,
        chroma: Chroma::Interleaved(uv),
        chroma_stride: chroma_width * 2,
        matrix: YuvMatrix::Bt709FullRdpegfx,
    })
}

/// The base-address lock of a download: unlocked by dropping it.
struct BaseAddressLock(CVPixelBufferRef);

impl Drop for BaseAddressLock {
    fn drop(&mut self) {
        // SAFETY: the buffer is the one `PixelBuffer::lock_for_reading`
        // locked read-only above, unlocked with the same flag.
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, 1) };
    }
}

impl BaseAddressLock {
    /// The bytes of the picture's `plane`, `rows` rows of `row_bytes`
    /// bytes each, tightly packed.
    ///
    /// # Errors
    ///
    /// When the plane has no base address or its stride is below its row.
    fn rows(
        &self,
        picture: &PixelBuffer,
        plane: isize,
        row_bytes: usize,
        rows: usize,
        what: &str,
    ) -> DecoderResult<Vec<u8>> {
        let stride = picture.bytes_per_row_of_plane(plane);
        // SAFETY: the buffer is locked for this read; the plane index is
        // below the plane count, which `lock_for_reading` checked to be 2.
        let base = unsafe { CVPixelBufferGetBaseAddressOfPlane(picture.raw, plane) };
        if base.is_null() {
            return Err(DecoderError::msg(format!(
                "the {what} plane has no base address"
            )));
        }
        if stride < row_bytes {
            return Err(DecoderError::msg(format!(
                "the {what} plane's stride {stride} is below its {row_bytes} bytes a row"
            )));
        }
        // SAFETY: the base address is locked and `stride * rows` the
        // readable extent of the plane.
        let bytes = unsafe { std::slice::from_raw_parts(base.cast::<u8>(), stride * rows) };
        Ok(bytes
            .chunks(stride)
            .take(rows)
            .flat_map(|row| row[..row_bytes].to_vec())
            .collect())
    }
}

// The opaque types the C functions below hand over: never constructed,
// only named, so the pointers cannot be mixed.
pub enum CFBoolean {}
pub enum CFString {}
pub enum CFNumber {}
pub enum CFDictionary {}
pub enum CFAllocator {}
pub enum CMVideoFormatDescription {}
pub enum CMBlockBuffer {}
pub enum CMSampleBuffer {}
pub enum CVImageBuffer {}
pub enum CVPixelBuffer {}
pub enum VTDecompressionSession {}

type CFStringRef = *const CFString;
type CFBooleanRef = *const CFBoolean;
type CFNumberRef = *const CFNumber;
type CFDictionaryRef = *const CFDictionary;
type CFAllocatorRef = *const CFAllocator;
type CFTypeRef = *const c_void;
type CMVideoFormatDescriptionRef = *const CMVideoFormatDescription;
type CMBlockBufferRef = *mut CMBlockBuffer;
type CMSampleBufferRef = *mut CMSampleBuffer;
type CVImageBufferRef = *mut CVImageBuffer;
type CVPixelBufferRef = *mut CVPixelBuffer;
type VTDecompressionSessionRef = *mut VTDecompressionSession;

/// `OSStatus`, as every function below returns it.
type OSStatus = i32;
/// CoreMedia's counts.
type CMItemCount = isize;
/// `CFNumberType`: `kCFNumberSInt32Type`.
const CF_NUMBER_SINT32: isize = 3;

/// `CMTime`: a value in `timescale` units, with flags and an epoch.
#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: u64,
}

impl CMTime {
    /// `CMTimeMake`: `value` over `timescale`, valid.
    fn make(value: i64, timescale: i32) -> Self {
        Self {
            value,
            timescale,
            flags: 0,
            epoch: 0,
        }
    }
}

/// `CMSampleTimingInfo`: one sample's duration and stamps.
#[repr(C)]
#[derive(Clone, Copy)]
struct CMSampleTimingInfo {
    duration: CMTime,
    presentation_time_stamp: CMTime,
    decode_time_stamp: CMTime,
}

/// `CFDictionaryKeyCallBacks` and `CFDictionaryValueCallBacks`: one version
/// field and five function pointers, whose type callbacks
/// (`kCFTypeDictionary…`) the dictionary creation below takes by address.
#[repr(C)]
struct CFDictionaryCallBacks {
    version: isize,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
    hash: *const c_void,
}

/// VideoToolbox's output callback: `image_buffer` is the decoded picture
/// (a pixel buffer), `decompression_output_ref_con` the record's pointer.
type OutputCallback = unsafe extern "C" fn(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: CVImageBufferRef,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

/// `VTDecompressionOutputCallbackRecord`.
#[repr(C)]
struct OutputCallbackRecord {
    callback: OutputCallback,
    ref_con: *mut c_void,
}

// The C API of the frameworks that ship with macOS. Every call is
// `unsafe`; each call site carries its `// SAFETY:` comment.
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorNull: CFAllocatorRef;
    static kCFBooleanTrue: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryCallBacks;
    fn CFRelease(cf: CFTypeRef);
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        num_values: isize,
        key_callbacks: *const CFDictionaryCallBacks,
        value_callbacks: *const CFDictionaryCallBacks,
    ) -> CFDictionaryRef;
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    static kCVPixelBufferMetalCompatibilityKey: CFStringRef;
    fn CVPixelBufferGetIOSurface(buffer: CVPixelBufferRef) -> *mut c_void;
    fn CVPixelBufferLockBaseAddress(buffer: CVPixelBufferRef, lock_flags: u64) -> OSStatus;
    fn CVPixelBufferUnlockBaseAddress(buffer: CVPixelBufferRef, unlock_flags: u64) -> OSStatus;
    fn CVPixelBufferGetPlaneCount(buffer: CVPixelBufferRef) -> isize;
    fn CVPixelBufferGetBaseAddressOfPlane(
        buffer: CVPixelBufferRef,
        plane_index: isize,
    ) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(buffer: CVPixelBufferRef, plane_index: isize) -> isize;
    fn CVPixelBufferGetWidth(buffer: CVPixelBufferRef) -> isize;
    fn CVPixelBufferGetHeight(buffer: CVPixelBufferRef) -> isize;
    fn CVBufferRetain(buffer: CVImageBufferRef) -> CVImageBufferRef;
    fn CVBufferRelease(buffer: CVImageBufferRef);
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: isize,
        parameter_sets: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMSampleBufferCreate(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        data_ready: u8,
        make_data_ready_callback: *const c_void,
        make_data_ready_refcon: *mut c_void,
        format_description: CMVideoFormatDescriptionRef,
        num_samples: CMItemCount,
        num_sample_timing_entries: CMItemCount,
        sample_timing_array: *const CMSampleTimingInfo,
        num_sample_size_entries: CMItemCount,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: CFStringRef;
    static kVTDecompressionPropertyKey_RealTime: CFStringRef;
    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMVideoFormatDescriptionRef,
        video_source_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback_record: *const OutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
    fn VTSessionSetProperty(
        session: VTDecompressionSessionRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
}

/// An immutable `CFDictionary` of `key`/`value` pointer pairs, released by
/// the caller with `CFRelease`.
///
/// # Safety
///
/// Every pair must hold live CoreFoundation objects for the call.
unsafe fn dictionary(entries: &[(CFTypeRef, CFTypeRef)]) -> CFDictionaryRef {
    let keys: Vec<CFTypeRef> = entries.iter().map(|(key, _)| *key).collect();
    let values: Vec<CFTypeRef> = entries.iter().map(|(_, value)| *value).collect();
    // SAFETY: keys and values are live objects (the caller's contract);
    // the callbacks are CoreFoundation's own type callbacks.
    unsafe {
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            entries.len() as isize,
            ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
            ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
        )
    }
}

/// The NAL units of an Annex B buffer, without start codes.
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let mut end = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            &data[start..end]
        })
        .collect()
}

/// What the callback delivered, shared with the decode call through the
/// callback record's `refCon`.
struct Output {
    picture: Option<PixelBuffer>,
}

/// The callback the session is made with. VideoToolbox calls it during
/// `VTDecompressionSessionDecodeFrame` for streams without reordering
/// (the probe of task 9.1: every picture, within the call).
unsafe extern "C" fn delivered(
    ref_con: *mut c_void,
    _source_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: CVImageBufferRef,
    _presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    // SAFETY: `ref_con` is the state pointer of the session that made this
    // callback's record, alive as long as the session, never used after.
    let state = unsafe { &*(ref_con.cast::<Mutex<Output>>()) };
    let mut output = state.lock().expect("the output state");
    if status == 0 && !image_buffer.is_null() {
        // SAFETY: VideoToolbox hands over a live pixel buffer; this retain
        // makes it live past the callback, and `PixelBuffer`'s drop
        // releases it again, exactly once.
        let retained = unsafe { CVBufferRetain(image_buffer) };
        output.picture = Some(PixelBuffer {
            raw: retained.cast::<CVPixelBuffer>(),
        });
    }
}

/// A decoded picture: a retained pixel buffer. Released when dropped;
/// dropping it gives the buffer back to the decoder's pool.
pub struct PixelBuffer {
    raw: CVPixelBufferRef,
}

// A pixel buffer crosses to the render thread with its surface and is
// dropped there: CoreFoundation objects are retained and released from
// any thread, and the IOSurface behind the buffer is read by the GPU from
// the render thread (the probe of task 9.1 sampled it there).
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    /// A new reference to the same picture.
    fn retain(&self) -> PixelBuffer {
        // SAFETY: the buffer is retained and live; the new reference is
        // released by its own drop.
        let retained = unsafe { CVBufferRetain(self.raw.cast::<CVImageBuffer>()) };
        PixelBuffer {
            raw: retained.cast::<CVPixelBuffer>(),
        }
    }

    /// The picture's visible size: VideoToolbox sizes its buffers by the
    /// stream's display size (the probe of task 9.1).
    fn visible_size(&self) -> PictureSize {
        // SAFETY: the buffer is retained and live.
        let size = unsafe {
            (
                CVPixelBufferGetWidth(self.raw),
                CVPixelBufferGetHeight(self.raw),
            )
        };
        PictureSize {
            width: size.0.max(0) as u32,
            height: size.1.max(0) as u32,
        }
    }

    /// The IOSurface behind the picture, retained: the handle the layer
    /// imports it by.
    fn io_surface(&self) -> Retained<IOSurface> {
        // SAFETY: the buffer is retained and live, so the IOSurface it
        // names is live too; the retain balances `Retained`'s release, and
        // the buffer holds its own reference besides.
        let raw = unsafe { CVPixelBufferGetIOSurface(self.raw) };
        debug_assert!(!raw.is_null(), "the decoded picture is IOSurface-backed");
        // SAFETY: the surface pointer is the live IOSurface of the
        // retained buffer, or null; `retain` answers `None` for null.
        unsafe { Retained::retain(raw.cast::<IOSurface>()) }
            .expect("the decoded picture is IOSurface-backed")
    }

    /// The picture's plane count: two for NV12.
    fn plane_count(&self) -> isize {
        // SAFETY: the buffer is retained and live.
        unsafe { CVPixelBufferGetPlaneCount(self.raw) }
    }

    /// Locks the picture read-only for a download, unlocked when the
    /// returned lock is dropped.
    ///
    /// # Errors
    ///
    /// When the picture is not the two planes of NV12 or cannot be locked.
    fn lock_for_reading(&self) -> Result<BaseAddressLock, String> {
        let count = self.plane_count();
        if count != 2 {
            return Err(format!(
                "the picture has {count} planes, not the two of NV12"
            ));
        }
        // SAFETY: the buffer is retained and live; the lock is read-only
        // (flag 1) and paired with the unlock in `BaseAddressLock`'s drop.
        let status = unsafe { CVPixelBufferLockBaseAddress(self.raw, 1) };
        if status != 0 {
            return Err(format!("locking the picture for reading: {status}"));
        }
        Ok(BaseAddressLock(self.raw))
    }

    fn bytes_per_row_of_plane(&self, plane: isize) -> usize {
        // SAFETY: the buffer is retained and live.
        unsafe { CVPixelBufferGetBytesPerRowOfPlane(self.raw, plane).max(0) as usize }
    }
}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        // SAFETY: the buffer is the retained one of the callback, released
        // exactly once here.
        unsafe { CVBufferRelease(self.raw.cast::<CVImageBuffer>()) }
    }
}

/// The VideoToolbox decompression session of one parameter-set
/// combination: every access unit decoded synchronously through
/// [`Session::decode`].
struct Session {
    raw: RawSession,
    /// The presentation timestamp of the next access unit, in 600ths.
    next_presentation: i64,
}

/// The session's C objects and the callback's state behind them.
///
/// `Send`, as the decoder seam requires ([`PictureDecoder`]): a session
/// decodes on the thread that calls `decode`, one call at a time, so it
/// crosses to the session's thread whole, its pointers into the same
/// heap objects; CoreFoundation objects are retained and released from
/// any thread, and the state is a `Mutex`, which is `Send` when its
/// `Output` is (a picture of it is). No callback runs after the session
/// ends, before the state goes.
struct RawSession {
    session: VTDecompressionSessionRef,
    format: CMVideoFormatDescriptionRef,
    state: *mut Mutex<Output>,
}

unsafe impl Send for RawSession {}

impl Session {
    /// The session for `sets` (SPS, then PPS, Annex B start codes
    /// stripped, as [`nal_units`] gives them), with IOSurface-backed
    /// video-range NV12 output, hardware decoding and real-time on.
    ///
    /// # Errors
    ///
    /// When VideoToolbox refuses the parameter sets or the session.
    fn new(sets: &[Vec<u8>]) -> Result<Self, String> {
        let sizes: Vec<usize> = sets.iter().map(Vec::len).collect();
        let pointers: Vec<*const u8> = sets.iter().map(Vec::as_ptr).collect();
        let mut format: CMVideoFormatDescriptionRef = ptr::null();
        // SAFETY: the parameter sets are live for the call, without start
        // codes; the NAL length of the samples below matches the 4 asked
        // for here.
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                ptr::null(),
                sets.len() as isize,
                pointers.as_ptr(),
                sizes.as_ptr(),
                4,
                &raw mut format,
            )
        };
        if status != 0 {
            return Err(format!(
                "CMVideoFormatDescriptionCreateFromH264ParameterSets: {status}"
            ));
        }
        // The state the callback hands its pictures over through; the
        // session owns it, and no callback runs after the session ends
        // (`VTDecompressionSessionInvalidate` in `Drop`).
        let state = Box::into_raw(Box::new(Mutex::new(Output { picture: None })));
        // SAFETY: the dictionaries, keys and values are CoreFoundation
        // objects made and released in this function, and the callbacks
        // of the dictionaries are CoreFoundation's own.
        let made = unsafe {
            let empty = dictionary(&[]);
            let specification = dictionary(&[(
                kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder.cast(),
                kCFBooleanTrue.cast(),
            )]);
            let attributes = dictionary(&[
                (
                    kCVPixelBufferPixelFormatTypeKey.cast(),
                    number(NV12_VIDEO_RANGE as i32).cast(),
                ),
                (kCVPixelBufferIOSurfacePropertiesKey.cast(), empty.cast()),
                (
                    kCVPixelBufferMetalCompatibilityKey.cast(),
                    kCFBooleanTrue.cast(),
                ),
            ]);
            let record = OutputCallbackRecord {
                callback: delivered,
                ref_con: state.cast::<c_void>(),
            };
            let mut session: VTDecompressionSessionRef = ptr::null_mut();
            let status = VTDecompressionSessionCreate(
                ptr::null(),
                format,
                specification,
                attributes,
                &record,
                &raw mut session,
            );
            CFRelease(attributes as CFTypeRef);
            CFRelease(empty as CFTypeRef);
            CFRelease(specification as CFTypeRef);
            if status != 0 {
                Err(format!("VTDecompressionSessionCreate: {status}"))
            } else {
                // SAFETY: the session is live and the key a live constant
                // of the framework.
                let realtime = VTSessionSetProperty(
                    session,
                    kVTDecompressionPropertyKey_RealTime,
                    kCFBooleanTrue.cast(),
                );
                if realtime != 0 {
                    log::warn!("VideoToolbox: real-time not set (status {realtime})");
                }
                Ok(session)
            }
        };
        let Ok(session) = made else {
            // SAFETY: the format description and the state are ours,
            // released exactly once each.
            unsafe {
                CFRelease(format as CFTypeRef);
                drop(Box::from_raw(state));
            }
            return Err(made.expect_err("the session could not be made"));
        };
        Ok(Self {
            raw: RawSession {
                session,
                format,
                state,
            },
            next_presentation: 0,
        })
    }

    /// Decodes one access unit (Annex B) and returns the picture it
    /// delivered, `None` when VideoToolbox gave none.
    ///
    /// # Errors
    ///
    /// When the sample cannot be made or VideoToolbox refuses the access
    /// unit.
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<PixelBuffer>, String> {
        // Annex B to AVCC: every NAL unit behind a 4-byte length.
        let mut avcc = Vec::with_capacity(access_unit.len() + 8);
        for nal in nal_units(access_unit) {
            avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            avcc.extend_from_slice(nal);
        }
        let mut block: CMBlockBufferRef = ptr::null_mut();
        // SAFETY: the AVCC bytes are a live local for the call and the
        // decode below; with the null block allocator the block buffer
        // references them without owning them, and it is released below,
        // before the local ends.
        let status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                avcc.as_ptr().cast::<c_void>().cast_mut(),
                avcc.len(),
                kCFAllocatorNull,
                ptr::null(),
                0,
                avcc.len(),
                0,
                &raw mut block,
            )
        };
        if status != 0 {
            return Err(format!("CMBlockBufferCreateWithMemoryBlock: {status}"));
        }
        let presentation = self.next_presentation;
        self.next_presentation += 1;
        let timing = CMSampleTimingInfo {
            duration: CMTime::make(1, 600),
            presentation_time_stamp: CMTime::make(presentation, 600),
            decode_time_stamp: CMTime::make(presentation, 600),
        };
        let mut sample: CMSampleBufferRef = ptr::null_mut();
        // SAFETY: the block buffer is live, the format description is the
        // session's own, and the timing describes the one sample whose
        // bytes the block buffer holds.
        let status = unsafe {
            CMSampleBufferCreate(
                ptr::null(),
                block,
                1,
                ptr::null(),
                ptr::null_mut(),
                self.raw.format,
                1,
                1,
                &timing,
                0,
                ptr::null(),
                &raw mut sample,
            )
        };
        if status != 0 {
            // SAFETY: the block buffer is ours and released exactly once.
            unsafe { CFRelease(block as CFTypeRef) };
            return Err(format!("CMSampleBufferCreate: {status}"));
        }
        // The picture of the last decode, if one was left, goes; the
        // callback's picture replaces it. The lock is not held over the
        // decode call: the callback locks the state during it, on this
        // thread.
        {
            // SAFETY: the state is the session's own, alive as long as it.
            let mut output = unsafe { &*self.raw.state }
                .lock()
                .expect("the output state");
            output.picture = None;
        }
        // SAFETY: the sample buffer is live and carries one access unit of
        // the session's format description; the decode flags carry no
        // asynchronous flag, so the picture is delivered within this call
        // for streams without reordering (the probe of task 9.1).
        let status = unsafe {
            VTDecompressionSessionDecodeFrame(
                self.raw.session,
                sample,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        // SAFETY: the sample buffer and its block buffer are ours,
        // released exactly once each, after the call.
        unsafe {
            CFRelease(sample as CFTypeRef);
            CFRelease(block as CFTypeRef);
        }
        if status != 0 {
            return Err(format!("VTDecompressionSessionDecodeFrame: {status}"));
        }
        // SAFETY: the state is the session's own, alive as long as it.
        let output = unsafe { &*self.raw.state };
        let mut output = output.lock().expect("the output state");
        Ok(output.picture.take())
    }
}

impl Drop for RawSession {
    fn drop(&mut self) {
        // SAFETY: the session, its format description and the state are
        // ours. `VTDecompressionSessionInvalidate` ends the session before
        // the state goes, so no callback runs past its owner; the session
        // is a CoreFoundation object, released exactly once.
        unsafe {
            VTDecompressionSessionInvalidate(self.session);
            CFRelease(self.session as CFTypeRef);
            CFRelease(self.format as CFTypeRef);
            drop(Box::from_raw(self.state));
        }
    }
}

/// A `CFNumber` of one `i32`, released by the caller with `CFRelease`.
///
/// # Safety
///
/// `value` must be alive for the call.
unsafe fn number(value: i32) -> CFNumberRef {
    // SAFETY: the value is a live local for the call.
    unsafe { CFNumberCreate(ptr::null(), CF_NUMBER_SINT32, ptr::addr_of!(value).cast()) }
}

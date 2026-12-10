//! VideoToolbox's H.264 decompression session, as the probe drives it: made
//! from the parameter sets of a stream's first access unit, hardware
//! acceleration and real-time on, IOSurface-backed NV12 output, and every
//! access unit decoded synchronously (`VTDecompressionSessionDecodeFrame`
//! without the asynchronous flag), so the picture should be there when the
//! call returns; the report says whether it is.
//!
//! VideoToolbox, CoreMedia, CoreVideo and CoreFoundation are C frameworks
//! for which objc2 publishes no bindings (the design of task 9.2 names an
//! `objc2-video-toolbox` that does not exist on crates.io), so this module
//! declares the functions and constants it calls and links the frameworks
//! that ship with macOS. IOSurface comes from `objc2-io-surface`, whose
//! `IOSurfaceRef` the Metal texture creation of task 9.3 takes.

use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};

use objc2_io_surface::IOSurfaceRef;

use crate::stream::{self, Nv12};

/// A four-character code as CoreVideo reads it: `'420f'`, full-range NV12
/// (biplanar; `'f420'` is the planar three-plane format, not NV12).
pub const NV12_FULL_RANGE: u32 = u32::from_be_bytes(*b"420f");
/// `'420v'`, video-range NV12 (biplanar).
pub const NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");

// The opaque types the functions below hand over: never constructed, only
// named, so the pointers cannot be mixed.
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

pub type CFStringRef = *const CFString;
pub type CFBooleanRef = *const CFBoolean;
pub type CFNumberRef = *const CFNumber;
pub type CFDictionaryRef = *const CFDictionary;
pub type CFAllocatorRef = *const CFAllocator;
pub type CFTypeRef = *const c_void;
pub type CMVideoFormatDescriptionRef = *const CMVideoFormatDescription;
pub type CMBlockBufferRef = *const CMBlockBuffer;
pub type CMSampleBufferRef = *const CMSampleBuffer;
pub type CVImageBufferRef = *mut CVImageBuffer;
pub type CVPixelBufferRef = *mut CVPixelBuffer;
pub type VTDecompressionSessionRef = *mut VTDecompressionSession;

/// `OSStatus`, as every function below returns it.
pub type OSStatus = i32;
/// CoreMedia's counts.
type CMItemCount = isize;
/// `CFNumberType`: `kCFNumberSInt32Type`.
const CF_NUMBER_SINT32: isize = 3;

/// `CMTime`: a value in `timescale` units, with flags and an epoch.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CMTime {
    pub value: i64,
    pub timescale: i32,
    pub flags: u32,
    pub epoch: u64,
}

impl CMTime {
    /// `CMTimeMake`: `value` over `timescale`, valid.
    pub fn make(value: i64, timescale: i32) -> Self {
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
pub struct CMSampleTimingInfo {
    pub duration: CMTime,
    pub presentation_time_stamp: CMTime,
    pub decode_time_stamp: CMTime,
}

/// `CFDictionaryKeyCallBacks` and `CFDictionaryValueCallBacks`: one version
/// field and five function pointers, whose type callbacks
/// (`kCFTypeDictionary…`) the dictionary creation below takes by address.
#[repr(C)]
pub struct CFDictionaryCallBacks {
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

// The C API. Every call is `unsafe` (as in the modules of the app that hold
// their platform's `unsafe`); each call site carries its `// SAFETY:`
// comment.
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
    fn CVPixelBufferGetPixelFormatType(buffer: CVPixelBufferRef) -> u32;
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
/// the caller with `CFRelease`. The empty dictionary when `entries` is
/// empty.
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

/// A `CFNumber` of one `i32`, released by the caller with `CFRelease`.
///
/// # Safety
///
/// `value` must be alive for the call.
unsafe fn number(value: i32) -> CFNumberRef {
    // SAFETY: the value is a live local for the call.
    unsafe { CFNumberCreate(ptr::null(), CF_NUMBER_SINT32, ptr::addr_of!(value).cast()) }
}

/// What one decode call delivered: the callback's status, its info flags,
/// and the picture, if one came.
#[derive(Debug)]
pub struct Decoded {
    pub status: OSStatus,
    pub info_flags: u32,
    pub picture: Option<PixelBuffer>,
    /// Pictures the callback delivered during the call (more than one
    /// would mean the decoder is catching up).
    pub delivered: u64,
}

/// A decoded picture as the callback handed it over: a retained pixel
/// buffer. Released when dropped; dropping it gives the buffer back to
/// the decoder's pool.
#[derive(Debug)]
pub struct PixelBuffer {
    raw: CVPixelBufferRef,
}

impl PixelBuffer {
    /// The pixel format CoreVideo reports, as a four-character code:
    /// `'f420'` full-range NV12, `'420v'` video-range.
    pub fn pixel_format(&self) -> u32 {
        // SAFETY: the buffer is retained and live.
        unsafe { CVPixelBufferGetPixelFormatType(self.raw) }
    }

    /// The buffer's size: the coded size of the stream (macroblocks), not
    /// the visible one.
    pub fn coded_size(&self) -> (usize, usize) {
        // SAFETY: the buffer is retained and live.
        let size = unsafe {
            (
                CVPixelBufferGetWidth(self.raw),
                CVPixelBufferGetHeight(self.raw),
            )
        };
        (size.0.max(0) as usize, size.1.max(0) as usize)
    }

    /// The buffer's plane count.
    pub fn plane_count(&self) -> usize {
        // SAFETY: the buffer is retained and live.
        unsafe { CVPixelBufferGetPlaneCount(self.raw).max(0) as usize }
    }

    /// The IOSurface behind the buffer, which the plane textures are made
    /// of; `None` when the buffer is not IOSurface-backed (a software
    /// decode, for example).
    pub fn io_surface(&self) -> Option<&IOSurfaceRef> {
        // SAFETY: the buffer is retained and live; the surface pointer is
        // either null or a live IOSurface behind the retained buffer.
        let raw = unsafe { CVPixelBufferGetIOSurface(self.raw) };
        if raw.is_null() {
            None
        } else {
            // SAFETY: the surface lives as long as the retained buffer
            // refers to it.
            Some(unsafe { &*(raw as *const IOSurfaceRef) })
        }
    }

    /// The picture's bytes, copied to main memory: luma and interleaved
    /// CbCr, tightly packed, of the visible size the SPS names. The lock
    /// and the copy are one section, unlocked before this returns.
    ///
    /// # Errors
    ///
    /// When the buffer cannot be locked, or is not the two planes of
    /// NV12.
    pub fn download(&self, visible: (usize, usize)) -> Result<Nv12> {
        let (width, height) = visible;
        if self.plane_count() != 2 {
            bail!(
                "the picture has {} planes, not the two of NV12",
                self.plane_count()
            );
        }
        // SAFETY: the buffer is retained and live; the lock is read-only
        // (flag 1) and paired with the unlock in `BaseAddressLock`'s drop.
        let status = unsafe { CVPixelBufferLockBaseAddress(self.raw, 1) };
        if status != 0 {
            bail!("locking the picture for reading: {status}");
        }
        let _lock = BaseAddressLock(self.raw);
        let copy = |plane: isize, row_bytes: usize, rows: usize| -> Result<Vec<u8>> {
            // SAFETY: the buffer is locked and the plane index is below the
            // plane count, which is 2.
            let stride = unsafe { CVPixelBufferGetBytesPerRowOfPlane(self.raw, plane) } as usize;
            let base = unsafe { CVPixelBufferGetBaseAddressOfPlane(self.raw, plane) };
            if base.is_null() {
                bail!("plane {plane} has no base address");
            }
            if stride < row_bytes {
                bail!("plane {plane} stride {stride} is below {row_bytes} bytes a row");
            }
            // SAFETY: the base address is locked and `stride * rows` is the
            // readable extent of the plane.
            let bytes = unsafe { std::slice::from_raw_parts(base.cast::<u8>(), stride * rows) };
            Ok(bytes
                .chunks(stride)
                .take(rows)
                .flat_map(|row| row[..row_bytes].to_vec())
                .collect())
        };
        let y = copy(0, width, height).context("the luma plane")?;
        let uv = copy(1, width.div_ceil(2) * 2, height.div_ceil(2)).context("the chroma plane")?;
        Ok(Nv12 {
            width,
            height,
            y,
            uv,
        })
    }
}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        // SAFETY: the buffer is the retained one of the callback, released
        // exactly once here.
        unsafe { CVBufferRelease(self.raw.cast::<CVImageBuffer>()) }
    }
}

/// The base-address lock of a download: unlocked by dropping it.
struct BaseAddressLock(CVPixelBufferRef);

impl Drop for BaseAddressLock {
    fn drop(&mut self) {
        // SAFETY: the buffer is the one `PixelBuffer::download` locked
        // read-only above, unlocked with the same flag.
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, 1) };
    }
}

/// What the callback delivered, shared with the decode call through the
/// callback record's `refCon`.
struct Output {
    status: Option<OSStatus>,
    info_flags: u32,
    picture: Option<PixelBuffer>,
    delivered: u64,
}

/// The callback the session is made with. VideoToolbox calls it during
/// `VTDecompressionSessionDecodeFrame` when the picture is decoded
/// synchronously, or from its own queue when it is not; the report says
/// which happened.
unsafe extern "C" fn delivered(
    ref_con: *mut c_void,
    _source_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: CVImageBufferRef,
    _presentation_time_stamp: CMTime,
    _presentation_duration: CMTime,
) {
    // SAFETY: `ref_con` is the state pointer of the session that made this
    // callback's record, alive as long as the session, never used after.
    let state = unsafe { &*(ref_con.cast::<Mutex<Output>>()) };
    let mut output = state.lock().expect("the output state");
    output.status = Some(status);
    output.info_flags = info_flags;
    if !image_buffer.is_null() {
        // SAFETY: VideoToolbox hands over a live pixel buffer; this retain
        // makes it live past the callback, and `PixelBuffer`'s drop
        // releases it again, exactly once.
        let retained = unsafe { CVBufferRetain(image_buffer) };
        output.picture = Some(PixelBuffer {
            raw: retained.cast::<CVPixelBuffer>(),
        });
        output.delivered += 1;
    }
}

/// The VideoToolbox decompression session of one stream: made from the
/// first access unit's parameter sets (SPS and PPS, Annex B), every
/// further access unit decoded through [`Session::decode`].
pub struct Session {
    session: Option<VTDecompressionSessionRef>,
    format: Option<CMVideoFormatDescriptionRef>,
    state: *mut Mutex<Output>,
    /// The presentation timestamp of the next access unit, in sixtieths.
    next_presentation: i64,
    /// Which pixel format the session was made for, as a four-character
    /// code (`'f420'` or `'420v'`).
    pub pixel_format: u32,
}

impl Session {
    /// The session for the stream whose first `access_unit` carries SPS and
    /// PPS. `full_range` asks for full-range NV12 (`'420f'`), which
    /// converts samples a limited-range VUI declares; `false` asks for
    /// video range (`'420v'`), the samples as coded. Falls back to the
    /// other when VideoToolbox refuses.
    ///
    /// # Errors
    ///
    /// When the parameter sets are missing or the session cannot be made.
    pub fn new(access_unit: &[u8], full_range: bool) -> Result<Self> {
        let nals = stream::nal_units(access_unit);
        let sets: Vec<&&[u8]> = nals
            .iter()
            .filter(|nal| matches!(nal.first().map(|byte| byte & 0x1f), Some(7 | 8)))
            .collect();
        if sets.len() < 2 {
            bail!("the access unit carries no SPS and PPS for the session");
        }
        let sizes: Vec<usize> = sets.iter().map(|nal| nal.len()).collect();
        let pointers: Vec<*const u8> = sets.iter().map(|nal| nal.as_ptr()).collect();
        let mut format: CMVideoFormatDescriptionRef = ptr::null();
        // SAFETY: the parameter sets are live for the call, without start
        // codes (Annex B split above); the NAL length of the samples below
        // matches the 4 asked for here.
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
            bail!("CMVideoFormatDescriptionCreateFromH264ParameterSets: {status}");
        }
        // The state the callback hands its pictures over through; the
        // session owns it, and no callback runs after the session ends
        // (`VTDecompressionSessionInvalidate` in `Drop`).
        let state = Box::into_raw(Box::new(Mutex::new(Output {
            status: None,
            info_flags: 0,
            picture: None,
            delivered: 0,
        })));
        let made = Self::make(format, state, full_range);
        match made {
            Ok((session, pixel_format)) => Ok(Self {
                session: Some(session),
                format: Some(format),
                state,
                next_presentation: 0,
                pixel_format,
            }),
            Err(error) => {
                // SAFETY: the format description and the state are ours,
                // released exactly once each.
                unsafe {
                    CFRelease(format as CFTypeRef);
                    drop(Box::from_raw(state));
                }
                Err(error)
            }
        }
    }

    /// The session proper, tried with full-range NV12 output first and
    /// again with video range when VideoToolbox refuses it. `state` is the
    /// caller's output state, which the callback record holds from then
    /// on.
    ///
    /// # Errors
    ///
    /// Why VideoToolbox refused both pixel formats.
    fn make(
        format: CMVideoFormatDescriptionRef,
        state: *mut Mutex<Output>,
        full_range: bool,
    ) -> Result<(VTDecompressionSessionRef, u32)> {
        // SAFETY: the dictionaries, keys and values are CoreFoundation
        // objects made and released in this function, and the callbacks of
        // the dictionaries are CoreFoundation's own.
        unsafe {
            let empty = dictionary(&[]);
            let specification = dictionary(&[(
                kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder.cast(),
                kCFBooleanTrue.cast(),
            )]);
            let attributes = |pixel_format: u32| {
                dictionary(&[
                    (
                        kCVPixelBufferPixelFormatTypeKey.cast(),
                        number(pixel_format as i32).cast(),
                    ),
                    (kCVPixelBufferIOSurfacePropertiesKey.cast(), empty.cast()),
                    (
                        kCVPixelBufferMetalCompatibilityKey.cast(),
                        kCFBooleanTrue.cast(),
                    ),
                ])
            };
            let mut last = 0;
            let formats = if full_range {
                [NV12_FULL_RANGE, NV12_VIDEO_RANGE]
            } else {
                [NV12_VIDEO_RANGE, NV12_FULL_RANGE]
            };
            for pixel_format in formats {
                let attributes = attributes(pixel_format);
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
                if status == 0 {
                    // SAFETY: the session is live and the key a live
                    // constant of the framework.
                    let realtime = VTSessionSetProperty(
                        session,
                        kVTDecompressionPropertyKey_RealTime,
                        kCFBooleanTrue.cast(),
                    );
                    if realtime != 0 {
                        log::warn!("VideoToolbox: real-time not set (status {realtime})");
                    }
                    CFRelease(empty as CFTypeRef);
                    CFRelease(specification as CFTypeRef);
                    return Ok((session, pixel_format));
                }
                last = status;
            }
            CFRelease(empty as CFTypeRef);
            CFRelease(specification as CFTypeRef);
            bail!("VTDecompressionSessionCreate: {last}")
        }
    }

    /// Decodes one access unit (Annex B) and returns what the call
    /// delivered.
    ///
    /// # Errors
    ///
    /// When the sample cannot be made or VideoToolbox refuses the access
    /// unit.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Decoded> {
        // Annex B to AVCC: every NAL unit behind a 4-byte length.
        let mut avcc = Vec::with_capacity(access_unit.len() + 8);
        for nal in stream::nal_units(access_unit) {
            avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            avcc.extend_from_slice(nal);
        }
        let session = self
            .session
            .ok_or_else(|| anyhow::anyhow!("the session ended"))?;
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
            bail!("CMBlockBufferCreateWithMemoryBlock: {status}");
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
                self.format
                    .expect("the session holds its format description"),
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
            bail!("CMSampleBufferCreate: {status}");
        }
        // SAFETY: the state is the session's own, alive as long as it.
        let output = unsafe { &*self.state };
        let before = {
            let mut output = output.lock().expect("the output state");
            let before = output.delivered;
            output.status = None;
            output.info_flags = 0;
            output.picture = None;
            before
        };
        let mut decode_info: u32 = 0;
        // SAFETY: the sample buffer is live and carries one access unit of
        // the session's format description; the decode flags carry no
        // asynchronous flag, so the picture should be delivered before
        // this returns.
        let status = unsafe {
            VTDecompressionSessionDecodeFrame(
                session,
                sample,
                0,
                ptr::null_mut(),
                &raw mut decode_info,
            )
        };
        // SAFETY: the sample buffer and its block buffer are ours,
        // released exactly once each, after the call.
        unsafe {
            CFRelease(sample as CFTypeRef);
            CFRelease(block as CFTypeRef);
        }
        let mut output = output.lock().expect("the output state");
        let delivered_during_call = output.delivered - before;
        let picture = output.picture.take();
        let callback_status = output.status.take().unwrap_or(0);
        let callback_info = output.info_flags;
        if status != 0 {
            bail!("VTDecompressionSessionDecodeFrame: {status}");
        }
        Ok(Decoded {
            status: callback_status,
            info_flags: callback_info | decode_info,
            picture,
            delivered: delivered_during_call,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: the session, its format description and the state are
        // ours. `VTDecompressionSessionInvalidate` ends the session before
        // the state goes, so no callback runs past its owner; the session
        // is a CoreFoundation object, released exactly once.
        unsafe {
            if let Some(session) = self.session.take() {
                VTDecompressionSessionInvalidate(session);
                CFRelease(session as CFTypeRef);
            }
            if let Some(format) = self.format.take() {
                CFRelease(format as CFTypeRef);
            }
            drop(Box::from_raw(self.state));
        }
    }
}

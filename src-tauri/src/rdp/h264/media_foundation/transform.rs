//! Microsoft's H.264 decoder MFT (`CLSID_MSH264DecoderMFT`, synchronous)
//! on the decoder's D3D11 device, in low-latency mode, fed one access unit
//! at a time (the recipe of the probe of task 8.1).

use std::mem::ManuallyDrop;

use ironrdp_egfx::decode::{DecoderError, DecoderResult};
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFShutdown, IMFTransform, MF_E_NO_MORE_TYPES,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MFMediaType_Video,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_MESSAGE_TYPE,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{IUnknown, Interface};

use super::Unavailable;
use super::com::{Apartment, Failure, apartment};
use super::d3d11::{Area, Device};
use super::mfplat::MfPlat;
use crate::renderer::picture::PictureSize;

/// The sample time of one access unit, 100 ns units at 60 pictures per
/// second. The times only tell the pictures of successive access units
/// apart; the decoder does not pace on them.
pub(super) const FRAME_TIME: i64 = 166_667;

/// `ProcessInput` refusals with `MF_E_NOTACCEPTING` taken, each followed by
/// draining the output, before the access unit counts as failed.
const NOT_ACCEPTING_RETRIES: usize = 4;

/// `ProcessOutput` calls for one access unit before the decoder counts as
/// stuck: one picture, a stream change and the final "more input" take three.
const OUTPUT_CALLS: usize = 16;

/// What the decoder is called when the system does not say.
const FALLBACK_NAME: &str = "Microsoft H.264 decoder";

/// The decoder MFT with its device manager, set up for H.264 in and NV12 out
/// on the GPU, and the picture area of its current output type.
pub(super) struct Transform {
    transform: IMFTransform,
    /// Held for as long as the transform may use the device.
    _manager: IMFDXGIDeviceManager,
    area: Option<Area>,
    mf: &'static MfPlat,
}

// SAFETY: the transform and its device manager are COM objects of the
// process's multithreaded apartment: the decoder MFT is registered with
// ThreadingModel "Both" and is created on a thread of the MTA (`com::start`
// keeps the MTA for the process's life), and the DXGI device manager is
// free-threaded. Objects of the MTA may be called from any thread of the MTA
// without marshalling, and every call into the transform checks first that
// it is on one (`com::apartment`): making it, `decode`, `reset`, and the
// messages of `Drop`. `Transform` is not `Sync`: it is used through `&mut`
// by one thread at a time.
unsafe impl Send for Transform {}

/// One decoded picture, as the decoder hands it over: a slice of its own
/// texture array. The sample keeps the decoder from reusing the slice until
/// this is dropped, which [`Transform::decode`] does as soon as the picture
/// is copied (holding several blocks the decoder for good).
pub(super) struct Decoded {
    texture: ID3D11Texture2D,
    slice: u32,
    area: Area,
    _sample: IMFSample,
}

impl Decoded {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn slice(&self) -> u32 {
        self.slice
    }

    pub fn area(&self) -> Area {
        self.area
    }
}

/// What one `ProcessOutput` call gave.
enum Step {
    Sample(IMFSample),
    NeedMoreInput,
    StreamChange,
}

impl Transform {
    /// The decoder on `device`, ready for the first access unit.
    ///
    /// # Errors
    ///
    /// There is no decoder MFT, it is asynchronous, low latency does not
    /// read back as on, it refuses the device, or another setup step fails.
    pub fn new(device: &Device) -> Result<Self, Unavailable> {
        let mf = MfPlat::get().map_err(Unavailable::NoMediaFoundation)?;
        let manager = device_manager(mf, device).map_err(Unavailable::Setup)?;
        // SAFETY: COM is started for the process and this thread is in its
        // MTA (checked by the caller); the CLSID names an in-process server.
        let transform: IMFTransform = unsafe {
            CoCreateInstance(
                &CLSID_MSH264DecoderMFT,
                None::<&IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
        }
        .map_err(|error| Unavailable::NoDecoder(Failure::of("CoCreateInstance", &error)))?;
        // SAFETY: returns a new reference to the transform's own store.
        let attributes = unsafe { transform.GetAttributes() }.ok();
        if let Some(attributes) = &attributes {
            // SAFETY: reads a UINT32 of the store; absent means synchronous.
            let asynchronous = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0);
            if asynchronous != 0 {
                return Err(Unavailable::Asynchronous);
            }
            // SAFETY: sets a UINT32 in the transform's own store. Low latency
            // is also asked through ICodecAPI below; either alone was enough
            // in the probe, and the read-back decides.
            let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let codec: ICodecAPI = transform.cast().map_err(|_| Unavailable::LowLatency)?;
        let on = VARIANT::from(1u32);
        // SAFETY: `on` is a valid VT_UI4 for the call's duration.
        let _ = unsafe { codec.SetValue(&CODECAPI_AVLowLatencyMode, &raw const on) };
        // SAFETY: returns a VARIANT the caller owns.
        let read_back = unsafe { codec.GetValue(&CODECAPI_AVLowLatencyMode) }
            .ok()
            .and_then(|value| u32::try_from(&value).ok());
        if read_back != Some(1) {
            // Without low latency the decoder holds 10 or 11 pictures back.
            return Err(Unavailable::LowLatency);
        }
        message(
            &transform,
            MFT_MESSAGE_SET_D3D_MANAGER,
            manager.as_raw() as usize,
        )
        .map_err(|error| {
            Unavailable::DeviceRefused(Failure::of("MFT_MESSAGE_SET_D3D_MANAGER", &error))
        })?;
        let input = h264_input(mf).map_err(Unavailable::Setup)?;
        // SAFETY: a complete H.264 input type for stream 0.
        unsafe { transform.SetInputType(0, &input, 0) }.map_err(|error| {
            Unavailable::Setup(Failure::of("IMFTransform::SetInputType", &error))
        })?;
        let mut decoder = Self {
            transform,
            _manager: manager,
            area: None,
            mf,
        };
        match decoder.set_output_type().map_err(Unavailable::Setup)? {
            Samples::Provided => {}
            Samples::Wanted => return Err(Unavailable::NotAccelerated),
        }
        for (step, kind) in [
            (
                "MFT_MESSAGE_NOTIFY_BEGIN_STREAMING",
                MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            ),
            (
                "MFT_MESSAGE_NOTIFY_START_OF_STREAM",
                MFT_MESSAGE_NOTIFY_START_OF_STREAM,
            ),
        ] {
            message(&decoder.transform, kind, 0)
                .map_err(|error| Unavailable::Setup(Failure::of(step, &error)))?;
        }
        Ok(decoder)
    }

    /// Feeds `access_unit`, stamped `time`, and hands each picture the
    /// decoder gives for it to `hand_over` while its sample is held; answers
    /// what `hand_over` made of the last one. Pictures stamped with another
    /// time are older ones the decoder held back, against low latency: they
    /// are dropped and logged.
    ///
    /// # Errors
    ///
    /// The decoder refused the access unit or failed, gave no picture for it
    /// (a decoder failure: the probe saw a decoder do that without an
    /// error), gave a picture that is not on the GPU, or `hand_over` failed.
    pub fn decode<T>(
        &mut self,
        access_unit: &[u8],
        time: i64,
        mut hand_over: impl FnMut(&Decoded) -> DecoderResult<T>,
    ) -> DecoderResult<T> {
        let sample = input_sample(self.mf, access_unit, time)
            .map_err(|failure| DecoderError::new("the H.264 access unit", failure))?;
        let mut picture = None;
        let mut refusals = 0;
        loop {
            // SAFETY: a complete input sample for stream 0, alive for the call.
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(error)
                    if error.code() == MF_E_NOTACCEPTING && refusals < NOT_ACCEPTING_RETRIES =>
                {
                    refusals += 1;
                    self.pull(time, &mut hand_over, &mut picture)?;
                }
                Err(error) => {
                    return Err(DecoderError::new("Media Foundation ProcessInput", error));
                }
            }
        }
        self.pull(time, &mut hand_over, &mut picture)?;
        picture.ok_or_else(|| {
            DecoderError::msg("the hardware H.264 decoder gave no picture for the access unit")
        })
    }

    /// Drops the decoder's stream state: everything it holds is discarded,
    /// and it decodes again from the next IDR picture. Keeps its types.
    pub fn flush(&mut self) {
        if let Err(error) = message(&self.transform, MFT_MESSAGE_COMMAND_FLUSH, 0) {
            log::warn!("The hardware H.264 decoder refused a flush: {error}");
        }
    }

    /// `ProcessOutput` until the decoder asks for more input.
    fn pull<T>(
        &mut self,
        time: i64,
        hand_over: &mut impl FnMut(&Decoded) -> DecoderResult<T>,
        picture: &mut Option<T>,
    ) -> DecoderResult<()> {
        for _ in 0..OUTPUT_CALLS {
            match self.process_output()? {
                Step::NeedMoreInput => return Ok(()),
                Step::StreamChange => match self.set_output_type() {
                    Ok(Samples::Provided) => {}
                    Ok(Samples::Wanted) => {
                        return Err(DecoderError::msg(
                            "the hardware H.264 decoder no longer decodes on the GPU",
                        ));
                    }
                    Err(failure) => {
                        return Err(DecoderError::new("a new output type", failure));
                    }
                },
                Step::Sample(sample) => {
                    // SAFETY: reads a field of a live sample.
                    let stamped = unsafe { sample.GetSampleTime() }.ok();
                    if stamped.is_some_and(|stamped| stamped != time) {
                        log::warn!(
                            "The hardware H.264 decoder handed over an older picture \
                             (time {stamped:?}, expected {time}); dropped"
                        );
                        continue;
                    }
                    let decoded = self.decoded(sample)?;
                    let made = hand_over(&decoded)?;
                    // The sample goes back to the decoder at once.
                    drop(decoded);
                    if picture.replace(made).is_some() {
                        log::warn!(
                            "The hardware H.264 decoder gave two pictures for one access \
                             unit; the later one is used"
                        );
                    }
                }
            }
        }
        Err(DecoderError::msg(
            "the hardware H.264 decoder did not ask for more input",
        ))
    }

    /// One `ProcessOutput` call on stream 0; the decoder provides the sample.
    fn process_output(&mut self) -> DecoderResult<Step> {
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        // SAFETY: one output buffer for stream 0, without a sample of ours
        // (the decoder provides its samples, checked with each output type);
        // `status` is a valid local.
        let result = unsafe {
            self.transform
                .ProcessOutput(0, &mut buffers, &raw mut status)
        };
        // SAFETY: the call has returned, so both fields hold references this
        // function owns (the decoder's sample, any event collection); each
        // is taken exactly once and dropped as an owned value.
        let (sample, _events) = unsafe {
            (
                ManuallyDrop::take(&mut buffers[0].pSample),
                ManuallyDrop::take(&mut buffers[0].pEvents),
            )
        };
        match result {
            Ok(()) => sample
                .map(Step::Sample)
                .ok_or_else(|| DecoderError::msg("the hardware H.264 decoder gave no sample")),
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Step::NeedMoreInput),
            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Step::StreamChange),
            Err(error) => Err(DecoderError::new("Media Foundation ProcessOutput", error)),
        }
    }

    /// The picture in `sample`: a slice of a D3D11 texture array, with the
    /// area of the current output type.
    fn decoded(&self, sample: IMFSample) -> DecoderResult<Decoded> {
        let not_on_gpu =
            || DecoderError::msg("the hardware H.264 decoder's picture is not on the GPU");
        let area = self.area.ok_or_else(|| {
            DecoderError::msg("the hardware H.264 decoder gave a picture before its size")
        })?;
        // SAFETY: returns a new reference to the sample's first buffer.
        let buffer = unsafe { sample.GetBufferByIndex(0) }
            .map_err(|error| DecoderError::new("the decoded picture's buffer", error))?;
        let buffer: IMFDXGIBuffer = buffer.cast().map_err(|_| not_on_gpu())?;
        // SAFETY: reads the subresource index of a live DXGI buffer.
        let slice = unsafe { buffer.GetSubresourceIndex() }
            .map_err(|error| DecoderError::new("the decoded picture's slice", error))?;
        let mut raw = std::ptr::null_mut();
        // SAFETY: GetResource writes an AddRef'ed pointer of the interface
        // asked for into `raw`, which `from_raw` takes over exactly once.
        let texture = unsafe {
            buffer
                .GetResource(&ID3D11Texture2D::IID, &raw mut raw)
                .ok()
                .filter(|()| !raw.is_null())
                .map(|()| ID3D11Texture2D::from_raw(raw))
        }
        .ok_or_else(not_on_gpu)?;
        Ok(Decoded {
            texture,
            slice,
            area,
            _sample: sample,
        })
    }

    /// Sets the first NV12 type the decoder offers on stream 0 and reads the
    /// picture's area from it: the coded size, cropped to the minimum display
    /// aperture when there is one.
    fn set_output_type(&mut self) -> Result<Samples, Failure> {
        for index in 0.. {
            // SAFETY: returns a new reference or MF_E_NO_MORE_TYPES.
            let candidate = match unsafe { self.transform.GetOutputAvailableType(0, index) } {
                Ok(candidate) => candidate,
                Err(error) if error.code() == MF_E_NO_MORE_TYPES => break,
                Err(error) => {
                    return Err(Failure::of("IMFTransform::GetOutputAvailableType", &error));
                }
            };
            // SAFETY: reads a GUID of the candidate type.
            if unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }.ok() != Some(MFVideoFormat_NV12) {
                continue;
            }
            // SAFETY: a type the transform offered for stream 0.
            unsafe { self.transform.SetOutputType(0, &candidate, 0) }
                .map_err(|error| Failure::of("IMFTransform::SetOutputType", &error))?;
            self.area = picture_area(&candidate);
            // Rare (the stream's first picture and each change of size):
            // the coded size and the picture's area, for the log (task 4.2
            // fix round).
            // SAFETY: reads a UINT64 of the type.
            let coded = unsafe { candidate.GetUINT64(&MF_MT_FRAME_SIZE) }
                .ok()
                .map(|packed| ((packed >> 32) as u32, packed as u32));
            log::info!(
                "Hardware H.264 decoder output: NV12, coded {coded:?}, picture {:?}",
                self.area
            );
            // SAFETY: fills a struct the call returns.
            let info = unsafe { self.transform.GetOutputStreamInfo(0) }
                .map_err(|error| Failure::of("IMFTransform::GetOutputStreamInfo", &error))?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                .cast_unsigned();
            return Ok(if info.dwFlags & provides != 0 {
                Samples::Provided
            } else {
                Samples::Wanted
            });
        }
        Err(Failure::new("an NV12 output type", E_UNEXPECTED))
    }
}

impl Drop for Transform {
    /// Ends streaming and detaches the device, best effort, so the decoder
    /// lets go of its GPU surfaces now rather than when COM gets to it.
    ///
    /// The decoder is dropped where the graphics tap is: on the session's
    /// task or where the connection ends, tokio threads that belong to the
    /// MTA. A drop cannot refuse: on a thread of another apartment the
    /// messages are skipped (and logged), and only the references are
    /// released, a direct call into the in-process object like every other
    /// `Release` of it.
    fn drop(&mut self) {
        if apartment() != Apartment::Multithreaded {
            log::warn!(
                "The hardware H.264 decoder was dropped outside COM's multithreaded \
                 apartment; it is released without ending its stream"
            );
            return;
        }
        for kind in [
            MFT_MESSAGE_NOTIFY_END_OF_STREAM,
            MFT_MESSAGE_NOTIFY_END_STREAMING,
            MFT_MESSAGE_SET_D3D_MANAGER,
        ] {
            let _ = message(&self.transform, kind, 0);
        }
        if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
            // SAFETY: the transform is not used after this.
            let _ = unsafe { shutdown.Shutdown() };
        }
    }
}

/// Whether the decoder hands over its own samples (the GPU's) or wants the
/// caller's (decoding in main memory).
enum Samples {
    Provided,
    Wanted,
}

/// The friendly name the system registers for the decoder MFT.
pub(super) fn friendly_name() -> String {
    MfPlat::get()
        .ok()
        .and_then(|mf| mf.transform_name(CLSID_MSH264DecoderMFT))
        .unwrap_or_else(|| FALLBACK_NAME.to_owned())
}

/// A DXGI device manager holding `device`.
fn device_manager(mf: &MfPlat, device: &Device) -> Result<IMFDXGIDeviceManager, Failure> {
    let (manager, token) = mf.device_manager()?;
    // SAFETY: `token` is the reset token this manager was created with; the
    // device is live and multithread protected.
    unsafe { manager.ResetDevice(device.raw(), token) }
        .map_err(|error| Failure::of("IMFDXGIDeviceManager::ResetDevice", &error))?;
    Ok(manager)
}

/// An H.264 input type: video, progressive, no size (the stream gives it).
fn h264_input(mf: &MfPlat) -> Result<IMFMediaType, Failure> {
    let input = mf.media_type()?;
    let failed = |error: windows::core::Error| Failure::of("the H.264 input type", &error);
    // SAFETY: a new, empty media type; the setters only write into it.
    unsafe {
        input
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(failed)?;
        input
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(failed)?;
        input
            .SetUINT32(
                &MF_MT_INTERLACE_MODE,
                MFVideoInterlace_Progressive.0.cast_unsigned(),
            )
            .map_err(failed)?;
        input
            .SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1)
            .map_err(failed)?;
    }
    Ok(input)
}

/// An input sample holding `bytes`, stamped `time`.
fn input_sample(mf: &MfPlat, bytes: &[u8], time: i64) -> Result<IMFSample, Failure> {
    let length = u32::try_from(bytes.len())
        .map_err(|_| Failure::new("an access unit below 4 GiB", E_UNEXPECTED))?;
    let failed = |step| move |error: windows::core::Error| Failure::of(step, &error);
    let buffer = mf.memory_buffer(length.max(1))?;
    let mut data = std::ptr::null_mut();
    // SAFETY: Lock gives a pointer to at least `length` writable bytes until
    // Unlock; exactly `bytes.len()` bytes are written, then it is unlocked
    // before anything else uses the buffer.
    unsafe {
        buffer
            .Lock(&raw mut data, None, None)
            .map_err(failed("IMFMediaBuffer::Lock"))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        buffer.Unlock().map_err(failed("IMFMediaBuffer::Unlock"))?;
        buffer
            .SetCurrentLength(length)
            .map_err(failed("IMFMediaBuffer::SetCurrentLength"))?;
    }
    let sample = mf.sample()?;
    // SAFETY: a new sample; the calls only set its fields and add the buffer.
    unsafe {
        sample
            .AddBuffer(&buffer)
            .map_err(failed("IMFSample::AddBuffer"))?;
        sample
            .SetSampleTime(time)
            .map_err(failed("IMFSample::SetSampleTime"))?;
        sample
            .SetSampleDuration(FRAME_TIME)
            .map_err(failed("IMFSample::SetSampleDuration"))?;
    }
    Ok(sample)
}

/// The picture's area in the decoder's textures for an NV12 output type:
/// the minimum display aperture when it lies inside the coded size, else the
/// coded size; `None` before the stream gave a size.
fn picture_area(media_type: &IMFMediaType) -> Option<Area> {
    // SAFETY: reads a UINT64 of the type.
    let packed = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let (coded_width, coded_height) = ((packed >> 32) as u32, packed as u32);
    let coded = Area {
        left: 0,
        top: 0,
        visible: PictureSize {
            width: coded_width,
            height: coded_height,
        },
    };
    let aperture = aperture(media_type).and_then(|area| {
        let left = u32::try_from(area.OffsetX.value).ok()?;
        let top = u32::try_from(area.OffsetY.value).ok()?;
        let width = u32::try_from(area.Area.cx).ok()?;
        let height = u32::try_from(area.Area.cy).ok()?;
        let inside = left
            .checked_add(width)
            .is_some_and(|right| right <= coded_width)
            && top
                .checked_add(height)
                .is_some_and(|bottom| bottom <= coded_height);
        (inside && width > 0 && height > 0).then_some(Area {
            left,
            top,
            visible: PictureSize { width, height },
        })
    });
    let area = aperture.unwrap_or(coded);
    (area.visible.width > 0 && area.visible.height > 0).then_some(area)
}

/// `MF_MT_MINIMUM_DISPLAY_APERTURE` of a type, if it holds one.
fn aperture(media_type: &IMFMediaType) -> Option<MFVideoArea> {
    let mut blob = [0u8; size_of::<MFVideoArea>()];
    let mut size = 0u32;
    // SAFETY: the buffer is as large as an MFVideoArea, and GetBlob fails if
    // the stored blob is larger.
    unsafe {
        media_type.GetBlob(
            &MF_MT_MINIMUM_DISPLAY_APERTURE,
            &mut blob,
            Some(&raw mut size),
        )
    }
    .ok()?;
    if size as usize != blob.len() {
        return None;
    }
    // SAFETY: `blob` holds exactly the bytes of an MFVideoArea, a plain
    // struct of integers for which every bit pattern is valid; read
    // unaligned because a byte array has no alignment.
    Some(unsafe { std::ptr::read_unaligned(blob.as_ptr().cast::<MFVideoArea>()) })
}

/// Sends `kind` with `param` to the transform.
fn message(
    transform: &IMFTransform,
    kind: MFT_MESSAGE_TYPE,
    param: usize,
) -> windows::core::Result<()> {
    // SAFETY: the messages sent here take no parameter, or for
    // SET_D3D_MANAGER a live device manager that the `Transform` keeps alive
    // (or 0, which detaches it).
    unsafe { transform.ProcessMessage(kind, param) }
}

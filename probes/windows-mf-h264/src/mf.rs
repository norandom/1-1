//! Media Foundation: the H.264 decoder MFTs on this machine, and a
//! synchronous decoder driven one access unit at a time.

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{E_INVALIDARG, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DESC, ID3D12Resource};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVDecVideoAcceleration_H264, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType,
    IMFSample, IMFShutdown, IMFTransform, MF_E_NO_MORE_TYPES, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE,
    MF_SA_D3D11_BINDFLAGS, MF_TRANSFORM_ASYNC, MF_TRANSFORM_FLAGS_Attribute,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_HARDWARE_URL_Attribute,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_MESSAGE_TYPE,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoArea,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, IUnknown, Interface, Param};

use crate::com::error_name;

/// `MF_SA_D3D12_AWARE` from the Windows SDK's `mfd3d12.h` (10.0.26100):
/// not in the `windows` 0.62 bindings.
pub const MF_SA_D3D12_AWARE: GUID = GUID::from_u128(0x77f0bacb_17a8_4a50_9a7d_a5cc09d39d44);

/// 100 ns units per frame at 60 frames per second.
pub const FRAME_TIME: i64 = 166_667;

/// Output samples a caller may hold before asking for another. The
/// decoder's DXVA surface array has 6 slices here; with 5 samples held
/// `ProcessOutput` blocks for good (seen with low latency off).
const MAX_HELD: usize = 4;

/// How the decoder is asked for low latency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LowLatency {
    Off,
    /// `ICodecAPI::SetValue(CODECAPI_AVLowLatencyMode, VT_UI4 1)`.
    CodecApi,
    /// `MF_LOW_LATENCY = 1` on the transform's attributes.
    Attribute,
    Both,
}

impl LowLatency {
    pub const ALL: [Self; 4] = [Self::Off, Self::CodecApi, Self::Attribute, Self::Both];

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::CodecApi => "codecapi",
            Self::Attribute => "attribute",
            Self::Both => "both",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.name() == text)
    }
}

/// An H.264 decoder MFT as registered.
#[derive(Clone, Debug)]
pub struct MftFacts {
    pub name: String,
    pub hardware_url: Option<String>,
    pub registration_flags: Option<u32>,
    pub is_async: Option<u32>,
    pub d3d11_aware: Option<u32>,
    pub d3d12_aware: Option<u32>,
}

fn string(attributes: &IMFAttributes, key: &GUID) -> Option<String> {
    // SAFETY: GetStringLength only reads the store.
    let length = unsafe { attributes.GetStringLength(key) }.ok()? as usize;
    let mut buffer = vec![0u16; length + 1];
    // SAFETY: the buffer holds `length` characters and the terminator.
    unsafe { attributes.GetString(key, &mut buffer, None) }.ok()?;
    Some(String::from_utf16_lossy(&buffer[..length]))
}

/// A UINT32 attribute, `None` when absent.
pub fn uint32(attributes: &IMFAttributes, key: &GUID) -> Option<u32> {
    // SAFETY: GetUINT32 only reads the store.
    unsafe { attributes.GetUINT32(key) }.ok()
}

fn uint64(attributes: &IMFAttributes, key: &GUID) -> Option<u64> {
    // SAFETY: GetUINT64 only reads the store.
    unsafe { attributes.GetUINT64(key) }.ok()
}

/// Every H.264 decoder MFT `MFTEnumEx` returns for `flags`, in its order.
pub fn enumerate_decoders(flags: MFT_ENUM_FLAG) -> Result<Vec<(IMFActivate, MftFacts)>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: the out pointers are valid; the array MFTEnumEx allocates is
    // read below and freed with CoTaskMemFree.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input),
            None,
            &mut list,
            &mut count,
        )
    }
    .context("MFTEnumEx")?;
    let mut found = Vec::new();
    for index in 0..count as usize {
        // SAFETY: `list` holds `count` initialised entries; each is moved
        // out exactly once before the array is freed.
        let activate = unsafe { std::ptr::read(list.add(index)) };
        if let Some(activate) = activate {
            let facts = activation_facts(&activate);
            found.push((activate, facts));
        }
    }
    if !list.is_null() {
        // SAFETY: the array was allocated by MFTEnumEx with CoTaskMemAlloc
        // and its entries have been moved out.
        unsafe { CoTaskMemFree(Some(list as *const c_void)) };
    }
    Ok(found)
}

fn activation_facts(activate: &IMFActivate) -> MftFacts {
    let mut facts = MftFacts {
        name: string(activate, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default(),
        hardware_url: string(activate, &MFT_ENUM_HARDWARE_URL_Attribute),
        registration_flags: uint32(activate, &MF_TRANSFORM_FLAGS_Attribute),
        is_async: uint32(activate, &MF_TRANSFORM_ASYNC),
        d3d11_aware: None,
        d3d12_aware: None,
    };
    if let Ok(transform) = activate_transform(activate)
        && let Some(attributes) = transform_attributes(&transform)
    {
        facts.is_async = uint32(&attributes, &MF_TRANSFORM_ASYNC).or(facts.is_async);
        facts.d3d11_aware = uint32(&attributes, &MF_SA_D3D11_AWARE);
        facts.d3d12_aware = uint32(&attributes, &MF_SA_D3D12_AWARE);
    }
    // SAFETY: ShutdownObject releases what ActivateObject created; the
    // transform above is no longer used.
    let _ = unsafe { activate.ShutdownObject() };
    facts
}

/// The transform an activation object creates.
pub fn activate_transform(activate: &IMFActivate) -> Result<IMFTransform> {
    // SAFETY: ActivateObject returns a new reference to the transform.
    unsafe { activate.ActivateObject::<IMFTransform>() }.context("ActivateObject")
}

/// The Microsoft H.264 decoder MFT (`CLSID_MSH264DecoderMFT`), the one
/// `MFTEnumEx` lists for H.264 on this machine.
pub fn microsoft_decoder() -> Result<IMFTransform> {
    // SAFETY: COM is initialised; the CLSID names an in-process server.
    unsafe {
        CoCreateInstance(
            &CLSID_MSH264DecoderMFT,
            None::<&IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    }
    .context("CoCreateInstance(CLSID_MSH264DecoderMFT)")
}

/// The transform's attribute store, if it has one.
pub fn transform_attributes(transform: &IMFTransform) -> Option<IMFAttributes> {
    // SAFETY: GetAttributes returns a new reference or an error.
    unsafe { transform.GetAttributes() }.ok()
}

/// A DXGI device manager holding `device` (a D3D11 or D3D12 device).
pub fn device_manager<P: Param<IUnknown>>(device: P) -> Result<IMFDXGIDeviceManager> {
    let mut token = 0u32;
    let mut manager = None;
    // SAFETY: both out pointers are valid for the call.
    unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
        .context("MFCreateDXGIDeviceManager")?;
    let manager = manager.context("no device manager")?;
    // SAFETY: `token` is the reset token this manager was created with.
    unsafe { manager.ResetDevice(device, token) }.context("IMFDXGIDeviceManager::ResetDevice")?;
    Ok(manager)
}

fn message(
    transform: &IMFTransform,
    kind: MFT_MESSAGE_TYPE,
    param: usize,
) -> windows::core::Result<()> {
    // SAFETY: the messages sent here take no parameter or, for
    // SET_D3D_MANAGER, a live device manager the caller keeps alive.
    unsafe { transform.ProcessMessage(kind, param) }
}

/// A `VARIANT` holding a `VT_UI4`.
pub fn variant_u32(value: u32) -> VARIANT {
    let mut variant = VARIANT::default();
    // SAFETY: a zeroed VARIANT; the tag and the matching union member are
    // written together, and VT_UI4 needs no clearing.
    unsafe {
        let inner = &mut variant.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    variant
}

/// A `VT_UI4` or `VT_BOOL` value read back from a `VARIANT`.
pub fn variant_value(variant: &VARIANT) -> Option<u32> {
    // SAFETY: the tag is read first and only the member it names is read.
    unsafe {
        let inner = &variant.Anonymous.Anonymous;
        match inner.vt {
            VT_UI4 => Some(inner.Anonymous.ulVal),
            VT_BOOL => Some(u32::from(inner.Anonymous.boolVal.0 != 0)),
            _ => None,
        }
    }
}

/// A `VARIANT` holding a `VT_BOOL`.
pub fn variant_bool(value: bool) -> VARIANT {
    let mut variant = VARIANT::default();
    // SAFETY: a zeroed VARIANT; the tag and the matching union member are
    // written together, and VT_BOOL needs no clearing.
    unsafe {
        let inner = &mut variant.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value { VARIANT_TRUE } else { VARIANT_FALSE };
    }
    variant
}

/// `ICodecAPI::SetValue` with a `VT_UI4`, and for 0 or 1 refused with
/// `E_INVALIDARG` again as a `VT_BOOL`. Returns the type that was taken.
pub fn codec_set(codec: &ICodecAPI, key: &GUID, value: u32) -> windows::core::Result<&'static str> {
    let as_number = variant_u32(value);
    // SAFETY: `as_number` is a valid VT_UI4 for the call's duration.
    match unsafe { codec.SetValue(key, &as_number) } {
        Ok(()) => Ok("VT_UI4"),
        Err(error) if error.code() == E_INVALIDARG && value <= 1 => {
            let as_bool = variant_bool(value == 1);
            // SAFETY: `as_bool` is a valid VT_BOOL for the call's duration.
            unsafe { codec.SetValue(key, &as_bool) }.map(|()| "VT_BOOL")
        }
        Err(error) => Err(error),
    }
}

/// `ICodecAPI::GetValue` as a number.
pub fn codec_get(codec: &ICodecAPI, key: &GUID) -> Option<u32> {
    // SAFETY: GetValue writes a VARIANT the caller owns.
    let variant = unsafe { codec.GetValue(key) }.ok()?;
    variant_value(&variant)
}

/// An input sample holding `bytes`, with a time and a duration.
pub fn input_sample(bytes: &[u8], time: i64) -> Result<IMFSample> {
    let length = u32::try_from(bytes.len()).context("sample too large")?;
    // SAFETY: a plain allocation.
    let buffer = unsafe { MFCreateMemoryBuffer(length.max(1)) }.context("MFCreateMemoryBuffer")?;
    let mut data = std::ptr::null_mut();
    // SAFETY: Lock yields a pointer to at least `length` bytes, written
    // below and released by Unlock before anything else uses the buffer.
    unsafe {
        buffer.Lock(&mut data, None, None).context("Lock")?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        buffer.Unlock().context("Unlock")?;
        buffer
            .SetCurrentLength(length)
            .context("SetCurrentLength")?;
    }
    // SAFETY: a plain allocation; the calls below only set its fields.
    unsafe {
        let sample = MFCreateSample().context("MFCreateSample")?;
        sample.AddBuffer(&buffer).context("AddBuffer")?;
        sample.SetSampleTime(time).context("SetSampleTime")?;
        sample
            .SetSampleDuration(FRAME_TIME)
            .context("SetSampleDuration")?;
        Ok(sample)
    }
}

/// An empty output sample with one memory buffer of `size` bytes, for
/// transforms that do not provide their own.
pub fn output_sample(size: u32) -> Result<IMFSample> {
    // SAFETY: plain allocations.
    unsafe {
        let buffer = MFCreateMemoryBuffer(size.max(1)).context("MFCreateMemoryBuffer")?;
        let sample = MFCreateSample().context("MFCreateSample")?;
        sample.AddBuffer(&buffer).context("AddBuffer")?;
        Ok(sample)
    }
}

/// The bytes of a sample in system memory.
pub fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    // SAFETY: ConvertToContiguousBuffer returns a new reference; Lock gives
    // `length` readable bytes until Unlock.
    unsafe {
        let buffer = sample
            .ConvertToContiguousBuffer()
            .context("ConvertToContiguousBuffer")?;
        let mut data = std::ptr::null_mut();
        let mut length = 0u32;
        buffer
            .Lock(&mut data, None, Some(&mut length))
            .context("Lock")?;
        let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
        buffer.Unlock().context("Unlock")?;
        Ok(bytes)
    }
}

/// What one `ProcessOutput` call gave.
pub enum Step {
    Sample(IMFSample),
    NeedMoreInput,
    StreamChange,
}

/// One `ProcessOutput` call on stream 0. `provided` is the caller's sample
/// for transforms that do not allocate their own.
pub fn process_output(transform: &IMFTransform, provided: Option<IMFSample>) -> Result<Step> {
    let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(provided),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0u32;
    // SAFETY: one output buffer for stream 0; `status` is valid.
    let result = unsafe { transform.ProcessOutput(0, &mut buffers, &mut status) };
    // SAFETY: the call has returned, so both fields hold references this
    // function owns (the caller's sample or the transform's, and any event
    // collection); each is taken exactly once.
    let (sample, _events) = unsafe {
        (
            ManuallyDrop::take(&mut buffers[0].pSample),
            ManuallyDrop::take(&mut buffers[0].pEvents),
        )
    };
    match result {
        Ok(()) => Ok(Step::Sample(
            sample.context("ProcessOutput gave no sample")?,
        )),
        Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Step::NeedMoreInput),
        Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Step::StreamChange),
        Err(error) => Err(error).context("ProcessOutput"),
    }
}

/// A decoded picture as the decoder hands it over. The sample is kept so
/// that the decoder does not reuse its surface while the probe copies it.
pub enum Picture {
    D3d11 {
        texture: ID3D11Texture2D,
        subresource: u32,
        desc: D3D11_TEXTURE2D_DESC,
        time: i64,
        _sample: IMFSample,
    },
    D3d12 {
        resource: ID3D12Resource,
        subresource: u32,
        desc: D3D12_RESOURCE_DESC,
        time: i64,
        sample: IMFSample,
    },
    Memory {
        bytes: Vec<u8>,
        time: i64,
    },
}

impl Picture {
    pub fn time(&self) -> i64 {
        match self {
            Self::D3d11 { time, .. } | Self::D3d12 { time, .. } | Self::Memory { time, .. } => {
                *time
            }
        }
    }
}

fn picture(sample: IMFSample) -> Result<Picture> {
    // SAFETY: reads a field of a live sample.
    let time = unsafe { sample.GetSampleTime() }.unwrap_or(-1);
    // SAFETY: returns a new reference to the sample's first buffer.
    let buffer = unsafe { sample.GetBufferByIndex(0) }.context("GetBufferByIndex")?;
    if let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() {
        // SAFETY: reads the subresource index of a live DXGI buffer.
        let subresource = unsafe { dxgi.GetSubresourceIndex() }.context("GetSubresourceIndex")?;
        if let Some(texture) = dxgi_resource::<ID3D11Texture2D>(&dxgi) {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: fills `desc`.
            unsafe { texture.GetDesc(&mut desc) };
            return Ok(Picture::D3d11 {
                texture,
                subresource,
                desc,
                time,
                _sample: sample,
            });
        }
        if let Some(resource) = dxgi_resource::<ID3D12Resource>(&dxgi) {
            // SAFETY: reads the description of a live resource.
            let desc = unsafe { resource.GetDesc() };
            return Ok(Picture::D3d12 {
                resource,
                subresource,
                desc,
                time,
                sample,
            });
        }
        bail!("a DXGI buffer that is neither a D3D11 texture nor a D3D12 resource");
    }
    Ok(Picture::Memory {
        bytes: sample_bytes(&sample)?,
        time,
    })
}

fn dxgi_resource<T: Interface>(buffer: &IMFDXGIBuffer) -> Option<T> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: GetResource writes an AddRef'ed pointer of the requested
    // interface, which `from_raw` takes over.
    unsafe {
        buffer.GetResource(&T::IID, &mut raw).ok()?;
        (!raw.is_null()).then(|| T::from_raw(raw))
    }
}

/// Size and crop of the decoder's NV12 output type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputFormat {
    pub frame_size: (u32, u32),
    /// `MF_MT_MINIMUM_DISPLAY_APERTURE`: offset and size.
    pub aperture: Option<(i32, i32, i32, i32)>,
    pub default_stride: Option<i32>,
}

fn output_format(media_type: &IMFMediaType) -> OutputFormat {
    let frame_size = uint64(media_type, &MF_MT_FRAME_SIZE)
        .map_or((0, 0), |packed| ((packed >> 32) as u32, packed as u32));
    let mut blob = [0u8; std::mem::size_of::<MFVideoArea>()];
    let mut size = 0u32;
    // SAFETY: the blob buffer is as large as an MFVideoArea; GetBlob fails
    // if the stored blob is larger.
    let aperture = unsafe {
        media_type
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, Some(&mut size))
            .ok()
            .map(|()| std::ptr::read_unaligned(blob.as_ptr().cast::<MFVideoArea>()))
    }
    .map(|area| {
        (
            i32::from(area.OffsetX.value),
            i32::from(area.OffsetY.value),
            area.Area.cx,
            area.Area.cy,
        )
    });
    OutputFormat {
        frame_size,
        aperture,
        default_stride: uint32(media_type, &MF_MT_DEFAULT_STRIDE).map(|stride| stride as i32),
    }
}

/// What setting up the decoder did, for the report.
#[derive(Clone, Debug, Default)]
pub struct Setup {
    pub is_async: Option<u32>,
    pub d3d11_aware: Option<u32>,
    pub d3d12_aware: Option<u32>,
    pub low_latency_codecapi: Option<String>,
    pub low_latency_attribute: Option<String>,
    pub low_latency_read_back: Option<u32>,
    pub set_d3d_manager: Option<String>,
    pub output_bind_flags_default: Option<u32>,
    pub provides_samples: bool,
}

/// The H.264 decoder MFT, synchronous, fed one access unit at a time.
pub struct MfDecoder {
    transform: IMFTransform,
    _manager: Option<IMFDXGIDeviceManager>,
    provides_samples: bool,
    output_size: u32,
    pub setup: Setup,
    pub format: OutputFormat,
    /// When false, each picture is released as soon as it came out (only
    /// its time is kept), so the decoder's own sample pool never runs dry.
    pub keep_pictures: bool,
    /// Prints each ProcessOutput call (`PROBE_TRACE=1`).
    trace: bool,
}

/// What one access unit (or a drain) produced.
#[derive(Default)]
pub struct Fed {
    /// The pictures, unless the decoder was told not to keep them.
    pub pictures: Vec<Picture>,
    /// The sample time of every picture that came out.
    pub times: Vec<i64>,
    /// Pictures that came in system memory rather than a GPU surface.
    pub in_memory: usize,
    pub stream_changes: usize,
    pub not_accepting: usize,
}

impl MfDecoder {
    /// Sets the transform up: low latency as asked, the device manager (if
    /// any) before the media types, H.264 in, NV12 out, streaming begun.
    pub fn new(
        transform: IMFTransform,
        manager: Option<&IMFDXGIDeviceManager>,
        low_latency: LowLatency,
        size: Option<(u32, u32)>,
    ) -> Result<Self> {
        Self::with_output_attributes(transform, manager, low_latency, size, &[])
    }

    /// As `new`, with UINT32 attributes set on output stream 0 before the
    /// media types (`MF_SA_D3D11_BINDFLAGS`, `MF_SA_D3D11_SHARED_WITHOUT_MUTEX`).
    pub fn with_output_attributes(
        transform: IMFTransform,
        manager: Option<&IMFDXGIDeviceManager>,
        low_latency: LowLatency,
        size: Option<(u32, u32)>,
        output_attributes: &[(GUID, u32)],
    ) -> Result<Self> {
        let mut setup = Setup::default();
        let attributes = transform_attributes(&transform);
        if let Some(attributes) = &attributes {
            setup.is_async = uint32(attributes, &MF_TRANSFORM_ASYNC);
            setup.d3d11_aware = uint32(attributes, &MF_SA_D3D11_AWARE);
            setup.d3d12_aware = uint32(attributes, &MF_SA_D3D12_AWARE);
        }
        if setup.is_async.unwrap_or(0) != 0 {
            bail!("an asynchronous MFT: this probe drives synchronous ones only");
        }
        let codec = transform.cast::<ICodecAPI>().ok();
        if matches!(low_latency, LowLatency::CodecApi | LowLatency::Both) {
            setup.low_latency_codecapi = Some(match &codec {
                Some(codec) => match codec_set(codec, &CODECAPI_AVLowLatencyMode, 1) {
                    Ok(kind) => format!("accepted as {kind}"),
                    Err(error) => format!("refused: {}", error_name(&error)),
                },
                None => "no ICodecAPI".to_owned(),
            });
        }
        if matches!(low_latency, LowLatency::Attribute | LowLatency::Both) {
            setup.low_latency_attribute = Some(match &attributes {
                // SAFETY: sets a UINT32 in the transform's own store.
                Some(attributes) => match unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) } {
                    Ok(()) => "set".to_owned(),
                    Err(error) => format!("refused: {}", error_name(&error)),
                },
                None => "no attribute store".to_owned(),
            });
        }
        setup.low_latency_read_back = codec
            .as_ref()
            .and_then(|codec| codec_get(codec, &CODECAPI_AVLowLatencyMode));
        if let Some(manager) = manager {
            let result = message(
                &transform,
                MFT_MESSAGE_SET_D3D_MANAGER,
                manager.as_raw() as usize,
            );
            setup.set_d3d_manager = Some(match &result {
                Ok(()) => "accepted".to_owned(),
                Err(error) => format!("refused: {}", error_name(error)),
            });
            result.context("MFT_MESSAGE_SET_D3D_MANAGER")?;
        }
        // SAFETY: GetOutputStreamAttributes returns a new reference or an
        // error; GetUINT32 only reads.
        let output_store = unsafe { transform.GetOutputStreamAttributes(0) }.ok();
        setup.output_bind_flags_default = output_store
            .as_ref()
            .and_then(|attributes| uint32(attributes, &MF_SA_D3D11_BINDFLAGS));
        for (key, value) in output_attributes {
            let store = output_store
                .as_ref()
                .context("no output stream attributes")?;
            // SAFETY: sets a UINT32 in the transform's own store.
            unsafe { store.SetUINT32(key, *value) }.context("output stream attribute")?;
        }

        // SAFETY: a new, empty media type; the setters only write it.
        let input = unsafe {
            let input = MFCreateMediaType().context("MFCreateMediaType")?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            input.SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1)?;
            if let Some((width, height)) = size {
                input.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(width) << 32) | u64::from(height),
                )?;
            }
            input
        };
        // SAFETY: a complete H.264 input type for stream 0.
        unsafe { transform.SetInputType(0, &input, 0) }.context("SetInputType")?;
        let mut decoder = Self {
            transform,
            _manager: manager.cloned(),
            provides_samples: false,
            output_size: 0,
            setup,
            format: OutputFormat::default(),
            keep_pictures: true,
            trace: std::env::var_os("PROBE_TRACE").is_some(),
        };
        decoder.set_nv12_output()?;
        message(&decoder.transform, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .context("NOTIFY_BEGIN_STREAMING")?;
        message(&decoder.transform, MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .context("NOTIFY_START_OF_STREAM")?;
        Ok(decoder)
    }

    fn set_nv12_output(&mut self) -> Result<()> {
        for index in 0.. {
            // SAFETY: returns a new reference or MF_E_NO_MORE_TYPES.
            let candidate = match unsafe { self.transform.GetOutputAvailableType(0, index) } {
                Ok(candidate) => candidate,
                Err(error) if error.code() == MF_E_NO_MORE_TYPES => break,
                Err(error) => return Err(error).context("GetOutputAvailableType"),
            };
            // SAFETY: reads a GUID of the candidate type.
            let subtype = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
            if subtype == MFVideoFormat_NV12 {
                // SAFETY: a type the transform offered for stream 0.
                unsafe { self.transform.SetOutputType(0, &candidate, 0) }
                    .context("SetOutputType")?;
                self.format = output_format(&candidate);
                // SAFETY: fills a struct.
                let info = unsafe { self.transform.GetOutputStreamInfo(0) }
                    .context("GetOutputStreamInfo")?;
                let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32;
                self.provides_samples = info.dwFlags & provides != 0;
                self.setup.provides_samples = self.provides_samples;
                self.output_size = info.cbSize;
                return Ok(());
            }
        }
        bail!("the decoder offers no NV12 output")
    }

    /// One access unit in; every picture the decoder gives before it asks
    /// for more input.
    pub fn decode(&mut self, access_unit: &[u8], time: i64) -> Result<Fed> {
        let sample = input_sample(access_unit, time)?;
        let mut fed = Fed::default();
        if self.trace {
            eprintln!("   [trace] ProcessInput at {time}");
        }
        loop {
            // SAFETY: a complete input sample for stream 0.
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(error) if error.code() == MF_E_NOTACCEPTING && fed.not_accepting < 4 => {
                    fed.not_accepting += 1;
                    self.pull(&mut fed)?;
                }
                Err(error) => return Err(error).context("ProcessInput"),
            }
        }
        self.pull(&mut fed)?;
        Ok(fed)
    }

    /// `MFT_MESSAGE_COMMAND_DRAIN` and whatever comes out after it.
    pub fn drain(&mut self) -> Result<Fed> {
        message(&self.transform, MFT_MESSAGE_COMMAND_DRAIN, 0).context("COMMAND_DRAIN")?;
        let mut fed = Fed::default();
        self.pull(&mut fed)?;
        Ok(fed)
    }

    fn pull(&mut self, fed: &mut Fed) -> Result<()> {
        loop {
            let provided = if self.provides_samples {
                None
            } else {
                Some(output_sample(self.output_size)?)
            };
            if self.trace {
                eprintln!(
                    "   [trace] ProcessOutput ({} picture(s) held by the caller)",
                    fed.pictures.len()
                );
            }
            if fed.pictures.len() >= MAX_HELD {
                bail!(
                    "the decoder gave {MAX_HELD} pictures for one call; holding more blocks \
                     ProcessOutput on its sample pool (use keep_pictures = false)"
                );
            }
            match process_output(&self.transform, provided)? {
                Step::Sample(sample) => {
                    let picture = picture(sample)?;
                    fed.times.push(picture.time());
                    fed.in_memory += usize::from(matches!(picture, Picture::Memory { .. }));
                    if self.keep_pictures {
                        fed.pictures.push(picture);
                    }
                }
                Step::NeedMoreInput => return Ok(()),
                Step::StreamChange => {
                    fed.stream_changes += 1;
                    self.set_nv12_output()?;
                }
            }
        }
    }

    /// Ends streaming, takes the device manager away
    /// (`MFT_MESSAGE_SET_D3D_MANAGER` with 0) and shuts the transform down
    /// if it has `IMFShutdown`. Returns what each step said.
    pub fn shut_down(self) -> Vec<String> {
        let mut steps = Vec::new();
        for (name, kind) in [
            ("NOTIFY_END_OF_STREAM", MFT_MESSAGE_NOTIFY_END_OF_STREAM),
            ("NOTIFY_END_STREAMING", MFT_MESSAGE_NOTIFY_END_STREAMING),
            ("SET_D3D_MANAGER(0)", MFT_MESSAGE_SET_D3D_MANAGER),
        ] {
            let outcome = message(&self.transform, kind, 0);
            steps.push(format!(
                "{name}: {}",
                outcome.map_or_else(|error| error_name(&error), |()| "ok".to_owned())
            ));
        }
        if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
            // SAFETY: the transform is not used after this.
            let outcome = unsafe { shutdown.Shutdown() };
            steps.push(format!(
                "IMFShutdown: {}",
                outcome.map_or_else(|error| error_name(&error), |()| "ok".to_owned())
            ));
        }
        steps
    }

    /// `CODECAPI_AVDecVideoAcceleration_H264` as the decoder reports it.
    pub fn acceleration(&self) -> Option<u32> {
        let codec = self.transform.cast::<ICodecAPI>().ok()?;
        codec_get(&codec, &CODECAPI_AVDecVideoAcceleration_H264)
    }
}

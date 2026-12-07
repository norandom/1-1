//! The Microsoft H.264 encoder MFT (software, synchronous), for test
//! streams shaped like a Windows host's: no B-frames, low latency, one
//! access unit per frame, one or several slices.

use anyhow::{Context, Result};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, CODECAPI_AVEncCommonQuality, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncSliceControlMode, CODECAPI_AVEncSliceControlSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFTransform,
    MF_E_NOTACCEPTING, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MFCreateMediaType, MFMediaType_Video,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_Quality, eAVEncH264VProfile_Base,
    eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{GUID, IUnknown, Interface};

use crate::com::error_name;
use crate::mf::{
    FRAME_TIME, Step, codec_set, input_sample, output_sample, process_output, sample_bytes,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum H264Profile {
    Baseline,
    Main,
    High,
}

impl H264Profile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Main => "main",
            Self::High => "high",
        }
    }
}

/// What an encoder stream is made with.
#[derive(Clone, Copy, Debug)]
pub struct EncoderSettings {
    pub profile: H264Profile,
    pub bitrate_bps: u32,
    pub gop: u32,
    /// Macroblock rows per slice; one slice per picture when `None`.
    pub rows_per_slice: Option<u32>,
}

/// The encoder, set up for one size.
pub struct MfEncoder {
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    provides_samples: bool,
    output_size: u32,
    /// Each setting tried and whether the encoder took it.
    pub notes: Vec<String>,
}

impl MfEncoder {
    pub fn new((width, height): (u32, u32), settings: EncoderSettings) -> Result<Self> {
        // SAFETY: COM is initialised; an in-process server.
        let transform: IMFTransform = unsafe {
            CoCreateInstance(
                &CLSID_MSH264EncoderMFT,
                None::<&IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
        }
        .context("CoCreateInstance(CLSID_MSH264EncoderMFT)")?;
        let codec = transform.cast::<ICodecAPI>().ok();
        let mut notes = Vec::new();
        let mut set = |name: &str, key: &GUID, value: u32| {
            let outcome = match &codec {
                Some(codec) => match codec_set(codec, key, value) {
                    Ok(kind) => format!("ok ({kind})"),
                    Err(error) => error_name(&error),
                },
                None => "no ICodecAPI".to_owned(),
            };
            notes.push(format!("{name}={value}: {outcome}"));
        };
        set("AVLowLatencyMode", &CODECAPI_AVLowLatencyMode, 1);
        set(
            "AVEncMPVDefaultBPictureCount",
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            0,
        );
        set("AVEncMPVGOPSize", &CODECAPI_AVEncMPVGOPSize, settings.gop);
        set(
            "AVEncCommonRateControlMode",
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_Quality.0 as u32,
        );
        set("AVEncCommonQuality", &CODECAPI_AVEncCommonQuality, 85);
        if settings.profile != H264Profile::Baseline {
            set("AVEncH264CABACEnable", &CODECAPI_AVEncH264CABACEnable, 1);
        }
        if let Some(rows) = settings.rows_per_slice {
            // Mode 2: the size is in macroblock rows.
            set("AVEncSliceControlMode", &CODECAPI_AVEncSliceControlMode, 2);
            set(
                "AVEncSliceControlSize",
                &CODECAPI_AVEncSliceControlSize,
                rows,
            );
        }
        let profile = match settings.profile {
            H264Profile::Baseline => eAVEncH264VProfile_Base,
            H264Profile::Main => eAVEncH264VProfile_Main,
            H264Profile::High => eAVEncH264VProfile_High,
        };
        let size = (u64::from(width) << 32) | u64::from(height);
        // SAFETY: new media types; the setters only write them.
        let (output, input) = unsafe {
            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, settings.bitrate_bps)?;
            output.SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1)?;
            output.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
            output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input.SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            (output, input)
        };
        // SAFETY: complete types for stream 0, output first as the encoder
        // requires.
        unsafe {
            transform
                .SetOutputType(0, &output, 0)
                .context("encoder SetOutputType")?;
            transform
                .SetInputType(0, &input, 0)
                .context("encoder SetInputType")?;
        }
        // SAFETY: fills a struct.
        let info = unsafe { transform.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo")?;
        let provides =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        // SAFETY: messages without parameters.
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(Self {
            transform,
            codec,
            provides_samples: info.dwFlags & provides != 0,
            output_size: info.cbSize.max(width * height * 2),
            notes,
        })
    }

    /// Asks for an IDR at the next frame.
    pub fn force_key_frame(&mut self) {
        if let Some(codec) = &self.codec
            && let Err(error) = codec_set(codec, &CODECAPI_AVEncVideoForceKeyFrame, 1)
        {
            self.notes
                .push(format!("AVEncVideoForceKeyFrame: {}", error_name(&error)));
        }
    }

    /// One NV12 frame in, the access units that came out.
    pub fn encode(&mut self, nv12: &[u8], index: usize) -> Result<Vec<Vec<u8>>> {
        let sample = input_sample(nv12, index as i64 * FRAME_TIME)?;
        let mut units = Vec::new();
        for _ in 0..4 {
            // SAFETY: a complete NV12 sample for stream 0.
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => {
                    self.pull(&mut units)?;
                    return Ok(units);
                }
                Err(error) if error.code() == MF_E_NOTACCEPTING => self.pull(&mut units)?,
                Err(error) => return Err(error).context("encoder ProcessInput"),
            }
        }
        anyhow::bail!("the encoder does not accept input")
    }

    /// Whatever the encoder still holds.
    pub fn drain(&mut self) -> Result<Vec<Vec<u8>>> {
        // SAFETY: a message without a parameter.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .context("encoder drain")?;
        let mut units = Vec::new();
        self.pull(&mut units)?;
        Ok(units)
    }

    fn pull(&mut self, units: &mut Vec<Vec<u8>>) -> Result<()> {
        loop {
            let provided = if self.provides_samples {
                None
            } else {
                Some(output_sample(self.output_size)?)
            };
            match process_output(&self.transform, provided)? {
                Step::Sample(sample) => units.push(sample_bytes(&sample)?),
                Step::NeedMoreInput => return Ok(()),
                Step::StreamChange => anyhow::bail!("encoder output type changed"),
            }
        }
    }
}

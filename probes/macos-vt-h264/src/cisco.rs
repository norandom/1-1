//! Cisco's OpenH264 2.7.0 as the app installs it: the decoder is the
//! reference the system decoder is compared with, the encoder makes the
//! test streams.

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, RateControlMode,
    UsageType,
};
use openh264::formats::{YUVSlices, YUVSource};

use crate::stream::I420;

/// Where the app keeps Cisco's library on macOS: the app data folder
/// (`~/Library/Application Support/com.drift.app`, or `ONE_ONE_APP_DATA` as
/// in the app's tests), then
/// `openh264/2.7.0/libopenh264-2.7.0-mac-arm64.dylib` (`cisco.rs`).
pub fn library_path() -> Result<PathBuf> {
    let data = match std::env::var_os("ONE_ONE_APP_DATA") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
            .join("Library")
            .join("Application Support")
            .join("com.drift.app"),
    };
    Ok(data
        .join("openh264")
        .join("2.7.0")
        .join("libopenh264-2.7.0-mac-arm64.dylib"))
}

/// The checked loader the app uses: `openh264` hashes the file against the
/// releases its bindings know before it opens it.
fn api() -> Result<OpenH264API> {
    let path = library_path()?;
    OpenH264API::from_blob_path(&path).map_err(|error| anyhow!("load {}: {error}", path.display()))
}

/// Cisco's decoder with the configuration upstream's `OpenH264Decoder`
/// uses (the default one).
pub struct CiscoDecoder {
    decoder: Decoder,
}

impl CiscoDecoder {
    pub fn load() -> Result<Self> {
        let decoder = Decoder::with_api_config(api()?, DecoderConfig::default())
            .map_err(|error| anyhow!("OpenH264 decoder: {error}"))?;
        Ok(Self { decoder })
    }

    /// One access unit in, the picture it yields (if any) as I420.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Option<I420>> {
        let picture = self
            .decoder
            .decode(access_unit)
            .map_err(|error| anyhow!("OpenH264 decode: {error}"))?;
        Ok(picture.map(|yuv| {
            let (width, height) = yuv.dimensions();
            let (y_stride, u_stride, v_stride) = yuv.strides();
            let rows = |plane: &[u8], stride: usize, w: usize, h: usize| -> Vec<u8> {
                (0..h)
                    .flat_map(|row| plane[row * stride..row * stride + w].iter().copied())
                    .collect()
            };
            I420 {
                width,
                height,
                y: rows(yuv.y(), y_stride, width, height),
                u: rows(yuv.u(), u_stride, width / 2, height / 2),
                v: rows(yuv.v(), v_stride, width / 2, height / 2),
            }
        }))
    }
}

/// What an OpenH264 test stream is encoded with.
#[derive(Clone, Copy, Debug)]
pub struct CiscoStreamSettings {
    pub intra_period: u32,
    /// Bytes per slice; several slices per picture when set.
    pub max_slice_bytes: Option<u32>,
    pub bitrate_bps: u32,
}

/// Encodes `frames` pictures with Cisco's encoder (screen content, real
/// time, baseline, no frame skipping): one access unit per frame.
pub fn encode(
    frames: impl Iterator<Item = I420>,
    settings: CiscoStreamSettings,
) -> Result<Vec<Vec<u8>>> {
    let mut config = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .profile(Profile::Baseline)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(settings.bitrate_bps))
        .max_frame_rate(FrameRate::from_hz(60.0))
        .skip_frames(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(settings.intra_period));
    if let Some(bytes) = settings.max_slice_bytes {
        config = config.max_slice_len(bytes);
    }
    let mut encoder = Encoder::with_api_config(api()?, config)
        .map_err(|error| anyhow!("OpenH264 encoder: {error}"))?;
    let mut units = Vec::new();
    for frame in frames {
        let source = YUVSlices::new(
            (&frame.y, &frame.u, &frame.v),
            (frame.width, frame.height),
            (frame.width, frame.width / 2, frame.width / 2),
        );
        let bitstream = encoder
            .encode(&source)
            .map_err(|error| anyhow!("OpenH264 encode: {error}"))?;
        units.push(bitstream.to_vec());
    }
    Ok(units)
}

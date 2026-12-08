//! For tests that make the system decoder on a real adapter: the DXGI
//! adapters of the machine (the hardware ones and the software one, WARP),
//! and the one rule for when such a test may skip.
//!
//! A hardware test skips only where the machine has no hardware H.264
//! decoder ([`no_decoder_here`]), and never with `ONE_ONE_REQUIRE_HW_H264=1`.
//! Every other reason the decoder is not made fails the test: a skip would
//! hide a broken decoder (one that refuses low latency, say) on a machine
//! that has one.

use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_UNSUPPORTED,
    IDXGIAdapter1, IDXGIFactory4,
};

use super::{Decoder, Unavailable};
use crate::renderer::display_path::AdapterLuid;
use crate::renderer::picture::PictureSize;

/// A fixture made with Cisco's OpenH264 2.7.0 encoder (see the decoder's
/// tests): 8 access units, IDR pictures at 0 and 4, coded 144x96 and
/// cropped to 136x88.
pub(crate) const TINY: &[u8] = include_bytes!("fixtures/tiny-136x88.264");
pub(crate) const TINY_SIZE: PictureSize = PictureSize {
    width: 136,
    height: 88,
};

/// A fixture as [`TINY`]: 4 access units, an IDR picture at 0, coded and
/// shown at 96x64.
pub(crate) const SMALL: &[u8] = include_bytes!("fixtures/tiny-96x64.264");
pub(crate) const SMALL_SIZE: PictureSize = PictureSize {
    width: 96,
    height: 64,
};

/// Set to `1`: a hardware test that would skip for want of a hardware H.264
/// decoder fails instead, so a machine that should have one proves it.
pub(crate) const REQUIRE_HARDWARE: &str = "ONE_ONE_REQUIRE_HW_H264";

/// An adapter's LUID and its name.
#[derive(Debug, Clone)]
pub(crate) struct Adapter {
    pub luid: AdapterLuid,
    pub name: String,
    software: bool,
}

/// Every adapter DXGI lists, in its order.
fn adapters() -> Vec<Adapter> {
    // SAFETY: no preconditions; returns a new factory.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory4>() }) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for index in 0.. {
        // SAFETY: EnumAdapters1 answers DXGI_ERROR_NOT_FOUND past the last.
        match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => found.extend(describe(&adapter)),
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(_) => break,
        }
    }
    found
}

fn describe(adapter: &IDXGIAdapter1) -> Option<Adapter> {
    // SAFETY: a live adapter; GetDesc1 only fills the struct it returns.
    let desc = unsafe { adapter.GetDesc1() }.ok()?;
    let end = desc
        .Description
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(desc.Description.len());
    Some(Adapter {
        luid: AdapterLuid {
            low: desc.AdapterLuid.LowPart,
            high: desc.AdapterLuid.HighPart,
        },
        name: String::from_utf16_lossy(&desc.Description[..end]),
        software: desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0.cast_unsigned() != 0,
    })
}

/// The adapters that are not software ones.
pub(crate) fn hardware_adapters() -> Vec<Adapter> {
    adapters()
        .into_iter()
        .filter(|adapter| !adapter.software)
        .collect()
}

/// The software adapter, WARP ("Microsoft Basic Render Driver"), which every
/// Windows has.
pub(crate) fn software_adapter() -> Adapter {
    // SAFETY: no preconditions; returns a new factory.
    let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }.expect("a DXGI factory");
    // SAFETY: the factory is live; returns a new reference.
    let warp: IDXGIAdapter1 = unsafe { factory.EnumWarpAdapter() }.expect("the WARP adapter");
    describe(&warp).expect("WARP describes itself")
}

/// Whether `why` means that the adapter, or the machine, has no hardware
/// H.264 decoder: no D3D11 video device (`DXGI_ERROR_UNSUPPORTED`, the
/// software adapter's answer), no DXVA H.264 profile writing NV12, no NV12
/// sharing, no decoder MFT, no Media Foundation. The only reasons a hardware
/// test may skip for.
pub(crate) fn no_decoder_here(why: &Unavailable) -> bool {
    match why {
        Unavailable::NoVideoDevice(failure) => failure.code() == DXGI_ERROR_UNSUPPORTED,
        Unavailable::NoH264Profile
        | Unavailable::NoSharedNv12
        | Unavailable::NoDecoder(_)
        | Unavailable::NoMediaFoundation(_) => true,
        Unavailable::NoAdapter
        | Unavailable::UnnamedAdapter
        | Unavailable::NoneFree
        | Unavailable::Apartment
        | Unavailable::Startup(_)
        | Unavailable::AdapterGone(_)
        | Unavailable::Asynchronous
        | Unavailable::LowLatency
        | Unavailable::DeviceRefused(_)
        | Unavailable::NotAccelerated
        | Unavailable::Setup(_) => false,
    }
}

/// What a test does where the machine has no hardware decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WithoutDecoder {
    /// Print a "skipped:" line and pass.
    Skip,
    /// Fail: `ONE_ONE_REQUIRE_HW_H264=1`.
    Fail,
}

impl WithoutDecoder {
    /// As `ONE_ONE_REQUIRE_HW_H264` says now.
    pub(crate) fn from_env() -> Self {
        match std::env::var(REQUIRE_HARDWARE).as_deref() {
            Ok("1") => Self::Fail,
            _ => Self::Skip,
        }
    }

    /// Skips with `reasons`, or panics with them.
    ///
    /// # Panics
    ///
    /// When skipping is not allowed.
    pub(crate) fn skip(self, reasons: &str) {
        assert!(
            self == Self::Skip,
            "{REQUIRE_HARDWARE}=1 and no hardware H.264 decoder: {reasons}"
        );
        eprintln!("skipped: no hardware H.264 decoder ({reasons})");
    }
}

/// The system decoder on this machine's first hardware adapter that has one,
/// with that adapter; `None`, after a "skipped:" line, where no hardware
/// adapter has one for a reason [`no_decoder_here`] accepts.
///
/// # Panics
///
/// When a hardware adapter fails to make the decoder for any other reason,
/// and instead of skipping when `ONE_ONE_REQUIRE_HW_H264=1`.
pub(crate) fn hardware_decoder_or_skip() -> Option<(Adapter, Decoder)> {
    let mut reasons = Vec::new();
    for adapter in hardware_adapters() {
        match Decoder::new(adapter.luid) {
            Ok(decoder) => return Some((adapter, decoder)),
            Err(why) if no_decoder_here(&why) => reasons.push(format!("{}: {why}", adapter.name)),
            Err(why) => panic!(
                "{}: the system decoder was not made, and not for want of one: {why} ({why:?})",
                adapter.name
            ),
        }
    }
    if reasons.is_empty() {
        reasons.push("no hardware adapter".to_owned());
    }
    WithoutDecoder::from_env().skip(&reasons.join("; "));
    None
}

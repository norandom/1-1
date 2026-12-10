//! For tests that make the macOS decoder: the fixtures it decodes — the
//! Windows decoder's, whose pictures Cisco's decoder gives the hashes —
//! and the rule for when such a test may skip.
//!
//! VideoToolbox is part of macOS and picks its GPU itself, so the decoder
//! is made whenever the layer can name an adapter, and the only reason
//! the hook answers "not available" is a layer that has no GPU device
//! yet, which no test that decodes meets. A hardware test therefore never
//! skips on this machine's merits; `ONE_ONE_REQUIRE_HW_H264` keeps the
//! meaning it has on Windows, where CI's runners have no hardware
//! decoder.

use crate::rdp::h264::hardware::NotAvailable;
use crate::rdp::h264::picture::PictureDecoder;
use crate::renderer::display_path::RenderAdapter;
use crate::renderer::picture::PictureSize;

use super::Unavailable;

/// A fixture made with Cisco's OpenH264 2.7.0 encoder (see the decoder's
/// tests): 8 access units, IDR pictures at 0 and 4, coded 144x96 and
/// cropped to 136x88.
pub(crate) const TINY: &[u8] = include_bytes!("../media_foundation/fixtures/tiny-136x88.264");
pub(crate) const TINY_SIZE: PictureSize = PictureSize {
    width: 136,
    height: 88,
};

/// A fixture as [`TINY`]: 4 access units, an IDR picture at 0, coded and
/// shown at 96x64.
pub(crate) const SMALL: &[u8] = include_bytes!("../media_foundation/fixtures/tiny-96x64.264");
pub(crate) const SMALL_SIZE: PictureSize = PictureSize {
    width: 96,
    height: 64,
};

/// Set to `1`: a hardware test that would skip for want of a hardware
/// H.264 decoder fails instead, so a machine that should have one proves
/// it.
pub(crate) const REQUIRE_HARDWARE: &str = "ONE_ONE_REQUIRE_HW_H264";

/// Whether `why` means that the machine has no hardware H.264 decoder: the
/// only reason a hardware test may skip for. On macOS that is a layer
/// with no GPU device yet, which no test that decodes meets.
pub(crate) fn no_decoder_here(why: &Unavailable) -> bool {
    matches!(why, Unavailable::NoAdapter)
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

/// The system decoder on this machine, made through the hook as the
/// connection makes it; `None`, after a "skipped:" line, only where the
/// hook's reason is one [`no_decoder_here`] accepts.
///
/// # Panics
///
/// When the decoder is not made for any other reason, and instead of
/// skipping when `ONE_ONE_REQUIRE_HW_H264=1`.
pub(crate) fn hardware_decoder_or_skip() -> Option<Box<dyn PictureDecoder>> {
    match super::hardware_decoder(RenderAdapter::Unnamed) {
        Ok(decoder) => Some(decoder),
        Err(NotAvailable::VideoToolbox(why)) if no_decoder_here(&why) => {
            WithoutDecoder::from_env().skip(&why.to_string());
            None
        }
        Err(other) => {
            panic!("the system decoder was not made, and not for want of one: {other} ({other:?})")
        }
    }
}

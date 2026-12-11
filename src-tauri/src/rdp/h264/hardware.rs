//! The platform's hardware H.264 decoder as the decoder search meets it
//! (spec rdp-h264-zero-copy, step 2; requirements 3.1 to 3.4, 7.2; task
//! 7.2): one hook per platform, each made for the adapter that renders the
//! native layer: on Windows the system's decoder (task 8.2,
//! `media_foundation`); on macOS the system's decoder through VideoToolbox
//! (task 9.2, `video_toolbox`); on Linux the VA-API decoder of GStreamer
//! in its surfaces mode (task 10.1, `gstreamer`), where the `vaapi`
//! feature is built.
//!
//! A decoder that cannot be made is not an error of the connection: the
//! search goes on to the decoders of `rdp-terminal-graphics`, and the
//! pictures take step 1 or today's path (requirements 3.4, 5.1).
//!
//! A decoder that fails while a session runs (task 7.3) cannot be replaced
//! mid-stream, since the next decoder lacks the pictures the stream refers
//! to: the session reconnects once by itself, and the host is kept in
//! [`FailedHosts`], so that no later connection to it, of any session, tries
//! the hardware decoder until the app restarts (maintainer decision of 5
//! December 2026).

use std::collections::HashSet;
use std::fmt;
use std::sync::{Mutex, PoisonError};

use ironrdp_egfx::decode::DecoderError;

use crate::rdp::h264::picture::{HostDecoder, PictureDecoder};
use crate::renderer::display_path::RenderAdapter;

/// Why the platform's hardware decoder was not made for a connection. The
/// search logs it and goes on; the session details then name the decoder
/// that was found, as before step 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAvailable {
    /// This platform's hardware decoder is not built (a platform without
    /// step 2, requirement 7.2; Linux without the `vaapi` feature).
    #[cfg_attr(
        all(
            not(test),
            any(
                windows,
                target_os = "macos",
                all(target_os = "linux", feature = "vaapi")
            )
        ),
        expect(
            dead_code,
            reason = "Windows has its decoder (task 8.2), macOS its VideoToolbox one \
                       (task 9.2) and Linux the VA-API one (task 10.1); without the \
                       `vaapi` feature and in the tests this answer is made"
        )
    )]
    NotBuilt,
    /// The Windows decoder could not be made for the render adapter (task
    /// 8.2): no hardware decoder there, none free, or the system's decoder
    /// refused the setup.
    #[cfg(windows)]
    MediaFoundation(super::media_foundation::Unavailable),
    /// The macOS decoder could not be made for the layer (task 9.2): the
    /// layer has no GPU device yet, so no adapter is known.
    #[cfg(target_os = "macos")]
    VideoToolbox(super::video_toolbox::Unavailable),
    /// The VA-API decoder could not be made for the layer (task 10.1): the
    /// coarse reason; which part of GStreamer failed is in the log.
    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    Vaapi(super::gstreamer::NotMade),
}

impl fmt::Display for NotAvailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotBuilt => f.write_str("no hardware decoder is built for this platform"),
            #[cfg(windows)]
            Self::MediaFoundation(why) => write!(f, "{why}"),
            #[cfg(target_os = "macos")]
            Self::VideoToolbox(why) => write!(f, "{why}"),
            #[cfg(all(target_os = "linux", feature = "vaapi"))]
            Self::Vaapi(why) => write!(f, "{why}"),
        }
    }
}

/// The platform's hardware decoder for `adapter`, the adapter that renders
/// the native layer, handing over surfaces that adapter can import; or why
/// there is none (none on the system, none free for a further session).
pub fn platform_decoder(adapter: RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable> {
    #[cfg(windows)]
    {
        super::media_foundation::hardware_decoder(adapter)
    }
    #[cfg(target_os = "macos")]
    {
        super::video_toolbox::hardware_decoder(adapter)
    }
    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    {
        super::gstreamer::hardware_decoder(adapter)
    }
    #[cfg(not(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", feature = "vaapi")
    )))]
    {
        let _ = adapter;
        Err(NotAvailable::NotBuilt)
    }
}

/// A host as the user entered it: its name or address, and its port. Names
/// that differ only in letter case are one host. Not resolved: a name stands
/// for what the user connects to, whatever addresses it has.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostKey {
    host: String,
    port: u16,
}

impl HostKey {
    pub fn new(host: &str, port: u16) -> Self {
        Self {
            host: host.trim().to_ascii_lowercase(),
            port,
        }
    }
}

impl fmt::Display for HostKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} port {}", self.host, self.port)
    }
}

/// A decode failure of the platform's hardware decoder while a session ran
/// (task 7.3): the decoder's name and what failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderFailed {
    decoder: String,
    error: String,
}

impl DecoderFailed {
    /// `decoder` failed with `error`, from its own `decode` or while its
    /// picture was handed over as planes.
    pub fn new(decoder: &str, error: &DecoderError) -> Self {
        let error = error.to_string();
        let error = error.strip_prefix("decoder error: ").unwrap_or(&error);
        Self {
            decoder: decoder.to_owned(),
            error: error.to_owned(),
        }
    }
}

impl fmt::Display for DecoderFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed: {}", self.decoder, self.error)
    }
}

/// Whether a host was marked now or before ([`FailedHosts::mark`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marked {
    Now,
    Before,
}

/// The hosts on which the platform's hardware decoder failed while a session
/// ran (task 7.3). Every connection reads it before its decoder search, so a
/// marked host gets the decoders of `rdp-terminal-graphics` from then on, in
/// every session, until the app restarts. One per process, held by the
/// session manager; never written to disk.
#[derive(Debug, Default)]
pub struct FailedHosts {
    hosts: Mutex<HashSet<HostKey>>,
}

impl FailedHosts {
    /// Marks `host`: its hardware decoder failed.
    pub fn mark(&self, host: HostKey) -> Marked {
        if self.locked().insert(host) {
            Marked::Now
        } else {
            Marked::Before
        }
    }

    /// Whether the hardware decoder may be tried for `host`.
    pub fn decoder_on(&self, host: &HostKey) -> HostDecoder {
        if self.locked().contains(host) {
            HostDecoder::FailedEarlier
        } else {
            HostDecoder::Usable
        }
    }

    /// The set; an insert or a lookup cannot leave it half changed, so a
    /// panic elsewhere while it was held does not make it unusable.
    fn locked(&self) -> std::sync::MutexGuard<'_, HashSet<HostKey>> {
        self.hosts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Task 7.3: the key is the host as entered, letter case aside, and its
    // port; another port, or another name for the same address, is another
    // host. Marking is for good and says whether it was new.
    #[test]
    fn a_host_is_its_name_as_entered_and_its_port() {
        let hosts = FailedHosts::default();
        let marked = HostKey::new("Desk.Example", 3389);
        assert_eq!(hosts.decoder_on(&marked), HostDecoder::Usable);
        assert_eq!(hosts.mark(marked.clone()), Marked::Now);
        assert_eq!(
            hosts.mark(HostKey::new(" desk.example ", 3389)),
            Marked::Before
        );
        for same in [
            HostKey::new("desk.example", 3389),
            HostKey::new("DESK.EXAMPLE ", 3389),
        ] {
            assert_eq!(
                hosts.decoder_on(&same),
                HostDecoder::FailedEarlier,
                "{same}"
            );
        }
        for other in [
            HostKey::new("desk.example", 3390),
            HostKey::new("desk", 3389),
            HostKey::new("10.0.0.51", 3389),
        ] {
            assert_eq!(hosts.decoder_on(&other), HostDecoder::Usable, "{other}");
        }
        assert_eq!(marked.to_string(), "desk.example port 3389");
    }

    #[test]
    fn a_failure_names_the_decoder_and_what_failed() {
        let failed = DecoderFailed::new(
            "Microsoft H264 Video Decoder MFT (hardware, GPU)",
            &DecoderError::msg("the hardware H.264 decoder gave no picture for the access unit"),
        );
        assert_eq!(
            failed.to_string(),
            "Microsoft H264 Video Decoder MFT (hardware, GPU) failed: the hardware H.264 decoder \
             gave no picture for the access unit"
        );
    }
}

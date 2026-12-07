//! The platform's hardware H.264 decoder as the decoder search meets it
//! (spec rdp-h264-zero-copy, step 2; requirements 3.1 to 3.4, 7.2; task
//! 7.2): one hook per platform, each made for the adapter that renders the
//! native layer: on Windows the system's decoder (task 8.2,
//! `media_foundation`); on macOS and Linux "not available" until their tasks
//! fill the hook in (9.2, `video_toolbox`; 10.1, the VA-API decoder of
//! `gstreamer`).
//!
//! A decoder that cannot be made is not an error of the connection: the
//! search goes on to the decoders of `rdp-terminal-graphics`, and the
//! pictures take step 1 or today's path (requirements 3.4, 5.1).

use std::fmt;

use crate::rdp::h264::picture::PictureDecoder;
use crate::renderer::display_path::RenderAdapter;

/// Why the platform's hardware decoder was not made for a connection. The
/// search logs it and goes on; the session details then name the decoder
/// that was found, as before step 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotAvailable {
    /// This platform's hardware decoder is not built yet, or never will be
    /// (a platform without step 2, requirement 7.2).
    #[cfg_attr(
        all(windows, not(test)),
        expect(
            dead_code,
            reason = "Windows has its decoder (task 8.2); macOS and Linux answer this until 9.2 and 10.1"
        )
    )]
    NotBuilt,
    /// The Windows decoder could not be made for the render adapter (task
    /// 8.2): no hardware decoder there, none free, or the system's decoder
    /// refused the setup.
    #[cfg(windows)]
    MediaFoundation(super::media_foundation::Unavailable),
}

impl fmt::Display for NotAvailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotBuilt => f.write_str("no hardware decoder is built for this platform yet"),
            #[cfg(windows)]
            Self::MediaFoundation(why) => write!(f, "{why}"),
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

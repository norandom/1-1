//! H.264 decoders (spec rdp-terminal-graphics, requirements 5 and 6).
//!
//! `cisco` keeps Cisco's prebuilt OpenH264: which release matches the
//! bindings, where it is stored, and the download the user asks for.
//! `connection` loads it for a connection to a host set to H.264 and decides
//! the graphics choice in force. `gstreamer` decodes with VA-API on Linux
//! when GStreamer is installed, before Cisco's is tried. `picture` chooses
//! how the pictures reach the screen and holds the decoder seam that yields
//! them (spec rdp-h264-zero-copy).

pub mod cisco;
pub mod connection;
#[cfg(all(feature = "vaapi", target_os = "linux"))]
pub mod gstreamer;
pub mod picture;

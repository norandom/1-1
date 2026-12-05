//! H.264 decoders (spec rdp-terminal-graphics, requirements 5 and 6).
//!
//! `cisco` keeps Cisco's prebuilt OpenH264: which release matches the
//! bindings, where it is stored, and the download the user asks for.
//! Loading it into the graphics pipeline is task 8.

pub mod cisco;

//! The macOS hardware H.264 decoder (spec rdp-h264-zero-copy, step 2): a
//! VideoToolbox decompression session with IOSurface-backed NV12 output
//! (task 9.2). Until then the hook answers "not available", and the decoder
//! search goes on to Cisco's decoder.

use crate::rdp::h264::hardware::NotAvailable;
use crate::rdp::h264::picture::PictureDecoder;
use crate::renderer::display_path::RenderAdapter;

/// The hook of the decoder search (task 7.2): the decoder for `adapter`, the
/// adapter that renders the native layer, which macOS does not name yet
/// (`RenderAdapter::Unnamed`; task 9.2 decides whether it needs a name).
/// Task 9.2 fills it in.
pub fn hardware_decoder(_adapter: RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable> {
    Err(NotAvailable::NotBuilt)
}

//! The Windows hardware H.264 decoder (spec rdp-h264-zero-copy, step 2):
//! the system's Media Foundation decoder on a D3D11 device of the render
//! adapter, its pictures copied on the GPU into a pool of shareable NV12
//! textures (task 8.2; the recipe is in `probes/windows-mf-h264/
//! results-2026-12-07.md`, "For 8.2 and 8.3"). Until then the hook answers
//! "not available", and the decoder search goes on to Cisco's decoder.

use crate::rdp::h264::hardware::NotAvailable;
use crate::rdp::h264::picture::PictureDecoder;
use crate::renderer::display_path::RenderAdapter;

/// The hook of the decoder search (task 7.2): the decoder for `adapter`,
/// whose LUID (`RenderAdapter::Luid`) names the DXGI adapter to make the
/// D3D11 device on. Task 8.2 fills it in; it answers "not available" where
/// the adapter has no hardware decoder or none is free.
pub fn hardware_decoder(_adapter: RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable> {
    Err(NotAvailable::NotBuilt)
}

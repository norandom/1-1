//! A surface's 4:4:4 picture between the GPU state and upstream's
//! `Yuv444Frame`, whose planes are private: upstream's frame is reached
//! through its public views only. Towards the GPU, `split` gives the two
//! views of the whole picture; towards upstream, the state's texels are
//! packed into the two views of the AVC444 layout, the inverse of `split`,
//! and applied over the whole surface.
//!
//! Applied over [`whole`], a main view writes luma up to the block area's
//! right edge, which upstream reaches too (one column beyond an odd width),
//! and chroma over the whole block area; the auxiliary view of the AVC444
//! layout writes every other chroma sample there. No view writes anything
//! else, so both directions keep every sample either side can hold.

use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::decode::{DecoderError, Yuv420Frame};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::HandOverError;
use crate::renderer::picture::SurfaceRect;
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

/// Pixels per macroblock side, to which upstream pads its planes.
const MACROBLOCK: usize = 16;

/// Bytes of a state texel: Y, U, V and an unused alpha.
const TEXEL_BYTES: usize = 4;

/// The byte of each sample within a state texel.
const Y: usize = 0;
const U: usize = 1;
const V: usize = 2;

/// A rectangle over every surface: upstream clips its right and bottom
/// edges to the picture.
pub(super) fn whole() -> SurfaceRect {
    SurfaceRect::whole()
}

/// `frame`'s two views in the AVC444 layout, as planes in main memory of
/// the padded picture's size.
pub(super) fn views_of(frame: &Yuv444Frame) -> Result<(YuvFrame, YuvFrame), DecoderError> {
    let (main, auxiliary) = frame.split(Avc444Layout::V1)?;
    Ok((planes_of(&main)?, planes_of(&auxiliary)?))
}

/// `view`'s visible planes, tight.
pub(super) fn planes_of(view: &Yuv420Frame) -> Result<YuvFrame, DecoderError> {
    let (width, height) = (u32::from(view.width()), u32::from(view.height()));
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let luma_rows = (0..height as usize).map(|row| view.luma_row(row));
    let u_rows = (0..chroma_height as usize).map(|row| view.u_row(row));
    let v_rows = (0..chroma_height as usize).map(|row| view.v_row(row));
    let chroma_bytes = chroma_width as usize * chroma_height as usize;
    Ok(YuvFrame {
        width,
        height,
        y: tight(luma_rows, width as usize * height as usize)?,
        y_stride: width,
        chroma: Chroma::Planar {
            u: tight(u_rows, chroma_bytes)?,
            v: tight(v_rows, chroma_bytes)?,
        },
        chroma_stride: chroma_width,
        // Not read: upstream's AVC444 conversion has its own transform.
        matrix: YuvMatrix::Bt709FullRdpegfx,
    })
}

/// `rows` one after the other, which must make `bytes` bytes.
fn tight<'v>(
    rows: impl Iterator<Item = Option<&'v [u8]>>,
    bytes: usize,
) -> Result<Vec<u8>, DecoderError> {
    let plane: Vec<u8> = rows.flatten().flatten().copied().collect();
    if plane.len() == bytes {
        Ok(plane)
    } else {
        Err(DecoderError::msg("a split view lacks rows"))
    }
}

/// Upstream's frame of a `surface` sized surface holding `texels`, the
/// state's padded texture as tight rows.
pub(super) fn frame_from_texels(
    surface: (u16, u16),
    texels: &[u8],
) -> Result<Yuv444Frame, HandOverError> {
    let (width, height) = surface;
    let stride = usize::from(width).next_multiple_of(MACROBLOCK);
    let rows = usize::from(height).next_multiple_of(MACROBLOCK);
    let needed = stride * rows * TEXEL_BYTES;
    if texels.len() != needed {
        return Err(HandOverError::Length {
            width,
            height,
            got: texels.len(),
            needed,
        });
    }
    let upstream = |error: DecoderError| HandOverError::Upstream(error.to_string());
    let (Ok(view_width), Ok(view_height)) = (u16::try_from(stride), u16::try_from(rows)) else {
        return Err(HandOverError::Upstream(
            "padded AVC444 picture exceeds 65535 pixels".to_owned(),
        ));
    };
    let sample = |row: usize, col: usize, channel: usize| {
        texels[(row * stride + col) * TEXEL_BYTES + channel]
    };
    let half = |channel: usize, first_col: usize| -> Vec<u8> {
        (0..rows / 2)
            .flat_map(|row| (0..stride / 2).map(move |col| (2 * row, 2 * col + first_col)))
            .map(|(row, col)| sample(row, col, channel))
            .collect()
    };
    let luma: Vec<u8> = (0..rows)
        .flat_map(|row| (0..stride).map(move |col| (row, col)))
        .map(|(row, col)| sample(row, col, Y))
        .collect();
    // The inverse of `split` for AVC444: auxiliary luma row `16 m + k`
    // holds U row `16 m + 2 k + 1` for `k` below 8 and V row
    // `16 m + 2 (k - 8) + 1` above; its chroma planes hold the odd columns
    // of even rows.
    let auxiliary_luma: Vec<u8> = (0..rows)
        .flat_map(|aux_row| {
            let macroblock = aux_row - aux_row % MACROBLOCK;
            let within = aux_row % MACROBLOCK;
            let (channel, row) = if within < MACROBLOCK / 2 {
                (U, macroblock + 2 * within + 1)
            } else {
                (V, macroblock + 2 * (within - MACROBLOCK / 2) + 1)
            };
            (0..stride).map(move |col| (row, col, channel))
        })
        .map(|(row, col, channel)| sample(row, col, channel))
        .collect();
    let main = Yuv420Frame::new(
        view_width,
        view_height,
        luma,
        stride,
        half(U, 0),
        half(V, 0),
        stride / 2,
    )
    .map_err(upstream)?;
    let auxiliary = Yuv420Frame::new(
        view_width,
        view_height,
        auxiliary_luma,
        stride,
        half(U, 1),
        half(V, 1),
        stride / 2,
    )
    .map_err(upstream)?;
    let whole = whole();
    let whole = [ExclusiveRectangle {
        left: whole.left(),
        top: whole.top(),
        right: whole.right(),
        bottom: whole.bottom(),
    }];
    let mut frame = Yuv444Frame::new(width, height);
    frame.apply_main_view(&main, &whole);
    frame.apply_auxiliary_view(Avc444Layout::V1, &auxiliary, &whole);
    Ok(frame)
}

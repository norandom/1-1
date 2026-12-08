//! Upstream's `Yuv444Frame` as the reference of the tests: the views and
//! rectangles of the GPU calls in upstream's types, upstream's whole 4:4:4
//! picture read out through its public `split`, and the target pixels
//! upstream paints.

use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::decode::Yuv420Frame;
use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::renderer::picture::{OutputPoint, SurfaceRect};
use crate::renderer::yuv::{Chroma, YuvFrame};

/// Pixels per macroblock side, to which upstream pads its planes.
pub(super) const MACROBLOCK: usize = 16;

/// `frame` as upstream's view, as the tap's `cpu::upstream_frame` makes it:
/// the visible size, the planes' strides, NV12 chroma split into two planes.
pub(super) fn upstream_view(frame: &YuvFrame) -> Yuv420Frame {
    let side = |value: u32| u16::try_from(value).expect("a test picture");
    let (chroma_width, chroma_rows) = frame.chroma_size();
    let (u, v, stride) = match &frame.chroma {
        Chroma::Planar { u, v } => (u.clone(), v.clone(), frame.chroma_stride),
        Chroma::Interleaved(uv) => {
            let (mut u, mut v) = (Vec::new(), Vec::new());
            for row in 0..chroma_rows {
                let start = (row * frame.chroma_stride) as usize;
                let (pairs, _) = uv[start..start + 2 * chroma_width as usize].as_chunks::<2>();
                for [first, second] in pairs {
                    u.push(*first);
                    v.push(*second);
                }
            }
            (u, v, chroma_width)
        }
    };
    Yuv420Frame::new(
        side(frame.width),
        side(frame.height),
        frame.y.clone(),
        frame.y_stride as usize,
        u,
        v,
        stride as usize,
    )
    .expect("planes that hold their rows")
}

pub(super) fn upstream_rect(rect: SurfaceRect) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left: rect.left(),
        top: rect.top(),
        right: rect.right(),
        bottom: rect.bottom(),
    }
}

pub(super) fn upstream_rects(rects: &[SurfaceRect]) -> Vec<ExclusiveRectangle> {
    rects.iter().copied().map(upstream_rect).collect()
}

/// The padded size of upstream's planes for a `width` x `height` picture.
pub(super) fn padded(width: u16, height: u16) -> (usize, usize) {
    (
        usize::from(width).next_multiple_of(MACROBLOCK),
        usize::from(height).next_multiple_of(MACROBLOCK),
    )
}

/// Upstream's whole 4:4:4 picture as the GPU state's texels: one RGBA
/// texel per padded pixel, Y, U, V and 0, rows tight.
///
/// Read through `split` (AVC444, the first layout): the main view carries
/// every Y and the even-row, even-column chroma; the auxiliary view's luma
/// row `16 m + k` carries U row `16 m + 2 k + 1` for `k` below 8 and V row
/// `16 m + 2 (k - 8) + 1` above, and its chroma planes the odd columns of
/// even rows.
pub(super) fn texels(frame: &Yuv444Frame) -> Vec<u8> {
    let (main, auxiliary) = frame.split(Avc444Layout::V1).expect("a test picture");
    let (stride, rows) = padded(frame.width(), frame.height());
    fn row_of(view: &Yuv420Frame, row: usize) -> &[u8] {
        view.luma_row(row).expect("padded rows")
    }
    let mut out = Vec::with_capacity(stride * rows * 4);
    for row in 0..rows {
        for (col, luma) in row_of(&main, row).iter().enumerate() {
            let (u, v) = if row % 2 == 1 {
                let macroblock = row - row % MACROBLOCK;
                let pair = (row % MACROBLOCK - 1) / 2;
                (
                    row_of(&auxiliary, macroblock + pair)[col],
                    row_of(&auxiliary, macroblock + MACROBLOCK / 2 + pair)[col],
                )
            } else {
                let view = if col % 2 == 1 { &auxiliary } else { &main };
                (
                    view.u_row(row / 2).expect("padded rows")[col / 2],
                    view.v_row(row / 2).expect("padded rows")[col / 2],
                )
            };
            out.extend_from_slice(&[*luma, u, v, 0]);
        }
    }
    out
}

/// xorshift64: deterministic random test cases, no dependency.
pub(super) struct Rng(pub(super) u64);

impl Rng {
    pub(super) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A value in `low..=high`.
    pub(super) fn between(&mut self, low: u32, high: u32) -> u32 {
        let span = u64::from(high - low) + 1;
        low + u32::try_from(self.next() % span).expect("below the span")
    }

    pub(super) fn chance(&mut self, percent: u32) -> bool {
        self.between(0, 99) < percent
    }

    pub(super) fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }

    /// A rectangle anywhere from the picture's corner to a few pixels
    /// beyond a `width` x `height` picture, empty ones included.
    pub(super) fn rect(&mut self, width: u16, height: u16) -> SurfaceRect {
        let mut edge = |side: u16| {
            let side = u32::from(side) + 4;
            u16::try_from(self.between(0, side)).expect("a test picture")
        };
        let (a, b, c, d) = (edge(width), edge(width), edge(height), edge(height));
        SurfaceRect::new(a.min(b), c.min(d), a.max(b), c.max(d)).expect("ordered edges")
    }
}

/// A target image as tight RGBA, and what upstream paints into it.
pub(super) struct Painted {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) pixels: Vec<u8>,
}

impl Painted {
    pub(super) fn filled(width: u32, height: u32, fill: [u8; 4]) -> Self {
        Self {
            width,
            height,
            pixels: fill.repeat((width * height) as usize),
        }
    }

    /// Paints what upstream's `decode_avc444` paints after applying the
    /// views: each rectangle, main view's first, clipped to the surface and
    /// converted with `to_rgba`, at `origin` of the image and clipped to it.
    pub(super) fn paint(
        &mut self,
        frame: &Yuv444Frame,
        rects: impl IntoIterator<Item = SurfaceRect>,
        origin: OutputPoint,
    ) {
        for rect in rects {
            let clipped = ExclusiveRectangle {
                right: rect.right().min(frame.width()),
                bottom: rect.bottom().min(frame.height()),
                ..upstream_rect(rect)
            };
            if clipped.left >= clipped.right || clipped.top >= clipped.bottom {
                continue;
            }
            let rgba = frame.to_rgba(&clipped);
            let width = u32::from(clipped.right - clipped.left);
            let (pixels, _) = rgba.as_chunks::<4>();
            for (at, pixel) in pixels.iter().enumerate() {
                let at = u32::try_from(at).expect("a test picture");
                let x = origin.x + u32::from(clipped.left) + at % width;
                let y = origin.y + u32::from(clipped.top) + at / width;
                if x < self.width && y < self.height {
                    let start = ((y * self.width + x) * 4) as usize;
                    self.pixels[start..start + 4].copy_from_slice(pixel);
                }
            }
        }
    }
}

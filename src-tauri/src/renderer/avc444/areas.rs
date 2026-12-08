//! Which pixels of the 4:4:4 state a view's rectangle writes, as upstream's
//! `Yuv444Frame` computes them (ironrdp-egfx 0.5.0, `avc444.rs`): the
//! rectangle widened to whole 2x2 chroma blocks (`chroma_block_area`), and
//! for a main view the parts its loops reach (`apply_main_view`). The GPU
//! draws each area through a scissor, so these are exact; what depends on
//! the pixel (its parity, the auxiliary view's sources) the shader decides.
//!
//! Upstream's loops stop with `break` where a view row or column is
//! missing; every such condition only grows along the loop, so the pixels
//! they reach are a rectangle (main view) or a per-pixel test (auxiliary
//! view) without a gap.

use crate::renderer::picture::{PictureSize, SurfaceRect};

/// A rectangle of the state in texels (surface pixels), right and bottom
/// exclusive. Never empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StateRect {
    pub(super) left: u32,
    pub(super) top: u32,
    pub(super) right: u32,
    pub(super) bottom: u32,
}

impl StateRect {
    /// The rectangle, or `None` when it has no pixel.
    fn new(left: u32, top: u32, right: u32, bottom: u32) -> Option<Self> {
        (left < right && top < bottom).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    pub(super) fn width(self) -> u32 {
        self.right - self.left
    }

    pub(super) fn height(self) -> u32 {
        self.bottom - self.top
    }

    /// The parts of `self` outside `inner`, which lies within `self`: at
    /// most a band above, a band below, and the two sides between them.
    fn around(self, inner: Self) -> impl Iterator<Item = Self> {
        [
            Self::new(self.left, self.top, self.right, inner.top),
            Self::new(self.left, inner.bottom, self.right, self.bottom),
            Self::new(self.left, inner.top, inner.left, inner.bottom),
            Self::new(inner.right, inner.top, self.right, inner.bottom),
        ]
        .into_iter()
        .flatten()
    }
}

/// Upstream's `chroma_block_area`: the part of `rect` inside a `surface`
/// sized picture, widened to whole 2x2 chroma blocks.
///
/// Only the right and bottom edges are clipped, and before the widening:
/// a rectangle that starts on the odd column just right of a picture of odd
/// width, or that has no width at an odd column, still covers a block. The
/// area always lies within the surface rounded up to even sides, so within
/// the state's padded texture.
pub(super) fn block_area(rect: SurfaceRect, surface: (u16, u16)) -> Option<StateRect> {
    let (width, height) = surface;
    StateRect::new(
        u32::from(rect.left()) & !1,
        u32::from(rect.top()) & !1,
        u32::from(rect.right().min(width)).next_multiple_of(2),
        u32::from(rect.bottom().min(height)).next_multiple_of(2),
    )
}

/// What a main view of `view` size writes for one rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MainAreas {
    /// The pixels that take the view's luma (and chroma); within `chroma`.
    pub(super) luma: Option<StateRect>,
    /// The pixels that take the view's chroma.
    pub(super) chroma: StateRect,
}

impl MainAreas {
    /// The pixels of `chroma` that take chroma alone.
    pub(super) fn chroma_only(self) -> Vec<StateRect> {
        match self.luma {
            Some(luma) => self.chroma.around(luma).collect(),
            None => vec![self.chroma],
        }
    }
}

/// The areas `apply_main_view` writes for `rect` on a `surface` sized
/// picture from a view of `view` size; `None` when it writes nothing.
///
/// Chroma: the block area's rows that the view has, up to the view's width.
/// Luma: the rectangle's rows that the picture and the view have, and its
/// columns up to the block area's right edge and the view's width. That
/// edge can lie one column beyond an odd-width picture, where luma is
/// written but never shown.
pub(super) fn main_areas(
    rect: SurfaceRect,
    surface: (u16, u16),
    view: PictureSize,
) -> Option<MainAreas> {
    let area = block_area(rect, surface)?;
    let right = area.right.min(view.width);
    let chroma = StateRect::new(area.left, area.top, right, area.bottom.min(view.height))?;
    let luma_bottom = u32::from(rect.bottom().min(surface.1)).min(view.height);
    let luma = StateRect::new(
        u32::from(rect.left()),
        u32::from(rect.top()),
        right.min(u32::from(rect.right())),
        luma_bottom,
    );
    Some(MainAreas { luma, chroma })
}

#[cfg(test)]
mod tests;

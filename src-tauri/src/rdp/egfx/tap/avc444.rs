//! AVC444 and AVC444v2 in the tap's CPU mode (spec rdp-h264-zero-copy, task
//! 2.5): what upstream's `decode_avc444` does (ironrdp-egfx 0.5.0,
//! `client.rs` 1362-1461), with upstream's own `Yuv444Frame` for the
//! combination and the conversion, so that the pictures are byte for byte
//! upstream's. Re-check against upstream on a version change.
//!
//! Upstream keeps one combined picture per surface (`avc444_frames`), creates
//! it on the surface's first AVC444 update that decodes, and drops it when
//! the surface is created again or deleted, on a graphics reset and on a
//! protocol reset. [`Frames`] keeps the tap's pictures for exactly as long:
//! the tap learns of those points from the upstream client itself
//! ([`Releases`]), through its handler and its decoder.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use ironrdp_core::{ReadCursor, decode_cursor};
use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::decode::Yuv420Frame;
use ironrdp_egfx::pdu::{Avc420BitmapStream, Avc444BitmapStream, Codec1Type, Encoding};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::cpu::{self, Dropped};
use crate::rdp::h264::picture::PictureDecoder;

/// The longest surface edge upstream's compositor allocates a canvas for
/// (`MAX_SURFACE_DIM`, private in ironrdp-egfx 0.5.0 `compositor.rs`;
/// re-check on a version change). Upstream refuses an AVC444 picture for a
/// surface without a canvas.
const MAX_SURFACE_EDGE: u16 = 16_384;

/// The pixel bytes upstream's compositor holds at most, surfaces, cache and
/// AVC444 pictures together (`MAX_COMPOSITOR_BYTES`, private in ironrdp-egfx
/// 0.5.0 `compositor.rs`; re-check on a version change).
const BUDGET: usize = 256 * 1024 * 1024;

const BYTES_PER_PIXEL: usize = 4;

/// The layout of the auxiliary view of an update with `codec`; `None` for a
/// codec other than AVC444 and AVC444v2.
pub(super) fn layout(codec: Codec1Type) -> Option<Avc444Layout> {
    match codec {
        Codec1Type::Avc444 => Some(Avc444Layout::V1),
        Codec1Type::Avc444v2 => Some(Avc444Layout::V2),
        _ => None,
    }
}

/// One decoded view and the rectangles it covers.
struct View {
    picture: Yuv420Frame,
    rectangles: Vec<ExclusiveRectangle>,
}

/// The views of one AVC444 update, decoded: the main view (luma and
/// subsampled chroma) and the auxiliary view (the other chroma samples),
/// each present when the update carries it.
pub(super) struct Views {
    main: Option<View>,
    auxiliary: Option<View>,
}

impl Views {
    /// Parses the AVC444 bitmap stream `bitmap` and decodes its views with
    /// `decoder`, as upstream does: the main view's access unit first, then
    /// the auxiliary view's, and a view that fails stops there (a failing
    /// main view leaves the auxiliary one undecoded). A stream that does not
    /// parse reaches no decoder.
    pub(super) fn decode(decoder: &mut dyn PictureDecoder, bitmap: &[u8]) -> Result<Self, Dropped> {
        let Avc444BitmapStream {
            encoding,
            stream1,
            stream2,
        } = decode_cursor::<Avc444BitmapStream<'_>>(&mut ReadCursor::new(bitmap))
            .map_err(Dropped::Stream)?;
        let (main, auxiliary) = match encoding {
            Encoding::LUMA => (Some(stream1), None),
            Encoding::CHROMA => (None, Some(stream1)),
            // Upstream's decoder accepts no other value than these three, and
            // gives the second sub-stream exactly for this one.
            _ => (Some(stream1), stream2),
        };
        let main_picture = main
            .as_ref()
            .map(|stream| decoder.decode(stream.data))
            .transpose()
            .map_err(Dropped::Decoder)?;
        let auxiliary_picture = auxiliary
            .as_ref()
            .map(|stream| decoder.decode(stream.data))
            .transpose()
            .map_err(Dropped::Decoder)?;
        Ok(Self {
            main: View::of(main, main_picture)?,
            auxiliary: View::of(auxiliary, auxiliary_picture)?,
        })
    }

    /// Updates `frame` with the views within their own rectangles, the main
    /// view first, the auxiliary view in `layout`.
    pub(super) fn apply(&self, frame: &mut Yuv444Frame, layout: Avc444Layout) {
        if let Some(main) = &self.main {
            frame.apply_main_view(&main.picture, &main.rectangles);
        }
        if let Some(auxiliary) = &self.auxiliary {
            frame.apply_auxiliary_view(layout, &auxiliary.picture, &auxiliary.rectangles);
        }
    }

    /// The rectangles upstream paints on a surface of `surface` size, in
    /// its order: the main view's rectangles, then the auxiliary view's,
    /// each clipped to the surface; one without area, or one painted
    /// already, is skipped.
    pub(super) fn painted(&self, surface: (u16, u16)) -> Vec<ExclusiveRectangle> {
        let (width, height) = surface;
        let mut seen = BTreeSet::new();
        self.main
            .iter()
            .chain(&self.auxiliary)
            .flat_map(|view| &view.rectangles)
            .filter_map(|rectangle| {
                let clipped = ExclusiveRectangle {
                    left: rectangle.left,
                    top: rectangle.top,
                    right: rectangle.right.min(width),
                    bottom: rectangle.bottom.min(height),
                };
                let fresh = clipped.left < clipped.right
                    && clipped.top < clipped.bottom
                    && seen.insert((clipped.left, clipped.top, clipped.right, clipped.bottom));
                fresh.then_some(clipped)
            })
            .collect()
    }
}

impl View {
    /// The view of `stream` from its decoded `picture`, when both are there.
    fn of(
        stream: Option<Avc420BitmapStream<'_>>,
        picture: Option<crate::renderer::picture::Picture>,
    ) -> Result<Option<Self>, Dropped> {
        let (Some(stream), Some(picture)) = (stream, picture) else {
            return Ok(None);
        };
        Ok(Some(Self {
            picture: cpu::upstream_frame(picture).map_err(Dropped::Decoder)?,
            rectangles: stream.rectangles,
        }))
    }
}

/// What the upstream client behind the tap released of its AVC444 pictures
/// since the tap last looked: every surface's (on a graphics reset and on a
/// protocol reset, where upstream resets its decoder) or some surfaces'
/// (created again or deleted, which upstream's handler is told).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Releases {
    /// The pictures of these surfaces.
    Surfaces(BTreeSet<u16>),
    /// Every picture.
    Every,
}

impl Default for Releases {
    fn default() -> Self {
        Self::Surfaces(BTreeSet::new())
    }
}

impl Releases {
    /// Upstream dropped surface `surface_id`'s picture.
    pub(super) fn surface(&mut self, surface_id: u16) {
        match self {
            Self::Surfaces(surfaces) => {
                surfaces.insert(surface_id);
            }
            // Every picture is dropped already; the tap creates none
            // before it follows this release.
            Self::Every => {}
        }
    }

    /// Upstream dropped every picture.
    pub(super) fn every(&mut self) {
        *self = Self::Every;
    }
}

/// A combined picture and what it is charged against the tap's budget.
struct Held {
    frame: Yuv444Frame,
    charge: usize,
}

/// The tap's combined AVC444 picture of each surface, as upstream keeps its
/// own (`avc444_frames`), and their charge against a budget of the tap's.
///
/// Upstream charges each picture to its compositor's budget, which surfaces,
/// cached tiles and pending output share; the tap's pictures are outside that
/// accounting, and its public API does not show the compositor's total. So
/// the tap refuses a picture where upstream refuses it whatever else the
/// compositor holds (a surface edge beyond the compositor's limit, or the
/// surface's canvas and its picture beyond the whole budget), and charges
/// each picture with its surface's canvas to a budget equal to upstream's.
/// It never holds more in pictures than upstream would allow for them; it
/// may accept a picture that upstream refuses when other surfaces or the
/// cache fill the compositor.
#[derive(Default)]
pub(super) struct Frames {
    frames: BTreeMap<u16, Held>,
    /// The sum of the charges of `frames`.
    held: usize,
}

impl Frames {
    /// The combined picture of surface `surface_id`, of `surface` size;
    /// created black when the surface has none and the budget allows it,
    /// where upstream creates its own: after both views decoded.
    pub(super) fn frame(
        &mut self,
        surface_id: u16,
        surface: (u16, u16),
    ) -> Result<&mut Yuv444Frame, Dropped> {
        match self.frames.entry(surface_id) {
            Entry::Occupied(held) => Ok(&mut held.into_mut().frame),
            Entry::Vacant(vacant) => {
                let held = charge(surface)
                    .and_then(|charge| {
                        let total = self.held.checked_add(charge)?;
                        (total <= BUDGET).then_some((charge, total))
                    })
                    .ok_or(Dropped::OverBudget)?;
                let (charge, total) = held;
                self.held = total;
                let (width, height) = surface;
                let held = vacant.insert(Held {
                    frame: Yuv444Frame::new(width, height),
                    charge,
                });
                Ok(&mut held.frame)
            }
        }
    }

    /// Drops the pictures upstream dropped.
    pub(super) fn release(&mut self, releases: Releases) {
        match releases {
            Releases::Every => {
                self.frames.clear();
                self.held = 0;
            }
            Releases::Surfaces(surfaces) => {
                for surface_id in surfaces {
                    if let Some(held) = self.frames.remove(&surface_id) {
                        self.held = self.held.saturating_sub(held.charge);
                    }
                }
            }
        }
    }
}

/// What a picture of a `surface` sized surface is charged: the surface's
/// canvas in upstream's compositor and the picture's planes; `None` when the
/// compositor allocates no canvas for such a surface.
fn charge(surface: (u16, u16)) -> Option<usize> {
    let (width, height) = surface;
    if width > MAX_SURFACE_EDGE || height > MAX_SURFACE_EDGE {
        return None;
    }
    usize::from(width)
        .checked_mul(usize::from(height))?
        .checked_mul(BYTES_PER_PIXEL)?
        .checked_add(Yuv444Frame::allocation_size(width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A picture is charged with its surface's canvas; a surface edge beyond
    // the compositor's limit has no canvas, whatever the area.
    #[test]
    fn a_picture_is_charged_with_its_surfaces_canvas() {
        // 64 x 48: a 12 KiB canvas, planes padded to 64 x 48 (three bytes a
        // sample).
        assert_eq!(charge((64, 48)), Some(64 * 48 * 4 + 64 * 48 * 3));
        // Padded to whole macroblocks: 33 x 17 is 48 x 32 per plane.
        assert_eq!(charge((33, 17)), Some(33 * 17 * 4 + 48 * 32 * 3));
        assert_eq!(charge((MAX_SURFACE_EDGE, 1)).map(|_| ()), Some(()));
        assert_eq!(charge((MAX_SURFACE_EDGE + 1, 1)), None);
        assert_eq!(charge((1, MAX_SURFACE_EDGE + 1)), None);
        assert_eq!(charge((u16::MAX, u16::MAX)), None);
    }

    // The budget holds pictures up to upstream's whole budget and refuses
    // the one that would cross it; a released picture returns its charge,
    // and a reset returns all of them.
    #[test]
    fn the_budget_refuses_the_picture_that_would_cross_it() {
        let mut frames = Frames::default();
        // Charged without allocating: the bookkeeping alone.
        let small = charge((64, 64)).unwrap();
        frames.held = BUDGET - small;
        assert!(frames.frame(1, (64, 64)).is_ok(), "exactly at the budget");
        assert_eq!(frames.held, BUDGET);
        assert!(matches!(frames.frame(2, (1, 1)), Err(Dropped::OverBudget)));
        assert!(frames.frame(1, (64, 64)).is_ok(), "an existing picture");

        let mut released = Releases::default();
        released.surface(1);
        released.surface(7);
        frames.release(released);
        assert_eq!(frames.held, BUDGET - small);
        assert!(frames.frames.is_empty());

        frames.held = 0;
        frames.frame(3, (16, 16)).unwrap();
        frames.frame(4, (16, 16)).unwrap();
        let mut every = Releases::default();
        every.surface(3);
        every.every();
        every.surface(5);
        assert_eq!(
            every,
            Releases::Every,
            "every picture includes a later surface's"
        );
        frames.release(every);
        assert_eq!((frames.held, frames.frames.len()), (0, 0));
    }

    // A whole picture larger than upstream's budget is refused on its own.
    #[test]
    fn a_surface_whose_canvas_and_picture_exceed_the_budget_gets_no_picture() {
        let mut frames = Frames::default();
        assert!(charge((7_000, 7_000)).unwrap() > BUDGET);
        assert!(matches!(
            frames.frame(1, (7_000, 7_000)),
            Err(Dropped::OverBudget)
        ));
        assert!(matches!(
            frames.frame(1, (16_400, 8)),
            Err(Dropped::OverBudget)
        ));
        assert_eq!(frames.held, 0);
    }
}

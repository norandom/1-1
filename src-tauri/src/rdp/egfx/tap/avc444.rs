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
use std::sync::Arc;

use ironrdp_core::{ReadCursor, decode_cursor};
use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::decode::{DecoderResult, Yuv420Frame};
use ironrdp_egfx::pdu::{Avc420BitmapStream, Avc444BitmapStream, Codec1Type, Encoding};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::cpu::{self, Dropped};
use crate::rdp::h264::picture::PictureDecoder;
use crate::renderer::picture::{Avc444Op, Avc444View, Picture, SurfaceRect};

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

/// One view as upstream's `Yuv444Frame` takes it, and the rectangles it
/// covers.
struct View {
    picture: Yuv420Frame,
    rectangles: Vec<ExclusiveRectangle>,
}

/// One decoded view as the decoder handed it over (planes, or a hardware
/// decoder's surface), and the rectangles it covers. Shared with the GPU
/// mode's operation while it is offered; held by nothing else when the
/// update takes the CPU mode.
struct DecodedView {
    picture: Arc<Picture>,
    rectangles: Vec<ExclusiveRectangle>,
}

/// The views of one AVC444 update as the decoder handed them over, before
/// the update takes a mode: the GPU mode sends them as they are (task 4.2),
/// the CPU mode makes upstream's frames of them ([`Self::into_upstream`]).
pub(super) struct Decoded {
    main: Option<DecodedView>,
    auxiliary: Option<DecodedView>,
}

/// The views of one AVC444 update, decoded: the main view (luma and
/// subsampled chroma) and the auxiliary view (the other chroma samples),
/// each present when the update carries it, as upstream's frames.
pub(crate) struct Views {
    main: Option<View>,
    auxiliary: Option<View>,
}

impl Decoded {
    /// Parses the AVC444 bitmap stream `bitmap` and decodes its views with
    /// `decoder`, as upstream does: the main view's access unit first, then
    /// the auxiliary view's, and a view that fails stops there (a failing
    /// main view leaves the auxiliary one undecoded). A stream that does not
    /// parse reaches no decoder. Both views come from the connection's one
    /// decoder: they are one H.264 stream (MS-RDPEGFX 2.2.4.5, and so
    /// upstream and FreeRDP decode them), whose pictures alternate.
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
            main: DecodedView::of(main, main_picture),
            auxiliary: DecodedView::of(auxiliary, auxiliary_picture),
        })
    }

    /// The rectangles upstream paints on a surface of `surface` size
    /// ([`Views::painted`]).
    pub(super) fn painted(&self, surface: (u16, u16)) -> Vec<ExclusiveRectangle> {
        painted(
            self.main
                .iter()
                .chain(&self.auxiliary)
                .map(|view| &view.rectangles),
            surface,
        )
    }

    /// The decoded pictures, the main view's first.
    pub(super) fn pictures(&self) -> impl Iterator<Item = &Arc<Picture>> {
        self.main
            .iter()
            .chain(&self.auxiliary)
            .map(|view| &view.picture)
    }

    /// The main view's rectangles, as the GPU's operation has them (an
    /// inverted one dropped); none without a main view.
    pub(super) fn main_rects(&self) -> Vec<SurfaceRect> {
        self.main
            .as_ref()
            .map(|view| surface_rects(&view.rectangles))
            .unwrap_or_default()
    }

    /// What the update brought, for the log (task 4.2 fix round): its codec
    /// and LC (0 both views, 1 the main view only, 2 the auxiliary view
    /// only), the surface, the destination, and each view's picture and
    /// region rectangles.
    pub(super) fn facts(
        &self,
        codec: Codec1Type,
        surface: (u16, u16),
        destination: &ExclusiveRectangle,
    ) -> String {
        let lc = match (&self.main, &self.auxiliary) {
            (Some(_), Some(_)) => "0",
            (Some(_), None) => "1",
            (None, Some(_)) => "2",
            (None, None) => "none",
        };
        let view = |name: &str, view: &Option<DecodedView>| match view {
            Some(view) => format!(
                "{name} view {}, {} region rectangles within {}",
                super::picture_facts(&view.picture),
                view.rectangles.len(),
                super::bounds_text(&view.rectangles)
            ),
            None => format!("no {name} view"),
        };
        format!(
            "{codec:?} LC {lc} to a surface of {}x{}, destination {}, {}, {}, painting {} \
             rectangles",
            surface.0,
            surface.1,
            super::rect_text(destination),
            view("main", &self.main),
            view("auxiliary", &self.auxiliary),
            self.painted(surface).len()
        )
    }

    /// The most region rectangles a view carries.
    pub(super) fn most_rectangles(&self) -> usize {
        self.main
            .iter()
            .chain(&self.auxiliary)
            .map(|view| view.rectangles.len())
            .max()
            .unwrap_or(0)
    }

    /// Upstream's frames of the views, for the CPU mode: a hardware
    /// decoder's surface is downloaded.
    ///
    /// # Errors
    ///
    /// A picture upstream does not take, or a download that fails: the
    /// update is dropped, as upstream drops one whose decoding fails.
    pub(super) fn into_upstream(self) -> Result<Views, Dropped> {
        let upstream = |view: Option<DecodedView>| -> Result<Option<View>, Dropped> {
            view.map(|view| {
                let picture = cpu::unshared(view.picture)
                    .and_then(cpu::upstream_frame)
                    .map_err(Dropped::Decoder)?;
                Ok(View {
                    picture,
                    rectangles: view.rectangles,
                })
            })
            .transpose()
        };
        Ok(Views {
            main: upstream(self.main)?,
            auxiliary: upstream(self.auxiliary)?,
        })
    }

    /// The views as the GPU mode sends them (task 4.2): each picture as the
    /// decoder handed it over, its rectangles as the wire has them (an
    /// inverted one, which upstream skips, dropped), the main view first.
    pub(super) fn op_views(&self) -> (Option<Avc444View>, Option<Avc444View>) {
        let op_view = |view: &DecodedView| Avc444View {
            picture: Arc::clone(&view.picture),
            rects: view
                .rectangles
                .iter()
                .filter_map(|rect| SurfaceRect::new(rect.left, rect.top, rect.right, rect.bottom))
                .collect(),
        };
        (
            self.main.as_ref().map(op_view),
            self.auxiliary.as_ref().map(op_view),
        )
    }
}

impl Views {
    /// The views of an update as upstream takes them: each picture and its
    /// region rectangles.
    pub(crate) fn new(
        main: Option<(Yuv420Frame, Vec<ExclusiveRectangle>)>,
        auxiliary: Option<(Yuv420Frame, Vec<ExclusiveRectangle>)>,
    ) -> Self {
        let view = |(picture, rectangles)| View {
            picture,
            rectangles,
        };
        Self {
            main: main.map(view),
            auxiliary: auxiliary.map(view),
        }
    }

    /// Updates `frame` with the views within their own rectangles, the main
    /// view first, the auxiliary view in `layout`.
    pub(crate) fn apply(&self, frame: &mut Yuv444Frame, layout: Avc444Layout) {
        if let Some(main) = &self.main {
            frame.apply_main_view(&main.picture, &main.rectangles);
        }
        if let Some(auxiliary) = &self.auxiliary {
            frame.apply_auxiliary_view(layout, &auxiliary.picture, &auxiliary.rectangles);
        }
    }

    /// The main view's rectangles ([`Decoded::main_rects`]).
    pub(super) fn main_rects(&self) -> Vec<SurfaceRect> {
        self.main
            .as_ref()
            .map(|view| surface_rects(&view.rectangles))
            .unwrap_or_default()
    }

    /// The rectangles upstream paints on a surface of `surface` size, in
    /// its order: the main view's rectangles, then the auxiliary view's,
    /// each clipped to the surface; one without area, or one painted
    /// already, is skipped.
    pub(crate) fn painted(&self, surface: (u16, u16)) -> Vec<ExclusiveRectangle> {
        painted(
            self.main
                .iter()
                .chain(&self.auxiliary)
                .map(|view| &view.rectangles),
            surface,
        )
    }
}

/// `rectangles` as surface rectangles; an inverted one is dropped.
fn surface_rects(rectangles: &[ExclusiveRectangle]) -> Vec<SurfaceRect> {
    rectangles
        .iter()
        .filter_map(|rect| SurfaceRect::new(rect.left, rect.top, rect.right, rect.bottom))
        .collect()
}

/// The rectangles upstream paints for views with `rectangles` (the main
/// view's first) on a surface of `surface` size ([`Views::painted`]).
fn painted<'r>(
    rectangles: impl Iterator<Item = &'r Vec<ExclusiveRectangle>>,
    surface: (u16, u16),
) -> Vec<ExclusiveRectangle> {
    let (width, height) = surface;
    let mut seen = BTreeSet::new();
    rectangles
        .flatten()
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

/// The rectangles upstream paints for AVC444 operation `op`
/// ([`Views::painted`]), in surface coordinates.
pub(super) fn op_painted(op: &Avc444Op) -> Vec<SurfaceRect> {
    let wire = |view: &Avc444View| -> Vec<ExclusiveRectangle> {
        view.rects
            .iter()
            .map(|rect| ExclusiveRectangle {
                left: rect.left(),
                top: rect.top(),
                right: rect.right(),
                bottom: rect.bottom(),
            })
            .collect()
    };
    let rectangles: Vec<Vec<ExclusiveRectangle>> = op
        .main
        .iter()
        .chain(op.auxiliary.iter().map(|(_, view)| view))
        .map(wire)
        .collect();
    painted(rectangles.iter(), op.surface)
        .into_iter()
        .filter_map(|rect| SurfaceRect::new(rect.left, rect.top, rect.right, rect.bottom))
        .collect()
}

/// Upstream's frames of the views of AVC444 operation `op`, for a replay of
/// it on the CPU (task 4.2): a hardware decoder's surface is downloaded.
///
/// # Errors
///
/// A picture upstream does not take, or a download that fails.
pub(super) fn op_views(op: &Avc444Op) -> DecoderResult<Views> {
    let upstream = |view: &Avc444View| -> DecoderResult<(Yuv420Frame, Vec<ExclusiveRectangle>)> {
        let planes = cpu::copy_planes(&view.picture)?;
        let picture = cpu::upstream_frame(Picture::Planes(planes))?;
        let rectangles = view
            .rects
            .iter()
            .map(|rect| ExclusiveRectangle {
                left: rect.left(),
                top: rect.top(),
                right: rect.right(),
                bottom: rect.bottom(),
            })
            .collect();
        Ok((picture, rectangles))
    };
    Ok(Views::new(
        op.main.as_ref().map(upstream).transpose()?,
        op.auxiliary
            .as_ref()
            .map(|(_, view)| upstream(view))
            .transpose()?,
    ))
}

impl DecodedView {
    /// The view of `stream` from its decoded `picture`, when both are there.
    fn of(stream: Option<Avc420BitmapStream<'_>>, picture: Option<Picture>) -> Option<Self> {
        let (Some(stream), Some(picture)) = (stream, picture) else {
            return None;
        };
        Some(Self {
            picture: Arc::new(picture),
            rectangles: stream.rectangles,
        })
    }
}

/// What the upstream client behind the tap released of its AVC444 pictures
/// since the tap last looked: every surface's (on a graphics reset and on a
/// protocol reset, where upstream resets its decoder) or some surfaces'
/// (created again or deleted, which upstream's handler is told).
#[derive(Debug, Clone, PartialEq, Eq)]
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

    /// Whether surface `surface_id` has a combined picture, for tests.
    #[cfg(test)]
    pub(super) fn holds(&self, surface_id: u16) -> bool {
        self.frames.contains_key(&surface_id)
    }

    /// Hands surface `surface_id`'s picture over to the GPU (task 4.2),
    /// which keeps it from now on: the tap holds none for the surface.
    pub(super) fn take(&mut self, surface_id: u16) -> Option<Yuv444Frame> {
        let held = self.frames.remove(&surface_id)?;
        self.held = self.held.saturating_sub(held.charge);
        Some(held.frame)
    }

    /// Takes surface `surface_id`'s picture back from the GPU (task 4.2),
    /// within the budget: whether it is kept. A picture the budget does not
    /// allow is not, and the surface's next update starts a new one (or is
    /// dropped as over budget, as upstream drops one its compositor cannot
    /// hold); the caller reports the surface for the host to draw again.
    #[must_use]
    pub(super) fn put(&mut self, surface_id: u16, frame: Yuv444Frame) -> bool {
        self.release(Releases::Surfaces(BTreeSet::from([surface_id])));
        let surface = (frame.width(), frame.height());
        let total = charge(surface).and_then(|charge| {
            let total = self.held.checked_add(charge)?;
            (total <= BUDGET).then_some((charge, total))
        });
        let Some((charge, total)) = total else {
            log::warn!(
                "The 4:4:4 picture of surface {surface_id} taken back from the GPU exceeds the \
                 tap's budget; it is dropped"
            );
            return false;
        };
        self.held = total;
        self.frames.insert(surface_id, Held { frame, charge });
        true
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

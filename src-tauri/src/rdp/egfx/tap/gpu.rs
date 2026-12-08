//! The tap's GPU mode (spec rdp-h264-zero-copy, task 3.7; design "GfxTap
//! and HeldRegions", "Why the result is right"): an AVC420 picture goes to
//! the session's frame store as a picture operation, and its rectangles join
//! the held region, instead of being converted on the CPU and written into
//! upstream's surface. A hardware decoder's picture goes as its surface (no
//! copy, task 7.2) under the same rules, until the store tells of a failed
//! import: the decoder is then asked for planes.
//!
//! The upstream client then lacks those pixels: its surface, and the session
//! image its compositor fills, keep their older content where pixels are
//! held. The frame store's held region keeps the render thread from
//! uploading that older content over the pictures, and every forwarded
//! command that reads held pixels gets them first: they are paid back (read
//! back from the store, or converted from a picture that has not reached it
//! yet, and written into upstream's surface as uncompressed updates).
//!
//! The hand-over to the store follows upstream's compositor, which commits a
//! graphics frame's output at its `EndFrame`: the pictures of completed
//! frames and the held region as of the latest `EndFrame` are what the
//! session writes with that frame's damage, in one section
//! ([`GpuMode::take_pictures`]). A picture never reaches the store before
//! its frame ends, so the store never shows half a frame, and one dropped
//! with its surface before the frame ends is never shown, as upstream never
//! shows it.
//!
//! Upstream keeps a surface's last pixels in the session image when the
//! surface is deleted, created again, mapped elsewhere or dropped by a
//! protocol reset. Where those pixels were held, only the store has them:
//! they stay held there as orphans until a later update of the output
//! covers them ([`GpuMode::after_forward`]).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Weak};
use std::time::Duration;

use ironrdp_dvc::DvcMessage;
use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::decode::DecodedFrame;
use ironrdp_egfx::pdu::{Codec1Type, GfxPdu, PixelFormat, WireToSurface1Pdu};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::Upstream;
use super::avc444::{self, Releases};
use super::cpu::{self, Piece, Source};
use crate::rdp::codec_policy::CodecErrorPolicy;
use crate::rdp::egfx::held::{
    Area, Effect, Eligibility, GpuPicture, HeldRegions, Ineligible, MAX_READ_BACKS, Read,
    SurfaceId, meets, placed_rect,
};
use crate::rdp::h264::picture::{
    GpuExit, ImportFallback, PictureChoice, PictureOutput, ReadBackFailure,
};
use crate::renderer::picture::{
    Avc420Op, Avc444Op, Avc444Release, Avc444Start, OutputPoint, OutputRect, Picture, PictureOp,
    PicturePath, SurfaceRect,
};
use crate::renderer::region::{OutputRegion, Region};
use crate::renderer::shared_frame::{QueueFull, RectPixels, SharedFrame};
use crate::renderer::yuv::YuvMatrix;

/// How long the tap waits for a read-back. The render thread answers after
/// its current pass, which may wait for up to two frames of the display
/// (about 33 ms at 60 Hz) and then convert up to 16 queued pictures; the
/// copy itself took a median of 2.2 ms for full HD and 44 ms the first time
/// (task 3.5, DX12). A quarter of a second covers that several times over;
/// a render thread that takes longer is treated as stuck, once: the tap
/// leaves the GPU and asks the store nothing more ([`Reach`]), so the
/// session thread never waits this long again.
pub const READ_BACK_WAIT: Duration = Duration::from_millis(250);

/// The most region rectangles of an AVC420 update that goes to the GPU; an
/// update with more takes the CPU mode, which is exact at any count. Also
/// the most rectangles a write to a surface that holds pixels may cut out of
/// its held region (or out of the orphans): a write with more pays the
/// surface back first (and loses the orphans within its bounds), so it cuts
/// nothing.
///
/// Every operation on a held region scans its rectangles, so `k`
/// rectangles cost about `k` times the region: unbounded, a hostile update
/// would cost the session thread quadratic time where upstream alone is
/// linear. Hosts send a frame's dirty rectangles, merged: a handful per
/// update, rarely dozens.
pub const MAX_UPDATE_RECTS: usize = 64;

/// The most region rectangles an H.264 picture that goes to the GPU may
/// paint: an AVC420 update's, or each view's of an AVC444 update (task 4.2
/// fix round). An update with more takes the CPU mode, that update only.
/// Generous for a host's full-screen update of a rectangle per tile: 64x64
/// tiles of a 4K output are 2,040. They are held merged
/// ([`HeldRegions::with_held`]): tiles become a few rectangles before they
/// meet the held region. Rectangles that do not merge cost the session
/// thread about `k * k / 2` rectangle tests (two million at the cap, a few
/// milliseconds), on top of converting the picture.
pub const MAX_PICTURE_RECTS: usize = 2048;

/// The most rectangles of one surface's held region, and of the orphans;
/// beyond it the surface is paid back (its region empties), and the orphans
/// are given up (reported). Pictures held whole stay a few rectangles; only
/// many small writers over held pixels, or many small pictures, fragment a
/// region this far. A write whose cuts would take a region past it pays the
/// surface back before it (task 3.8): a writer cannot fragment a region past
/// it before the cap is checked.
pub const MAX_HELD_RECTS: usize = 256;

/// The most rectangles held over the whole output, every surface and the
/// orphans together: the store's held region, which the render thread cuts
/// every damage rectangle with on every take, and which every frame's end
/// builds anew. Beyond it every surface is paid back.
pub const MAX_OUTPUT_HELD_RECTS: usize = 512;

/// The most rectangles of orphans, of the record of those reported, and of
/// the orphans left while the record is cut out of them, for which the
/// orphans given up are told apart from those reported
/// ([`GpuMode::give_up_orphans`]): what one cut leaves of a region within
/// [`MAX_HELD_RECTS`], each rectangle cut into at most four. Past it every
/// orphan is reported again, so it bounds the work (task 3.8 review).
const ORPHAN_RECTS_TOLD_APART: usize = 4 * MAX_HELD_RECTS;

/// The most reports of pixels not paid back kept until the session takes
/// them ([`GpuMode::take_unpaid`]); later ones are only counted. The session
/// asks the host for the whole picture once for any number of reports (task
/// 3.8), so they need not be kept, and a host that loops creating, filling
/// and deleting surfaces within one message would otherwise grow the list
/// without bound.
pub const MAX_UNPAID: usize = 16;

/// The most rectangles one report keeps; a report with more keeps the
/// rectangle around them, which covers every pixel lost.
pub const MAX_UNPAID_RECTS: usize = MAX_OUTPUT_HELD_RECTS;

/// The most bytes of AVC444 surfaces' 4:4:4 pictures a connection keeps on
/// the GPU (task 4.2): textures of four bytes a pixel, padded to whole
/// macroblocks, about 33 MB for a 4K surface, so seven 4K surfaces. The same
/// number as the budget of the tap's CPU mode for its own 4:4:4 pictures
/// (`avc444::BUDGET`, upstream's compositor's). A surface that would pass it
/// makes the connection leave the GPU ([`GpuExit::Avc444Budget`]): its
/// pictures go on converted on the CPU, which holds them within that
/// budget, and the details say why. Provisional until task 4.3 measures.
pub const MAX_AVC444_BYTES: usize = 256 * 1024 * 1024;

/// Bytes of a 4:4:4 picture's texel on the GPU (`renderer::avc444`).
const AVC444_TEXEL_BYTES: usize = 4;

/// The least a 4:4:4 picture is charged to [`MAX_AVC444_BYTES`]: D3D12
/// places each texture at 64 KiB, so a tiny surface's picture takes that
/// much however few its texels (task 4.2 fix round).
pub const MIN_AVC444_CHARGE: usize = 64 * 1024;

/// The most AVC444 surfaces whose 4:4:4 picture the GPU holds at once; one
/// more makes the connection leave the GPU, as [`MAX_AVC444_BYTES`] does: a
/// host that creates many small surfaces cannot make the render thread keep
/// a texture for each (task 4.2 fix round).
pub const MAX_AVC444_PICTURES: usize = 1024;

/// Upstream pads its 4:4:4 pictures to whole macroblocks of this side, and
/// so does the GPU's.
const MACROBLOCK: u32 = 16;

/// Where the tap sends pictures (design "PictureSink"): the session's frame
/// store, held weakly, since the session drops it when the canvas takes over
/// (the tap then leaves the GPU), and the connection's counters and details.
pub struct PictureSink {
    store: Weak<SharedFrame>,
    policy: Arc<CodecErrorPolicy>,
}

impl PictureSink {
    pub fn new(store: Weak<SharedFrame>, policy: Arc<CodecErrorPolicy>) -> Self {
        Self { store, policy }
    }
}

/// What a section of the session's frame store writes with the damage of
/// the graphics frames it presents: their pictures, in arrival order, and
/// the held region as of the latest frame end (`WriteGuard::push_pictures`).
#[derive(Debug, Default)]
pub struct StorePictures {
    pub ops: Vec<PictureOp>,
    pub held: OutputRegion,
}

/// Pixels whose true content upstream's image lacks and the tap could not
/// give it: the session asks the host to send the picture again (task 3.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unpaid {
    /// Held pixels of a surface that were not read back: upstream's surface
    /// and image keep older content there. The store keeps showing them.
    Surface {
        surface: SurfaceId,
        rects: Vec<SurfaceRect>,
        why: ReadBackFailure,
    },
    /// Output pixels only the store has (orphans): left in upstream's image
    /// by a surface deleted, created anew or moved while it held pixels,
    /// where upstream's image keeps older content. Reported when the tap
    /// leaves the GPU, and when they become orphans after it, since nothing
    /// pays them into upstream's image then; when an update whose exact
    /// area is not known here overwrites them, the store shows upstream's
    /// image there from then on, which may be older where the update did
    /// not draw; and when they pass their cap. Also pixels paid back that
    /// the paint at a switch to the canvas could not put into the session's
    /// image ([`GpuMode::not_painted`]).
    Output { rects: Vec<OutputRect> },
    /// Held pixels of a surface whose picture had not reached the store and
    /// did not convert on the CPU for a pay-back: a hardware decoder's
    /// surface whose download failed or broke its contract (task 7.2). Not
    /// reachable for planes, which were checked when the picture went to
    /// the GPU. The store never shows them either.
    Unconverted {
        surface: SurfaceId,
        rects: Vec<SurfaceRect>,
    },
}

/// Whether the store still answers read-backs as far as the tap knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Answers,
    /// A read-back timed out or the GPU failed: asking again would block the
    /// session thread as long, or fail the same way. Held pixels are
    /// reported as not paid back, for this reason, without asking.
    Stuck(ReadBackFailure),
}

/// An operation for the store that has not reached it: an H.264 update sent
/// to the GPU, or the end of 4:4:4 pictures (task 4.2).
#[derive(Debug)]
struct Accepted {
    /// The surface an update paints; `None` for the end of 4:4:4 pictures,
    /// which paints nothing.
    surface: Option<SurfaceId>,
    op: PictureOp,
}

impl Accepted {
    /// An update of `surface`.
    fn update(surface: SurfaceId, op: PictureOp) -> Self {
        Self {
            surface: Some(surface),
            op,
        }
    }

    /// Whether it is an AVC420 update of `surface`.
    fn is_avc420_of(&self, surface: SurfaceId) -> bool {
        self.surface == Some(surface) && matches!(self.op, PictureOp::Avc420(_))
    }
}

/// The graphics frames completed since the session last took them.
#[derive(Debug, Default)]
struct Commit {
    accepted: Vec<Accepted>,
    /// The held region of the output at the latest frame end.
    held: OutputRegion,
}

/// Whether the connection still sends pictures to the GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Gpu,
    Left(GpuExit),
}

/// What the connection's decoder hands over, as the GPU mode follows it
/// (task 7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderOutput {
    /// Planes in main memory: conversion on the GPU.
    Planes,
    /// A hardware decoder's surfaces, which the layer imports as far as the
    /// store told: no copy.
    Surfaces,
    /// Surfaces, after the store told of a failed import or after the tap
    /// left the GPU: the tap asks the decoder for planes before it decodes
    /// again.
    PlanesWanted,
    /// Surfaces from a decoder that was asked for planes and cannot hand
    /// them over: each goes on as it is, downloaded where planes are needed
    /// (by the render thread when its import fails, by the CPU mode).
    SurfacesOnly,
}

/// Upstream's capability state, as the tap last followed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Active,
    /// `request_protocol_reset` was called: upstream ignores everything
    /// until the confirmation and has dropped its surfaces.
    Resetting,
}

/// Why an H.264 update takes the CPU mode although the connection is in
/// the GPU mode: the first update of each reason is logged at INFO with its
/// facts, and every frame converted on the CPU counts with its reason
/// ([`GpuMode::note_cpu`], task 4.2 fix round).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CpuBecause {
    Left,
    FrameStoreGone,
    Ineligible(Ineligible),
    /// No graphics reset gave the output's size on this channel yet. (The
    /// store takes the session image's size, which the latest graphics
    /// reset gave, in the section that writes the update's picture.)
    FrameSize,
    /// Another surface is shown on output pixels the update paints.
    SharedOutput,
    /// The planes would not convert with upstream's function, or not with
    /// its matrix; for a hardware decoder's surface, its announced matrix
    /// or size would not.
    Planes,
    /// The picture's origin is not the surface's (an update without region
    /// rectangles to a destination off the surface's corner).
    OffOrigin,
    /// No rectangle to draw.
    Nothing,
    /// A rectangle lies outside the output, where no read-back reaches.
    OutsideOutput,
    /// The store's picture queue has no room for the frame's pictures.
    NoRoom,
    /// More region rectangles than [`MAX_PICTURE_RECTS`].
    TooManyRects,
    /// Holding the rectangles would pass a cap of held rectangles.
    HeldFull(Full),
    /// An AVC444 surface whose 4:4:4 picture, padded, is larger than the
    /// session's picture, padded: it might not fit a texture of the GPU.
    Avc444TooLarge,
    /// A new 4:4:4 picture would pass [`MAX_AVC444_BYTES`] or
    /// [`MAX_AVC444_PICTURES`]; the connection leaves the GPU.
    Avc444Budget,
}

impl fmt::Display for CpuBecause {
    /// The reason as the session's closing line and details name it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Left | Self::Ineligible(Ineligible::LeftGpu) => "left the GPU",
            Self::FrameStoreGone => "the frame store is gone",
            Self::Ineligible(Ineligible::NoGpuPicture) => "no picture on the GPU",
            Self::Ineligible(Ineligible::TooManyReadBacks) => "too many read-backs",
            Self::Ineligible(Ineligible::UnknownSurface) => "surface unknown",
            Self::Ineligible(Ineligible::NotMapped) => "surface not mapped",
            Self::Ineligible(Ineligible::MappedScaled) => "surface mapped scaled",
            Self::Ineligible(Ineligible::MappedToWindow) => "surface mapped to a window",
            Self::FrameSize => "no output size from a graphics reset yet",
            Self::SharedOutput => "another surface shown where it paints",
            Self::Planes => "a picture not converted as upstream converts it",
            Self::OffOrigin => "a picture off the surface's origin",
            Self::Nothing => "nothing to draw",
            Self::OutsideOutput => "paints outside the output",
            Self::NoRoom => "the frame store's picture queue is full",
            Self::TooManyRects => "too many region rectangles",
            Self::HeldFull(Full::Surface) => "the surface's held rectangles are full",
            Self::HeldFull(Full::Output) => "the output's held rectangles are full",
            Self::Avc444TooLarge => "an AVC444 surface larger than the output",
            Self::Avc444Budget => "AVC444 pictures past their GPU budget",
        })
    }
}

/// What the tap does with a decoded AVC444 update (task 4.2).
pub(super) enum Avc444Offer {
    /// Sent to the GPU.
    Taken,
    /// To be converted on the CPU, for this reason.
    Declined(CpuBecause),
}

/// An AVC444 surface whose 4:4:4 picture the GPU holds, with the
/// operations not in the store yet.
#[derive(Debug, Clone, Copy)]
struct OnGpu {
    /// The surface's width and height.
    surface: (u16, u16),
    /// The picture's bytes on the GPU, charged to [`MAX_AVC444_BYTES`].
    charge: usize,
}

/// A surface's 4:4:4 picture replayed on the CPU (task 4.2).
struct Replayed {
    /// The picture after every operation not in the store yet; `None` when
    /// they end it.
    frame: Option<Yuv444Frame>,
    /// The pixels of each part asked for, tight RGBA rows, as the update
    /// that painted it left the picture.
    pieces: Vec<(SurfaceRect, Vec<u8>)>,
}

/// Why a 4:4:4 picture could not be replayed on the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayFailure {
    /// The store did not give the picture it holds.
    ReadBack(ReadBackFailure),
    /// A view did not convert: a decoder surface's download failed.
    Unconverted,
}

impl ReplayFailure {
    /// The report of `rects` of `surface` that could not be had.
    fn unpaid(self, surface: SurfaceId, rects: Vec<SurfaceRect>) -> Unpaid {
        match self {
            Self::ReadBack(why) => Unpaid::Surface {
                surface,
                rects,
                why,
            },
            Self::Unconverted => Unpaid::Unconverted { surface, rects },
        }
    }
}

/// An AVC444 surface whose 4:4:4 picture the CPU mode had to start from
/// what could be read of the surface's pixels (task 4.2 fix round).
#[derive(Debug, Clone)]
struct Seeded {
    /// The part no main view has painted since: a main view writes every
    /// sample of the pixels it paints (luma, and every chroma sample of
    /// their 2x2 blocks), so only there do views still build on the seed.
    inexact: Region,
    /// Why the picture did not come back, for the reports.
    why: ReplayFailure,
}

/// Which cap of held rectangles an update would pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Full {
    /// [`MAX_HELD_RECTS`] for its surface: that surface is paid back.
    Surface,
    /// [`MAX_OUTPUT_HELD_RECTS`] for the output: every surface is paid back.
    Output,
}

/// What the tap does with a decoded AVC420 picture.
pub(super) enum Offer {
    /// Sent to the GPU.
    Taken,
    /// To be converted on the CPU; the picture comes back, held by nothing
    /// else ([`cpu::unshared`] gives it back whole).
    Declined(Arc<Picture>, CpuBecause),
}

/// What a forwarded command needs beyond its run.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Care {
    /// Surfaces to pay back before it is forwarded, in id order.
    pub(super) pay_back: Vec<SurfaceId>,
    /// A surface with held pixels a decoded update writes: if upstream drops
    /// the update instead, that surface is paid back after it.
    pub(super) watch: Option<SurfaceId>,
    /// A surface whose held pixels the command cuts: afterwards its region
    /// is held to the caps ([`GpuMode::overgrown`]).
    pub(super) cuts: Option<SurfaceId>,
}

impl Care {
    pub(super) fn is_needed(&self) -> bool {
        !self.pay_back.is_empty() || self.watch.is_some() || self.cuts.is_some()
    }
}

/// The GPU mode of one connection's tap.
pub(super) struct GpuMode {
    sink: PictureSink,
    held: HeldRegions,
    /// The output size the latest accepted graphics reset gave, which the
    /// session's image and, once presented, its store take.
    output: Option<(u32, u32)>,
    /// Pictures of the graphics frame in progress.
    pending: Vec<Accepted>,
    /// Frames completed since the session last took them.
    ready: Option<Commit>,
    /// The surfaces of the operations the session took last, in order, to
    /// follow a refused push.
    taken: Vec<Option<SurfaceId>>,
    /// Pictures the store refused, while the tap leaves the GPU.
    refused: Vec<Accepted>,
    /// Each surface's held pixels at the latest frame end, placed: what
    /// upstream's image lacks there.
    committed: Vec<(SurfaceId, OutputPoint, Region)>,
    /// Output pixels whose newest content only the store has, left by
    /// surfaces that are gone or moved.
    orphans: OutputRegion,
    mode: Mode,
    /// What the decoder hands over (task 7.2).
    decoder_output: DecoderOutput,
    /// What a hardware decoder's pictures take once the layer could not
    /// import one (task 7.3).
    after_import: ImportFallback,
    /// A reason to leave the GPU found while handling a command; the tap
    /// leaves once the command is done.
    exit: Option<GpuExit>,
    protocol: Protocol,
    /// At most [`MAX_UNPAID`] reports; `further` counts those beyond.
    unpaid: Vec<Unpaid>,
    further: u64,
    /// The orphans reported already as held pixels not paid back.
    reported: OutputRegion,
    reach: Reach,
    /// What the pay-backs of leaving the GPU wrote into upstream's surfaces,
    /// placed on the output, until a frame's end puts it into upstream's
    /// image: a switch to the canvas paints it into the image at once
    /// ([`Self::take_left_pixels`], task 3.8). At most the held pixels,
    /// which lie on the output without overlapping: one output's worth.
    left_pixels: Vec<RectPixels>,
    /// The AVC444 surfaces whose 4:4:4 picture the GPU holds (task 4.2),
    /// counting the operations not in the store yet; the tap's CPU mode
    /// holds none for them. Its picture comes back to the CPU when an update
    /// of it takes the CPU mode, and when the tap leaves the GPU.
    avc444: BTreeMap<SurfaceId, OnGpu>,
    /// The sum of their charges.
    avc444_bytes: usize,
    /// Their budget: [`MAX_AVC444_BYTES`], or a test's.
    avc444_budget: usize,
    /// How many there may be: [`MAX_AVC444_PICTURES`], or a test's.
    avc444_cap: usize,
    /// AVC444 surfaces whose 4:4:4 picture did not come back from the GPU
    /// whole: the CPU mode's started from what could be read of the
    /// surface's pixels (task 4.2 fix round). Each keeps the part no main
    /// view has painted since, where a view that paints it is inexact.
    seeded: BTreeMap<SurfaceId, Seeded>,
    /// The reasons logged so far why updates took the CPU mode, each once.
    declines: Vec<String>,
    /// Whether a read-back a full picture queue cost was logged.
    full_queue_logged: bool,
    /// Read-backs asked of the store, for tests.
    #[cfg(test)]
    asked: u32,
}

impl GpuMode {
    /// The GPU mode of a tap whose decoder hands over `decoder` pictures.
    pub(super) fn new(sink: PictureSink, decoder: PictureOutput) -> Self {
        Self {
            sink,
            held: HeldRegions::default(),
            output: None,
            pending: Vec::new(),
            ready: None,
            taken: Vec::new(),
            refused: Vec::new(),
            committed: Vec::new(),
            orphans: OutputRegion::default(),
            mode: Mode::Gpu,
            decoder_output: match decoder {
                PictureOutput::Planes => DecoderOutput::Planes,
                PictureOutput::Surfaces => DecoderOutput::Surfaces,
            },
            after_import: ImportFallback::GpuConversion,
            exit: None,
            protocol: Protocol::Active,
            unpaid: Vec::new(),
            further: 0,
            reported: OutputRegion::default(),
            reach: Reach::Answers,
            left_pixels: Vec::new(),
            avc444: BTreeMap::new(),
            avc444_bytes: 0,
            avc444_budget: MAX_AVC444_BYTES,
            avc444_cap: MAX_AVC444_PICTURES,
            seeded: BTreeMap::new(),
            declines: Vec::new(),
            full_queue_logged: false,
            #[cfg(test)]
            asked: 0,
        }
    }

    /// The budget of the AVC444 surfaces' 4:4:4 pictures, for tests.
    #[cfg(test)]
    pub(super) fn set_avc444_budget(&mut self, bytes: usize) {
        self.avc444_budget = bytes;
    }

    /// The cap of 4:4:4 pictures on the GPU, for tests.
    #[cfg(test)]
    pub(super) fn set_avc444_cap(&mut self, pictures: usize) {
        self.avc444_cap = pictures;
    }

    /// Upstream accepted a graphics reset to `width` x `height`: the
    /// session's image has that size from now on, and so has the store
    /// from the section that writes the next pictures on
    /// (`session::write_store_section`).
    pub(super) fn output_reset(&mut self, width: u32, height: u32) {
        self.output = Some((width, height));
    }

    /// The channel started (again): the session's image may have the
    /// connection's desktop size rather than the latest graphics reset's
    /// until the host resets the graphics, so no picture goes to the GPU
    /// before it does.
    pub(super) fn output_unknown(&mut self) {
        self.output = None;
    }

    /// The output as a rectangle; empty while its size is unknown.
    fn frame(&self) -> Option<OutputRect> {
        let (width, height) = self.output?;
        OutputRect::new(0, 0, width, height)
    }

    /// Follows upstream's capability state before a message: a protocol
    /// reset the application asked for dropped every surface (and their
    /// held pixels, which become orphans: upstream's image keeps them) and
    /// the frame in progress.
    pub(super) fn follow_protocol(&mut self, resetting: bool) {
        match (self.protocol, resetting) {
            (Protocol::Active, true) => {
                self.protocol = Protocol::Resetting;
                let surfaces: Vec<SurfaceId> = self.committed.iter().map(|(s, _, _)| *s).collect();
                for surface in surfaces {
                    self.orphan(surface);
                }
                self.pending.clear();
                // Upstream dropped the surfaces the pay-backs wrote into;
                // their pixels in its image are orphans now.
                self.left_pixels.clear();
                self.held.reset_protocol();
                // And its 4:4:4 pictures, as the GPU does after what it has.
                self.end_every_avc444();
                self.seeded.clear();
                // The host resets the graphics after the protocol.
                self.output = None;
            }
            (Protocol::Resetting, false) => self.protocol = Protocol::Active,
            (Protocol::Active, false) | (Protocol::Resetting, true) => {}
        }
    }

    /// Whether the decoded AVC420 picture of an update to `surface_id`, of
    /// `surface` size, painting `pieces`, goes to the GPU; if so it is
    /// queued for the store, its rectangles are held and the update is
    /// reported, and nothing is written into upstream's surface. Otherwise
    /// it comes back for the CPU mode. An update is never split.
    pub(super) fn offer(
        &mut self,
        surface_id: u16,
        surface: (u16, u16),
        pieces: &[Piece],
        picture: Picture,
    ) -> Offer {
        let (store, origin, rects) = match self.eligible(surface_id, surface, pieces, &picture) {
            Ok(eligible) => eligible,
            Err(why) => return Offer::Declined(Arc::new(picture), why),
        };
        // A surface goes without a copy while the store has told of no
        // failed import (task 7.2); planes are converted on the GPU.
        let path = match (&picture, self.decoder_output) {
            (Picture::Surface(_), DecoderOutput::Surfaces) => PicturePath::NoCopy,
            (Picture::Surface(_), _) | (Picture::Planes(_), _) => PicturePath::GpuConversion,
        };
        let op = Avc420Op {
            picture: Arc::new(picture),
            surface_origin: origin,
            rects,
        };
        // Every picture the next push carries, this one included: the store
        // only empties its queue meanwhile, so the answer holds.
        if !self.has_room_with(&store, PictureOp::Avc420(op.clone())) {
            return Offer::Declined(op.picture, CpuBecause::NoRoom);
        }
        let surface = SurfaceId(surface_id);
        self.held.hold_merged(surface, &op.rects);
        let destinations: Vec<ExclusiveRectangle> = pieces
            .iter()
            .map(|piece| piece.destination.clone())
            .collect();
        self.sink
            .policy
            .note_gpu_picture(Codec1Type::Avc420, path, surface_id, &destinations);
        self.pending
            .push(Accepted::update(surface, PictureOp::Avc420(op)));
        Offer::Taken
    }

    /// Whether the store takes `op` with every operation not in it yet; the
    /// store only empties its queue meanwhile, so the answer holds. The
    /// clones go before this returns, so a picture comes back unshared.
    fn has_room_with(&self, store: &SharedFrame, op: PictureOp) -> bool {
        let mut frame_ops: Vec<PictureOp> = self.unpushed().map(|a| a.op.clone()).collect();
        frame_ops.push(op);
        store.has_room_for(&frame_ops)
    }

    /// The store, the surface's origin and the rectangles of the picture's
    /// operation, or why the update takes the CPU mode.
    fn eligible(
        &mut self,
        surface_id: u16,
        surface: (u16, u16),
        pieces: &[Piece],
        picture: &Picture,
    ) -> Result<(Arc<SharedFrame>, OutputPoint, Vec<SurfaceRect>), CpuBecause> {
        if let Mode::Left(_) = self.mode {
            return Err(CpuBecause::Left);
        }
        if pieces.len() > MAX_PICTURE_RECTS {
            return Err(CpuBecause::TooManyRects);
        }
        let Some(store) = self.sink.store.upgrade() else {
            self.ask_exit(GpuExit::FrameStoreGone);
            return Err(CpuBecause::FrameStoreGone);
        };
        let id = SurfaceId(surface_id);
        let origin = match self.held.eligibility(id, GpuPicture::Present) {
            Eligibility::Eligible { origin } => origin,
            Eligibility::Ineligible(why) => {
                if why == Ineligible::TooManyReadBacks {
                    self.ask_exit(GpuExit::TooManyReadBacks);
                }
                return Err(CpuBecause::Ineligible(why));
            }
        };
        // The store takes the session image's size, the latest graphics
        // reset's, in the section that writes this picture (task 4.2 fix
        // round): its size now does not matter.
        let frame = self.frame().ok_or(CpuBecause::FrameSize)?;
        if !converts_as_upstream(picture) {
            return Err(CpuBecause::Planes);
        }
        let rects = operation_rects(pieces, surface).ok_or(CpuBecause::OffOrigin)?;
        if rects.is_empty() {
            return Err(CpuBecause::Nothing);
        }
        let inside = rects.iter().all(|&rect| {
            placed_rect(origin, rect).is_some_and(|placed| {
                placed.right() <= frame.right() && placed.bottom() <= frame.bottom()
            })
        });
        if !inside {
            return Err(CpuBecause::OutsideOutput);
        }
        if self.held.shown_over(id, origin, &rects) {
            return Err(CpuBecause::SharedOutput);
        }
        self.within_caps(id, &rects)?;
        Ok((store, origin, rects))
    }

    /// Whether holding `rects` of `surface`, merged
    /// ([`HeldRegions::hold_merged`]), keeps the held regions within their
    /// caps: at most [`MAX_HELD_RECTS`] for the surface, at most
    /// [`MAX_OUTPUT_HELD_RECTS`] for the output.
    fn within_caps(&self, surface: SurfaceId, rects: &[SurfaceRect]) -> Result<(), CpuBecause> {
        let before = self.held.held_rects(surface);
        let after = self
            .held
            .with_held(surface, rects)
            .map_or(rects.len(), |held| held.rects().len());
        if after > MAX_HELD_RECTS {
            return Err(CpuBecause::HeldFull(Full::Surface));
        }
        if self.output_held_rects() - before + after > MAX_OUTPUT_HELD_RECTS {
            return Err(CpuBecause::HeldFull(Full::Output));
        }
        Ok(())
    }

    /// Whether the decoded AVC444 update `views` of surface `surface_id`,
    /// of `surface` size, whose auxiliary view has `layout`, goes to the GPU
    /// (task 4.2); if so its operation is queued for the store, its painted
    /// rectangles are held and the update is reported, and nothing is
    /// written into upstream's surface. The surface's 4:4:4 picture comes
    /// along: new, or handed over from `frames`, the CPU mode's, where that
    /// holds one (`restore`), or kept where the GPU holds it. Otherwise the
    /// update takes the CPU mode, for the reason given; the caller then
    /// takes the picture back from the GPU first
    /// ([`Self::take_back_avc444`]).
    pub(super) fn offer_avc444(
        &mut self,
        pdu: &WireToSurface1Pdu,
        surface: (u16, u16),
        layout: Avc444Layout,
        views: &avc444::Decoded,
        frames: &mut avc444::Frames,
    ) -> Avc444Offer {
        let surface_id = SurfaceId(pdu.surface_id);
        let painted: Vec<SurfaceRect> = views
            .painted(surface)
            .iter()
            .filter_map(|rect| SurfaceRect::new(rect.left, rect.top, rect.right, rect.bottom))
            .collect();
        let (store, origin) = match self.avc444_eligible(surface_id, surface, views, &painted) {
            Ok(eligible) => eligible,
            Err(why) => return Avc444Offer::Declined(why),
        };
        let kept = self.avc444.contains_key(&surface_id);
        let charge = avc444_charge(surface);
        let past_budget = self.avc444_bytes.saturating_add(charge) > self.avc444_budget
            || self.avc444.len() >= self.avc444_cap;
        if !kept && past_budget {
            self.ask_exit(GpuExit::Avc444Budget);
            return Avc444Offer::Declined(CpuBecause::Avc444Budget);
        }
        let start = if kept {
            Avc444Start::Kept
        } else {
            match frames.take(pdu.surface_id) {
                Some(frame) => Avc444Start::Restored(Arc::new(frame)),
                None => Avc444Start::New,
            }
        };
        let (main, auxiliary) = views.op_views();
        let op = Avc444Op {
            surface_id,
            surface,
            surface_origin: origin,
            start,
            main,
            auxiliary: auxiliary.map(|view| (layout, view)),
        };
        if !self.has_room_with(&store, PictureOp::Avc444(op.clone())) {
            // The CPU mode's picture goes back where it was.
            // It was there a moment ago, within the budget: it fits again.
            if let Avc444Start::Restored(frame) = op.start {
                let frame = Arc::try_unwrap(frame).unwrap_or_else(|shared| (*shared).clone());
                let _kept = frames.put(pdu.surface_id, frame);
            }
            return Avc444Offer::Declined(CpuBecause::NoRoom);
        }
        // No copy while every view is a decoder's surface the layer imports
        // (task 7.2); planes, or a picture the decoder handed over as planes
        // (its pool was full), are converted on the GPU.
        let surfaces = views
            .pictures()
            .all(|picture| matches!(&**picture, Picture::Surface(_)));
        let path = match (surfaces, self.decoder_output) {
            (true, DecoderOutput::Surfaces) => PicturePath::NoCopy,
            _ => PicturePath::GpuConversion,
        };
        if !kept {
            self.avc444.insert(surface_id, OnGpu { surface, charge });
            self.avc444_bytes = self.avc444_bytes.saturating_add(charge);
        }
        self.held.hold_merged(surface_id, &painted);
        let destinations: Vec<ExclusiveRectangle> =
            painted.iter().map(|&rect| wire_rect(rect)).collect();
        self.sink
            .policy
            .note_gpu_picture(pdu.codec_id, path, pdu.surface_id, &destinations);
        self.pending
            .push(Accepted::update(surface_id, PictureOp::Avc444(op)));
        Avc444Offer::Taken
    }

    /// The store and the surface's origin for an AVC444 update of
    /// `surface` painting `painted`, or why it takes the CPU mode: the rules
    /// of AVC420 ([`Self::eligible`]), except that its pictures need not
    /// start at a destination (upstream applies the views from the
    /// surface's corner) and that an update painting nothing still goes,
    /// since its views may change the 4:4:4 picture; and its 4:4:4 picture
    /// must fit wherever the session's picture fits.
    fn avc444_eligible(
        &mut self,
        surface_id: SurfaceId,
        surface: (u16, u16),
        views: &avc444::Decoded,
        painted: &[SurfaceRect],
    ) -> Result<(Arc<SharedFrame>, OutputPoint), CpuBecause> {
        if let Mode::Left(_) = self.mode {
            return Err(CpuBecause::Left);
        }
        if views.most_rectangles() > MAX_PICTURE_RECTS {
            return Err(CpuBecause::TooManyRects);
        }
        let Some(store) = self.sink.store.upgrade() else {
            self.ask_exit(GpuExit::FrameStoreGone);
            return Err(CpuBecause::FrameStoreGone);
        };
        let origin = match self.held.eligibility(surface_id, GpuPicture::Present) {
            Eligibility::Eligible { origin } => origin,
            Eligibility::Ineligible(why) => {
                if why == Ineligible::TooManyReadBacks {
                    self.ask_exit(GpuExit::TooManyReadBacks);
                }
                return Err(CpuBecause::Ineligible(why));
            }
        };
        // As for AVC420 ([`Self::eligible`]): the store's size now does not
        // matter.
        let frame = self.frame().ok_or(CpuBecause::FrameSize)?;
        if !views
            .pictures()
            .all(|picture| view_converts_as_upstream(picture))
        {
            return Err(CpuBecause::Planes);
        }
        let padded = |side: u32| side.next_multiple_of(MACROBLOCK);
        if padded(u32::from(surface.0)) > padded(frame.width())
            || padded(u32::from(surface.1)) > padded(frame.height())
        {
            return Err(CpuBecause::Avc444TooLarge);
        }
        let inside = painted.iter().all(|&rect| {
            placed_rect(origin, rect).is_some_and(|placed| {
                placed.right() <= frame.right() && placed.bottom() <= frame.bottom()
            })
        });
        if !inside {
            return Err(CpuBecause::OutsideOutput);
        }
        if self.held.shown_over(surface_id, origin, painted) {
            return Err(CpuBecause::SharedOutput);
        }
        self.within_caps(surface_id, painted)?;
        Ok((store, origin))
    }

    /// An H.264 update of `surface` took the CPU mode for `why` (task 4.2
    /// fix round): its graphics frame counts with the reason in the
    /// session's closing line and details, and the first update of each
    /// reason on the connection is logged at INFO with what decided it:
    /// `update`, what the update brought, and the mode's own facts.
    pub(super) fn note_cpu(
        &mut self,
        why: CpuBecause,
        surface: SurfaceId,
        update: impl FnOnce() -> String,
    ) {
        let reason = match (why, self.mode) {
            (CpuBecause::Left | CpuBecause::Ineligible(Ineligible::LeftGpu), Mode::Left(exit)) => {
                PictureChoice::left_gpu(exit).reason.to_string()
            }
            _ => why.to_string(),
        };
        if !self.declines.contains(&reason) {
            log::info!(
                "H.264 update converted on the CPU, the first for this reason on the \
                 connection: {reason} ({}; {})",
                update(),
                self.situation(surface)
            );
            self.declines.push(reason.clone());
        }
        self.sink.policy.note_cpu_update(&reason);
    }

    /// What the GPU mode knows that decides whether an update of `surface`
    /// goes to the GPU, for the log.
    fn situation(&self, surface: SurfaceId) -> String {
        let output = match self.output {
            Some((width, height)) => format!("output {width}x{height} from the graphics reset"),
            None => "no graphics reset yet".to_owned(),
        };
        let store = match self.sink.store.upgrade() {
            Some(store) => {
                let (width, height) = store.dimensions();
                format!("frame store {width}x{height}")
            }
            None => "no frame store".to_owned(),
        };
        let others = self.held.others_on_output(surface);
        let others = if others.is_empty() {
            "no other surface on the output".to_owned()
        } else {
            let others: Vec<String> = others
                .iter()
                .map(|(other, area)| {
                    format!(
                        "surface {} on ({}, {})-({}, {})",
                        other.0,
                        area.left(),
                        area.top(),
                        area.right(),
                        area.bottom()
                    )
                })
                .collect();
            others.join(", ")
        };
        format!(
            "{output}; {store}; surface {}: {}; {others}; held rectangles {} of the surface, {} \
             of the output; read-backs {}; AVC444 pictures on the GPU {} ({} of {} bytes); {}",
            surface.0,
            self.held.describe(surface),
            self.held.held_rects(surface),
            self.output_held_rects(),
            self.held.read_backs(),
            self.avc444.len(),
            self.avc444_bytes,
            self.avc444_budget,
            match self.mode {
                Mode::Gpu => "on the GPU".to_owned(),
                Mode::Left(exit) => format!("left the GPU: {exit}"),
            }
        )
    }

    /// Whether the GPU holds AVC444 surface `surface`'s 4:4:4 picture.
    #[cfg(test)]
    pub(super) fn holds_avc444(&self, surface: SurfaceId) -> bool {
        self.avc444.contains_key(&surface)
    }

    /// Follows what upstream released of its 4:4:4 pictures (task 4.2):
    /// those the GPU holds end there too, after the operations before.
    pub(super) fn release_avc444(&mut self, released: &Releases) {
        // A seeded picture ends with them: the next starts anew, as
        // upstream's.
        match released {
            Releases::Every => self.seeded.clear(),
            Releases::Surfaces(surfaces) => {
                for &surface in surfaces {
                    self.seeded.remove(&SurfaceId(surface));
                }
            }
        }
        match released {
            Releases::Every => {
                if !self.avc444.is_empty() {
                    self.end_every_avc444();
                }
            }
            Releases::Surfaces(surfaces) => {
                let ended: Vec<SurfaceId> = surfaces
                    .iter()
                    .map(|&surface| SurfaceId(surface))
                    .filter(|surface| self.avc444.contains_key(surface))
                    .collect();
                if !ended.is_empty() {
                    self.end_avc444(ended);
                }
            }
        }
    }

    /// The GPU's 4:4:4 pictures of `surfaces` end, after the operations
    /// queued before.
    fn end_avc444(&mut self, surfaces: Vec<SurfaceId>) {
        for surface in &surfaces {
            if let Some(on_gpu) = self.avc444.remove(surface) {
                self.avc444_bytes = self.avc444_bytes.saturating_sub(on_gpu.charge);
            }
        }
        self.pending.push(Accepted {
            surface: None,
            op: PictureOp::Avc444Dropped(Avc444Release::Surfaces(surfaces)),
        });
    }

    /// Every 4:4:4 picture of the GPU ends, after the operations queued
    /// before; also those a connection before this one left in the store.
    fn end_every_avc444(&mut self) {
        self.avc444.clear();
        self.avc444_bytes = 0;
        self.pending.push(Accepted {
            surface: None,
            op: PictureOp::Avc444Dropped(Avc444Release::Every),
        });
    }

    /// Takes AVC444 surface `surface`'s 4:4:4 picture back from the GPU into
    /// `frames`, the CPU mode's (task 4.2): the picture the store holds,
    /// read back, with the surface's operations not in the store yet
    /// replayed on the CPU ([`Self::replay_avc444`]). The GPU's picture
    /// ends there, after those operations, which still paint what they
    /// hold. When the picture cannot be had (the read-back failed, a view
    /// did not convert), the CPU mode starts the surface with a new one, as
    /// upstream after a reset, and the whole surface is reported, so the
    /// session asks the host to draw it again. Nothing happens for a
    /// surface whose picture the GPU does not hold.
    pub(super) fn take_back_avc444(
        &mut self,
        surface: SurfaceId,
        frames: &mut avc444::Frames,
        because: Option<CpuBecause>,
    ) {
        let Some(on_gpu) = self.avc444.get(&surface).copied() else {
            return;
        };
        let read_backs = self.held.read_backs();
        let replayed = self.replay_avc444(surface, &BTreeMap::new());
        if because == Some(CpuBecause::NoRoom) && self.held.read_backs() > read_backs {
            self.note_full_queue_read_back(surface);
        }
        let failed = match replayed {
            Ok(Replayed {
                frame: Some(frame), ..
            }) => {
                if frames.put(surface.0, frame) {
                    None
                } else {
                    Some(ReplayFailure::Unconverted)
                }
            }
            // Not reachable: an end of the picture takes it off the GPU.
            Ok(Replayed { frame: None, .. }) => None,
            Err(failed) => Some(failed),
        };
        if let Some(failed) = failed {
            log::warn!(
                "The 4:4:4 picture of surface {} did not come back from the GPU ({failed:?}); \
                 the CPU starts it from the pixels that can be read and the host is asked to \
                 draw the surface again",
                surface.0
            );
            let (width, height) = on_gpu.surface;
            let whole: Vec<SurfaceRect> =
                SurfaceRect::new(0, 0, width, height).into_iter().collect();
            self.seed_avc444(surface, on_gpu.surface, frames);
            let mut inexact = Region::default();
            for &rect in &whole {
                inexact.add(rect);
            }
            self.seeded.insert(
                surface,
                Seeded {
                    inexact,
                    why: failed,
                },
            );
            self.report(failed.unpaid(surface, whole));
        }
        self.end_avc444(vec![surface]);
    }

    /// Starts the CPU mode's 4:4:4 picture of AVC444 surface `surface`, of
    /// `size`, whose picture did not come back from the GPU (task 4.2 fix
    /// round): upstream's forward transform (`Yuv444Frame::from_rgba`) of
    /// the surface's pixels as the store shows them, read back where the
    /// surface lies on the output unscaled, black elsewhere and when
    /// nothing can be read. (Upstream's own surface pixels are not readable
    /// through its client's API, and the store shows the newest of them.)
    fn seed_avc444(&mut self, surface: SurfaceId, size: (u16, u16), frames: &mut avc444::Frames) {
        let (width, height) = size;
        let row = usize::from(width) * 4;
        let mut rgba = vec![0u8; row * usize::from(height)];
        let whole = SurfaceRect::new(0, 0, width, height);
        let origin = self.held.origin(surface);
        let asked = match (
            self.reach,
            self.sink.store.upgrade(),
            origin,
            self.frame(),
            whole,
        ) {
            (Reach::Answers, Some(store), Some(origin), Some(frame), Some(whole)) => {
                let mut region = Region::default();
                region.add(whole);
                let asked = OutputRegion::placed(frame, origin, &region);
                #[cfg(test)]
                {
                    self.asked += 1;
                }
                match store.read_back(&asked, READ_BACK_WAIT) {
                    Ok(answer) => Some((answer, origin)),
                    Err(error) => {
                        log::warn!(
                            "The pixels of surface {} were not read back to start its 4:4:4 \
                             picture: {error}",
                            surface.0
                        );
                        let failure = ReadBackFailure::from(&error);
                        if let ReadBackFailure::TimedOut | ReadBackFailure::Gpu = failure {
                            self.reach = Reach::Stuck(failure);
                        }
                        self.ask_exit(GpuExit::ReadBack(failure));
                        None
                    }
                }
            }
            _ => None,
        };
        if let Some((answer, origin)) = asked {
            if !answer.is_empty() {
                self.sink.policy.note_read_back();
                self.held.count_read_back();
                if self.held.read_backs() > MAX_READ_BACKS {
                    self.ask_exit(GpuExit::TooManyReadBacks);
                }
            }
            for pixels in answer {
                let Some(rect) = surface_rect(pixels.rect, origin) else {
                    continue;
                };
                let width = usize::from(rect.width()) * 4;
                for (y, line) in pixels.rgba.chunks_exact(width).enumerate() {
                    let at = (usize::from(rect.top()) + y) * row + usize::from(rect.left()) * 4;
                    if let Some(target) = rgba.get_mut(at..at + width) {
                        target.copy_from_slice(line);
                    }
                }
            }
        }
        let frame = Yuv444Frame::from_rgba(&rgba, width, height)
            .unwrap_or_else(|| Yuv444Frame::new(width, height));
        // Within the budget it was taken from; a picture it does not allow
        // starts black where upstream's would, which the reports cover.
        let _kept = frames.put(surface.0, frame);
    }

    /// The views of an AVC444 update of `surface` were applied (on the GPU
    /// or on the CPU), the main view's painting `main` and the update
    /// painting `painted` (task 4.2 fix round): on a surface whose picture
    /// was seeded ([`Self::take_back_avc444`]), the part a main view
    /// painted is exact from now on, and the pixels the update painted on
    /// the rest are reported, so the session asks the host to draw them
    /// again.
    pub(super) fn painted_avc444(
        &mut self,
        surface: SurfaceId,
        main: &[SurfaceRect],
        painted: &[SurfaceRect],
    ) {
        let Some(seeded) = self.seeded.get_mut(&surface) else {
            return;
        };
        for &rect in main {
            seeded.inexact.subtract(rect);
        }
        let mut inexact = Vec::new();
        for &rect in painted {
            inexact.extend(
                seeded
                    .inexact
                    .rects()
                    .iter()
                    .filter_map(|&left| left.intersection(rect)),
            );
        }
        let why = seeded.why;
        if seeded.inexact.is_empty() {
            self.seeded.remove(&surface);
        }
        if !inexact.is_empty() {
            self.report(why.unpaid(surface, inexact));
        }
    }

    /// Whether AVC444 surface `surface`'s picture was seeded and a part of
    /// it still builds on the seed ([`Self::painted_avc444`]).
    pub(super) fn is_seeded(&self, surface: SurfaceId) -> bool {
        self.seeded.contains_key(&surface)
    }

    /// The part of AVC444 surface `surface` where its picture still builds
    /// on a seed, for tests.
    #[cfg(test)]
    pub(super) fn seeded_avc444(&self, surface: SurfaceId) -> Option<&Region> {
        self.seeded.get(&surface).map(|seeded| &seeded.inexact)
    }

    /// A full picture queue made an AVC444 update take its surface's 4:4:4
    /// picture back with a read-back: counted for the closing line, and the
    /// first logged (task 4.3 measures what it costs).
    fn note_full_queue_read_back(&mut self, surface: SurfaceId) {
        self.sink.policy.note_full_queue_read_back();
        if !self.full_queue_logged {
            self.full_queue_logged = true;
            log::info!(
                "The frame store's picture queue was full: the 4:4:4 picture of surface {} came \
                 back from the GPU with a read-back (the session waits for it; counted among \
                 the read-backs)",
                surface.0
            );
        }
    }

    /// AVC444 surface `surface`'s 4:4:4 picture replayed on the CPU (task
    /// 4.2): from the picture its first operation not in the store yet
    /// starts with (a new one, upstream's frame handed over, or the one the
    /// store holds, read back), each of those operations applied in order
    /// with upstream's own functions; and, after the operation at each place
    /// of `parts` (among [`Self::unpushed`]), the pixels of those parts.
    /// Without such operations it is the picture the store holds.
    fn replay_avc444(
        &mut self,
        surface: SurfaceId,
        parts: &BTreeMap<usize, Vec<SurfaceRect>>,
    ) -> Result<Replayed, ReplayFailure> {
        let ops: Vec<(usize, PictureOp)> = self
            .unpushed()
            .enumerate()
            .filter(|(_, accepted)| match &accepted.op {
                PictureOp::Avc444(op) => op.surface_id == surface,
                PictureOp::Avc444Dropped(release) => release.includes(surface),
                PictureOp::Avc420(_) => false,
            })
            .map(|(index, accepted)| (index, accepted.op.clone()))
            .collect();
        // Operations before the latest that starts the picture anew, up to
        // the first part asked for, change nothing asked: the replay starts
        // there, without a read-back when it can.
        let first_part = parts.keys().next().copied();
        let starts_anew = |op: &PictureOp| match op {
            PictureOp::Avc444(op) => !matches!(op.start, Avc444Start::Kept),
            PictureOp::Avc444Dropped(_) => true,
            PictureOp::Avc420(_) => false,
        };
        let from = ops
            .iter()
            .rposition(|(index, op)| {
                first_part.is_none_or(|first| *index <= first) && starts_anew(op)
            })
            .unwrap_or(0);
        // `None` until an operation says what the picture is.
        let mut frame: Option<Option<Yuv444Frame>> = None;
        let mut pieces = Vec::new();
        for (index, op) in ops.into_iter().skip(from) {
            let op = match op {
                PictureOp::Avc444(op) => op,
                PictureOp::Avc444Dropped(_) => {
                    frame = Some(None);
                    continue;
                }
                PictureOp::Avc420(_) => continue,
            };
            let (width, height) = op.surface;
            let mut picture = match (&op.start, frame.take()) {
                (Avc444Start::New, _) => Yuv444Frame::new(width, height),
                (Avc444Start::Restored(restored), _) => restored.as_ref().clone(),
                (Avc444Start::Kept, Some(Some(kept))) => kept,
                (Avc444Start::Kept, None) => self.read_back_avc444(surface)?,
                // Not reachable: an update after the end of a picture starts
                // a new one.
                (Avc444Start::Kept, Some(None)) => Yuv444Frame::new(width, height),
            };
            let views = avc444::op_views(&op).map_err(|_| ReplayFailure::Unconverted)?;
            // Without an auxiliary view the layout is not read.
            let layout = op
                .auxiliary
                .as_ref()
                .map_or(Avc444Layout::V1, |(layout, _)| *layout);
            views.apply(&mut picture, layout);
            for &part in parts.get(&index).into_iter().flatten() {
                pieces.push((part, picture.to_rgba(&wire_rect(part))));
            }
            frame = Some(Some(picture));
        }
        let frame = match frame {
            Some(frame) => frame,
            None => Some(self.read_back_avc444(surface)?),
        };
        Ok(Replayed { frame, pieces })
    }

    /// AVC444 surface `surface`'s 4:4:4 picture as the store holds it after
    /// every operation pushed: a read-back (task 4.2), counted as one,
    /// which fails and leaves the GPU as a read-back of pixels does.
    fn read_back_avc444(&mut self, surface: SurfaceId) -> Result<Yuv444Frame, ReplayFailure> {
        let asked = match (self.reach, self.sink.store.upgrade()) {
            (Reach::Stuck(failure), _) => Err((failure, None)),
            (Reach::Answers, None) => {
                Err((ReadBackFailure::NoRenderer, Some(GpuExit::FrameStoreGone)))
            }
            (Reach::Answers, Some(store)) => {
                #[cfg(test)]
                {
                    self.asked += 1;
                }
                store
                    .read_back_avc444(surface, READ_BACK_WAIT)
                    .map_err(|error| {
                        log::warn!(
                            "The 4:4:4 picture of surface {} was not read back: {error}",
                            surface.0
                        );
                        let failure = ReadBackFailure::from(&error);
                        (failure, Some(GpuExit::ReadBack(failure)))
                    })
            }
        };
        match asked {
            Ok(texels) => {
                self.sink.policy.note_read_back();
                self.held.count_read_back();
                if self.held.read_backs() > MAX_READ_BACKS {
                    self.ask_exit(GpuExit::TooManyReadBacks);
                }
                crate::renderer::avc444::upstream_frame(&texels).map_err(|error| {
                    log::warn!(
                        "The 4:4:4 picture of surface {} read back did not convert: {error}",
                        surface.0
                    );
                    ReplayFailure::ReadBack(ReadBackFailure::Gpu)
                })
            }
            Err((failure, exit)) => {
                if let ReadBackFailure::TimedOut | ReadBackFailure::Gpu = failure {
                    self.reach = Reach::Stuck(failure);
                }
                if let Some(exit) = exit {
                    self.ask_exit(exit);
                }
                Err(ReplayFailure::ReadBack(failure))
            }
        }
    }

    /// The rectangles held over the output: every surface's and the orphans.
    fn output_held_rects(&self) -> usize {
        self.held.total_held_rects() + self.orphans.rects().count()
    }

    /// The surfaces to pay back before the tap writes `rects` of surface
    /// `surface_id` on the CPU, the GPU having declined the update for `why`
    /// (`None` for AVC444, which never goes to it): the surface itself when
    /// the write would cut more rectangles out of its held pixels than
    /// [`MAX_UPDATE_RECTS`], when its region is full, or when the cut would
    /// fragment it past [`MAX_HELD_RECTS`] ([`cuts_past_cap`]); every surface
    /// that holds pixels when the output's region is full. Paid back, a
    /// region is empty, and the write costs it nothing.
    pub(super) fn before_cpu_write(
        &self,
        surface_id: u16,
        rects: &[ExclusiveRectangle],
        why: Option<CpuBecause>,
    ) -> Vec<SurfaceId> {
        let surface = SurfaceId(surface_id);
        if why == Some(CpuBecause::HeldFull(Full::Output)) {
            return self.held_surfaces();
        }
        let Some(held) = self.held.region(surface).filter(|held| !held.is_empty()) else {
            return Vec::new();
        };
        let full = why == Some(CpuBecause::HeldFull(Full::Surface));
        let fragments = || {
            let cuts: Vec<SurfaceRect> = rects
                .iter()
                .filter_map(|rect| SurfaceRect::new(rect.left, rect.top, rect.right, rect.bottom))
                .collect();
            cuts_past_cap(held, &cuts)
        };
        if full || rects.len() > MAX_UPDATE_RECTS || fragments() {
            vec![surface]
        } else {
            Vec::new()
        }
    }

    /// Every surface that holds pixels, in id order.
    fn held_surfaces(&self) -> Vec<SurfaceId> {
        let mut surfaces: Vec<SurfaceId> = self.held.held().map(|(surface, _)| surface).collect();
        surfaces.sort_unstable();
        surfaces
    }

    /// The surfaces to pay back after writes cut held regions: each whose
    /// region passed [`MAX_HELD_RECTS`], or every surface that holds pixels
    /// when the output passed [`MAX_OUTPUT_HELD_RECTS`]. A pay-back is right
    /// at any time upstream has handled what the bookkeeping followed: the
    /// held pixels are the newest there are.
    pub(super) fn overgrown(&self) -> Vec<SurfaceId> {
        if self.output_held_rects() > MAX_OUTPUT_HELD_RECTS {
            return self.held_surfaces();
        }
        let mut surfaces: Vec<SurfaceId> = self
            .held
            .held()
            .filter(|(_, held)| held.rects().len() > MAX_HELD_RECTS)
            .map(|(surface, _)| surface)
            .collect();
        surfaces.sort_unstable();
        surfaces
    }

    /// The pictures not in the store yet, oldest first.
    fn unpushed(&self) -> impl Iterator<Item = &Accepted> {
        self.refused
            .iter()
            .chain(self.ready.iter().flat_map(|commit| &commit.accepted))
            .chain(&self.pending)
    }

    /// The tap wrote `rects` of surface `surface_id` into upstream's surface
    /// itself (the CPU mode of an H.264 update): a writer, as any forwarded
    /// update that paints them.
    ///
    /// More than [`MAX_UPDATE_RECTS`] rectangles cut nothing held (the
    /// caller paid the surface back first, [`Self::before_cpu_write`]), and
    /// lose the orphans within their bounds rather than cut them one by one.
    pub(super) fn written(&mut self, surface_id: u16, rects: &[ExclusiveRectangle]) {
        let update = |rect: &ExclusiveRectangle| {
            GfxPdu::WireToSurface1(WireToSurface1Pdu {
                surface_id,
                codec_id: Codec1Type::Uncompressed,
                pixel_format: PixelFormat::XRgb,
                destination_rectangle: rect.clone(),
                bitmap_data: Vec::new(),
            })
        };
        if rects.len() <= MAX_UPDATE_RECTS {
            for rect in rects {
                self.after_forward(&update(rect));
            }
            return;
        }
        if let Some(area) = self.written_area(SurfaceId(surface_id), rects) {
            self.lose_orphans(area);
        }
        for rect in rects {
            self.held.apply(&update(rect));
        }
    }

    /// The output pixels within the bounds of `rects` of `surface`: placed
    /// at its origin, or its whole scaled area; `None` off the output.
    fn written_area(&self, surface: SurfaceId, rects: &[ExclusiveRectangle]) -> Option<OutputRect> {
        let Some(origin) = self.held.origin(surface) else {
            return self.held.output_area(surface);
        };
        let bounds = rects
            .iter()
            .fold(None, |bounds: Option<ExclusiveRectangle>, rect| {
                Some(match bounds {
                    None => rect.clone(),
                    Some(bounds) => ExclusiveRectangle {
                        left: bounds.left.min(rect.left),
                        top: bounds.top.min(rect.top),
                        right: bounds.right.max(rect.right),
                        bottom: bounds.bottom.max(rect.bottom),
                    },
                })
            })?;
        let bounds = SurfaceRect::new(bounds.left, bounds.top, bounds.right, bounds.bottom)?;
        placed_rect(origin, bounds)
    }

    /// Whether what forwarding `pdu` needs can depend on commands of the
    /// message not followed yet: a mapping while pixels are held may show a
    /// surface created earlier in the message over them, whose size the
    /// bookkeeping learns only once the creation is followed.
    pub(super) fn needs_the_run_followed(&self, pdu: &GfxPdu) -> bool {
        matches!(
            pdu,
            GfxPdu::MapSurfaceToOutput(_)
                | GfxPdu::MapSurfaceToScaledOutput(_)
                | GfxPdu::MapSurfaceToWindow(_)
                | GfxPdu::MapSurfaceToScaledWindow(_)
        ) && self.held.held().next().is_some()
    }

    /// What forwarding `pdu` needs: the surfaces whose held pixels it reads
    /// (or whose output area a mapping takes over) are paid back first, and
    /// so is a surface whose held pixels a write would cut too finely (more
    /// than [`MAX_UPDATE_RECTS`] rectangles, or a region past
    /// [`MAX_HELD_RECTS`] after the cut, [`cuts_past_cap`]); a write to held
    /// pixels is watched for a drop.
    pub(super) fn care(&self, pdu: &GfxPdu) -> Care {
        if self.held.held().next().is_none() {
            return Care::default();
        }
        let effect = self.held.effect(pdu);
        let mut pay_back = self.held.pay_back_first(&effect);
        pay_back.extend(self.held.covered_by_mapping(pdu));
        let (mut watch, mut cuts) = (None, None);
        if let Effect::Writes(write) | Effect::Copies { write, .. } = &effect
            && let Some(held) = self
                .held
                .region(write.surface)
                .filter(|held| !held.is_empty())
        {
            if write.rects.len() > MAX_UPDATE_RECTS {
                // Paid back first, the region is empty: the write cuts
                // nothing, whatever its count.
                pay_back.push(write.surface);
            } else if write.rects.iter().any(|&rect| held.intersects(rect)) {
                if cuts_past_cap(held, &write.rects) {
                    // Its cuts would fragment the region past the cap: paid
                    // back first, so that it cuts nothing (task 3.8).
                    pay_back.push(write.surface);
                } else {
                    // Goes alone: its cuts are held to the caps after it.
                    cuts = Some(write.surface);
                    // Only a decoded update can fail and be dropped by
                    // upstream.
                    if let GfxPdu::WireToSurface1(_) = pdu {
                        watch = Some(write.surface);
                    }
                }
            }
        }
        pay_back.sort_unstable();
        pay_back.dedup();
        Care {
            pay_back,
            watch,
            cuts,
        }
    }

    /// Updates the state after upstream handled `pdu` (not called while
    /// upstream ignores commands in a protocol reset): orphans of a surface
    /// that goes or moves, orphans an update covers, the held regions, and
    /// at a frame's end the commit for the store.
    pub(super) fn after_forward(&mut self, pdu: &GfxPdu) {
        match pdu {
            GfxPdu::DeleteSurface(delete) => self.surface_gone(SurfaceId(delete.surface_id)),
            GfxPdu::CreateSurface(create) if create.width != 0 && create.height != 0 => {
                self.surface_gone(SurfaceId(create.surface_id));
            }
            GfxPdu::ResetGraphics(_) => {
                // Upstream clears the image and drops the frames it has not
                // handed over: nothing older is shown again.
                self.orphans = OutputRegion::default();
                self.reported = OutputRegion::default();
                self.committed.clear();
                self.pending.clear();
                self.left_pixels.clear();
                // Upstream's 4:4:4 pictures went with the reset; so do the
                // GPU's, in the section that writes the reset.
                self.end_every_avc444();
                self.seeded.clear();
                self.ready = Some(Commit {
                    accepted: std::mem::take(&mut self.pending),
                    held: OutputRegion::default(),
                });
            }
            // A mapping upstream takes; one it refuses leaves the surface
            // where it is.
            _ => {
                if let Some(surface) = self.held.moved(pdu) {
                    // Where it is mapped now upstream shows it anew.
                    let shown = self.held.mapped_area(pdu).map(|(_, area)| area);
                    self.orphan_except(surface, shown);
                }
            }
        }
        self.release_orphans(pdu);
        self.held.apply(pdu);
        if let GfxPdu::EndFrame(_) = pdu {
            self.commit();
        }
    }

    /// A surface is deleted or created anew: its pictures of the frame in
    /// progress are never shown (upstream drops its pending output with it),
    /// and its committed held pixels stay in the image as orphans.
    fn surface_gone(&mut self, surface: SurfaceId) {
        // Its AVC444 updates go too: its 4:4:4 picture ends with it, and
        // the end that follows them stays.
        self.pending
            .retain(|accepted| accepted.surface != Some(surface));
        self.orphan(surface);
    }

    /// The pixels `surface` held at the latest frame end stay in upstream's
    /// image where they are, whatever happens to the surface: they become
    /// orphans.
    fn orphan(&mut self, surface: SurfaceId) {
        self.orphan_except(surface, None);
    }

    /// [`Self::orphan`], for a command that shows the surface anew over
    /// `shown` of the output. After the tap left the GPU nothing pays the
    /// other orphans into upstream's image any more (they were paid into
    /// the surface, which upstream drops or moves before its next frame
    /// end): they are reported at once (task 3.8).
    fn orphan_except(&mut self, surface: SurfaceId, shown: Option<OutputRect>) {
        let Some(index) = self.committed.iter().position(|(s, _, _)| *s == surface) else {
            return;
        };
        let (_, origin, region) = self.committed.swap_remove(index);
        if let Some(frame) = self.frame() {
            let placed = OutputRegion::placed(frame, origin, &region);
            let mut lost = OutputRegion::default();
            if let Mode::Left(_) = self.mode {
                lost = placed.clone();
                if let Some(shown) = shown {
                    lost.subtract(shown);
                }
                if !lost.is_empty() {
                    self.report(Unpaid::Output {
                        rects: lost.rects().collect(),
                    });
                }
            }
            self.join_orphans(placed, lost);
        }
        self.cap_orphans();
    }

    /// Joins `placed` to the orphans and `told`, the part of it reported
    /// just now, to the record of those reported. Where either join would
    /// fragment its region past [`MAX_HELD_RECTS`], every orphan is given
    /// up, `placed` with them, as after a join past the cap (task 3.8
    /// review): the joins stop there, so they cost at most one step per
    /// rectangle joined over about four times the cap, whatever the pattern.
    fn join_orphans(&mut self, placed: OutputRegion, told: OutputRegion) {
        let orphans = self.orphans.joined_within(&placed, MAX_HELD_RECTS);
        let reported = orphans
            .as_ref()
            .and_then(|_| self.reported.joined_within(&told, MAX_HELD_RECTS));
        if let (Some(orphans), Some(reported)) = (orphans, reported) {
            self.orphans = orphans;
            self.reported = reported;
            return;
        }
        // `told` lies within `placed`, one surface's held pixels (within the
        // cap) less one rectangle: bounded cuts of a bounded region.
        let mut unreported = placed;
        for rect in told.rects() {
            unreported.subtract(rect);
        }
        self.give_up_orphans(&unreported);
    }

    /// Orphans beyond [`MAX_HELD_RECTS`] rectangles, or a record of those
    /// reported beyond it, are given up ([`Self::give_up_orphans`]). Called
    /// after every change of either, it keeps both within the cap between
    /// commands, so that each cut of them costs little (task 3.8 review).
    fn cap_orphans(&mut self) {
        if self.orphans.rects().count() <= MAX_HELD_RECTS
            && self.reported.rects().count() <= MAX_HELD_RECTS
        {
            return;
        }
        self.give_up_orphans(&OutputRegion::default());
    }

    /// Every orphan is given up, and `joining`, pixels not reported that
    /// were to join them: the store shows upstream's image there from now
    /// on, and what was not reported yet is reported, in one report (whose
    /// rectangles may overlap where `joining` covers orphans).
    fn give_up_orphans(&mut self, joining: &OutputRegion) {
        let lost = self.unreported();
        self.orphans = OutputRegion::default();
        self.reported = OutputRegion::default();
        let rects: Vec<OutputRect> = lost.rects().chain(joining.rects()).collect();
        log::warn!(
            "Too many rectangles of H.264 pixels only the GPU picture had; {} given up",
            rects.len()
        );
        if !rects.is_empty() {
            self.report(Unpaid::Output { rects });
        }
    }

    /// The orphans not reported yet. Telling them apart cuts the orphans
    /// once per reported rectangle, and stops once either region, or the
    /// orphans left on the way, would pass [`ORPHAN_RECTS_TOLD_APART`]
    /// rectangles (task 3.8 review): at most that many cuts of at most four
    /// times as many rectangles each, whatever the pattern. Then every
    /// orphan counts as not reported: a pixel reported again only asks the
    /// host once more.
    fn unreported(&self) -> OutputRegion {
        if self.orphans.rects().count() > ORPHAN_RECTS_TOLD_APART
            || self.reported.rects().count() > ORPHAN_RECTS_TOLD_APART
        {
            return self.orphans.clone();
        }
        let mut lost = self.orphans.clone();
        for rect in self.reported.rects() {
            lost.subtract(rect);
            if lost.rects().count() > ORPHAN_RECTS_TOLD_APART {
                return self.orphans.clone();
            }
        }
        lost
    }

    /// Orphans `pdu` overwrites in upstream's image leave the held region:
    /// exactly where its area is known, wholly (and reported) where it may
    /// draw anywhere within an area.
    fn release_orphans(&mut self, pdu: &GfxPdu) {
        if self.orphans.is_empty() {
            return;
        }
        if let Some((_, area)) = self.held.mapped_area(pdu) {
            self.release(area);
            self.cap_orphans();
            return;
        }
        match self.held.effect(pdu) {
            Effect::Writes(write) | Effect::Copies { write, .. }
                if write.rects.len() > MAX_UPDATE_RECTS =>
            {
                // Lost within the write's bounds rather than cut one by one.
                if let Some(area) =
                    bounds(&write.rects).and_then(|bounds| match self.held.origin(write.surface) {
                        Some(origin) => placed_rect(origin, bounds),
                        None => self.held.output_area(write.surface),
                    })
                {
                    self.lose_orphans(area);
                }
            }
            Effect::Writes(write) | Effect::Copies { write, .. } => {
                match self.held.origin(write.surface) {
                    Some(origin) => {
                        let placed: Vec<OutputRect> = write
                            .rects
                            .iter()
                            .filter_map(|&rect| placed_rect(origin, rect))
                            .collect();
                        if self.orphans.cuts_past(&placed, MAX_HELD_RECTS)
                            || self.reported.cuts_past(&placed, MAX_HELD_RECTS)
                        {
                            // Cut one by one, the orphans or the record of
                            // those reported would fragment past the cap (256
                            // thin stripes cut by 64 thin lines make about
                            // 16,600 rectangles): given up within the
                            // write's bounds instead (task 3.8 review).
                            if let Some(area) = output_bounds(&placed) {
                                self.lose_orphans(area);
                            }
                        } else {
                            for rect in placed {
                                self.release(rect);
                            }
                        }
                    }
                    None => {
                        if let Some(area) = self.held.output_area(write.surface) {
                            self.lose_orphans(area);
                        }
                    }
                }
            }
            Effect::WritesWithin(read) => {
                if let Some(area) = self.area_of(read) {
                    self.lose_orphans(area);
                }
            }
            Effect::Unrecognized => {
                if let Some(frame) = self.frame() {
                    self.lose_orphans(frame);
                }
            }
            Effect::Nothing | Effect::Reads(_) | Effect::Empties(_) => {}
        }
        self.cap_orphans();
    }

    /// The orphans within `area` show upstream's image again.
    fn release(&mut self, area: OutputRect) {
        self.orphans.subtract(area);
        self.reported.subtract(area);
    }

    /// The output pixels `read` may change.
    fn area_of(&self, read: Read) -> Option<OutputRect> {
        match (read.area, self.held.origin(read.surface)) {
            (Area::Rect(rect), Some(origin)) => placed_rect(origin, rect),
            (Area::Whole, _) | (Area::Rect(_), None) => self.held.output_area(read.surface),
        }
    }

    /// Orphans within `area` are overwritten in an unknown part of it: they
    /// leave the held region and are reported.
    fn lose_orphans(&mut self, area: OutputRect) {
        if !self.orphans.intersects(area) {
            return;
        }
        let rects: Vec<OutputRect> = self
            .orphans
            .rects()
            .filter_map(|rect| intersection(rect, area))
            .collect();
        self.release(area);
        log::warn!(
            "An update of unknown extent covers H.264 pixels only the GPU picture had: {} \
             rectangle(s) may show older pixels",
            rects.len()
        );
        self.report(Unpaid::Output { rects });
    }

    /// A graphics frame ended: its pictures join those the session has not
    /// taken, with the held region of the output as of now. Upstream's
    /// compositor put what the tap paid back into its image.
    fn commit(&mut self) {
        self.left_pixels.clear();
        self.committed = self
            .held
            .placed()
            .map(|(surface, origin, region)| (surface, origin, region.clone()))
            .collect();
        let mut held = match self.frame() {
            Some(frame) => OutputRegion::from_surfaces(
                frame,
                self.committed
                    .iter()
                    .map(|(_, origin, region)| (*origin, region)),
            ),
            None => OutputRegion::default(),
        };
        held.add(&self.orphans);
        let commit = self.ready.get_or_insert_with(Commit::default);
        commit.accepted.append(&mut self.pending);
        commit.held = held;
        self.follow_imports();
    }

    /// What a hardware decoder's pictures take once the layer could not
    /// import one (task 7.3); conversion on the GPU unless set.
    pub(super) fn after_import_failure(&mut self, fallback: ImportFallback) {
        self.after_import = fallback;
    }

    /// Reads whether the layer failed to import a surface of the session
    /// (task 7.2): the store keeps the first failure for its life. Called
    /// when the connection starts and at each graphics frame's end. Once it
    /// failed, the decoder is asked for planes before its next access unit
    /// ([`Self::wants_planes`]), which the GPU converts: the path in effect
    /// changes, with the reason, logged once. Where conversion on the GPU is
    /// not the next path (no copy as a platform's default, task 7.3), the
    /// tap leaves the GPU instead, before its next H.264 update
    /// ([`GpuExit::ImportFailed`]). Surfaces queued meanwhile are drawn from
    /// their downloads by the render thread (task 7.1).
    pub(super) fn follow_imports(&mut self) {
        if self.decoder_output != DecoderOutput::Surfaces {
            return;
        }
        let Some(error) = self
            .sink
            .store
            .upgrade()
            .and_then(|store| store.import_failure())
        else {
            return;
        };
        self.decoder_output = DecoderOutput::PlanesWanted;
        match self.after_import {
            ImportFallback::GpuConversion => {
                log::warn!(
                    "H.264 pictures: the layer could not import the hardware decoder's pictures \
                     ({error}); the decoder is asked for planes, converted on the GPU from now on"
                );
                self.sink
                    .policy
                    .note_picture_path(PictureChoice::import_failed(error));
            }
            // Leaving logs and shows the reason.
            ImportFallback::CpuConversion => self.ask_exit(GpuExit::ImportFailed(error)),
        }
    }

    /// Whether the tap asks the decoder for planes before it decodes again:
    /// the layer did not import its surfaces, or the tap left the GPU.
    pub(super) fn wants_planes(&self) -> bool {
        self.decoder_output == DecoderOutput::PlanesWanted
    }

    /// The decoder, asked for planes, hands over `output` from now on.
    pub(super) fn planes_answered(&mut self, output: PictureOutput) {
        self.decoder_output = match output {
            PictureOutput::Planes => DecoderOutput::Planes,
            PictureOutput::Surfaces => {
                log::warn!(
                    "H.264 pictures: the hardware decoder cannot hand over planes; its pictures \
                     are downloaded where planes are needed"
                );
                DecoderOutput::SurfacesOnly
            }
        };
    }

    /// The pictures and held region the session writes in the section that
    /// presents the frames completed since the last call; `None` when no
    /// frame completed (and no reset happened).
    pub(super) fn take_pictures(&mut self) -> Option<StorePictures> {
        let commit = self.ready.take()?;
        let (taken, ops) = commit
            .accepted
            .into_iter()
            .map(|accepted| (accepted.surface, accepted.op))
            .unzip();
        self.taken = taken;
        Some(StorePictures {
            ops,
            held: commit.held,
        })
    }

    /// The store refused the pictures the session took last, which the tap
    /// had asked room for: a broken contract. The pictures are kept for the
    /// pay-backs of leaving the GPU, which follows at once.
    pub(super) fn refused(&mut self, refused: QueueFull) {
        log::warn!("The frame store refused H.264 pictures: {refused}");
        let surfaces = std::mem::take(&mut self.taken);
        self.refused = surfaces
            .into_iter()
            .zip(refused.ops)
            .map(|(surface, op)| Accepted { surface, op })
            .collect();
        self.ask_exit(GpuExit::PicturesRefused);
    }

    fn ask_exit(&mut self, why: GpuExit) {
        if self.mode == Mode::Gpu && self.exit.is_none() {
            self.exit = Some(why);
        }
    }

    /// A reason to leave the GPU found since the last call.
    pub(super) fn take_exit(&mut self) -> Option<GpuExit> {
        self.exit.take()
    }

    /// Why the tap left the GPU; `None` while it is on it.
    pub(super) fn left_gpu_for(&self) -> Option<GpuExit> {
        match self.mode {
            Mode::Gpu => None,
            Mode::Left(why) => Some(why),
        }
    }

    /// Leaves the GPU for `why` (design `leave_gpu`): every held pixel is
    /// paid back into upstream's surfaces (into `channel_id`), and every
    /// later picture is converted on the CPU. The details give the reason.
    /// Leaving again changes nothing.
    ///
    /// The AVC444 surfaces' 4:4:4 pictures come back too (task 4.2), into
    /// `frames`, the tap's CPU mode's ([`Self::take_back_avc444`]), and the
    /// GPU's end.
    pub(super) fn leave(
        &mut self,
        upstream: &mut Upstream,
        frames: &mut avc444::Frames,
        channel_id: u32,
        why: GpuExit,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        if let Mode::Left(_) = self.mode {
            return Ok(());
        }
        self.mode = Mode::Left(why);
        self.exit = None;
        // Nothing takes surfaces any more: the CPU mode needs planes.
        if self.decoder_output == DecoderOutput::Surfaces {
            self.decoder_output = DecoderOutput::PlanesWanted;
        }
        self.held.leave_gpu();
        log::warn!(
            "H.264 pictures leave the GPU: {why}; they are converted on the CPU from now on"
        );
        self.sink
            .policy
            .note_picture_path(PictureChoice::left_gpu(why));
        let mut surfaces: Vec<SurfaceId> = self.held.held().map(|(surface, _)| surface).collect();
        surfaces.sort_unstable();
        let paid = surfaces
            .into_iter()
            .try_for_each(|surface| self.pay_back(upstream, channel_id, surface, replies));
        // The 4:4:4 pictures after the pay-backs, which may have read them
        // too; refused operations are still part of them.
        let on_gpu: Vec<SurfaceId> = self.avc444.keys().copied().collect();
        for surface in on_gpu {
            self.take_back_avc444(surface, frames, None);
        }
        // Refused AVC444 operations go to the store after all, before those
        // not pushed yet, which build on them: the GPU's 4:4:4 pictures stay
        // whole until they end. What they paint was paid back. (A refusal
        // comes right after a take, so no frame is ready meanwhile.)
        let refused = std::mem::take(&mut self.refused);
        let mut kept: Vec<Accepted> = refused
            .into_iter()
            .filter(|accepted| !matches!(accepted.op, PictureOp::Avc420(_)))
            .collect();
        if !kept.is_empty() {
            kept.append(&mut self.pending);
            self.pending = kept;
        }
        // What only the store has stays there; upstream's image never gets it.
        let lost = self.unreported();
        if !lost.is_empty() {
            // The record of those reported is within the orphans: now it is
            // all of them.
            self.reported = self.orphans.clone();
            self.report(Unpaid::Output {
                rects: lost.rects().collect(),
            });
        }
        paid
    }

    /// Pays back the held pixels of `surface`: each pixel's newest picture,
    /// converted on the CPU where that picture has not reached the store,
    /// read back from the store otherwise, written into upstream's surface
    /// as uncompressed updates. Its region empties, and its pictures of the
    /// frame in progress go: upstream now has their pixels and shows them at
    /// the frame's end. Pixels that cannot be read back stay older in
    /// upstream's surface; the store keeps showing them (as orphans), the
    /// tap leaves the GPU and reports them ([`Self::take_unpaid`]).
    pub(super) fn pay_back(
        &mut self,
        upstream: &mut Upstream,
        channel_id: u32,
        surface: SurfaceId,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        let Some(mut remaining) = self
            .held
            .region(surface)
            .filter(|held| !held.is_empty())
            .cloned()
        else {
            return Ok(());
        };
        // Newest first: each pixel takes the newest picture that covers it.
        // An AVC444 update's pixels come from the surface's 4:4:4 picture as
        // that update left it, which a replay gives (task 4.2).
        let mut conversions: Vec<(Arc<Picture>, Vec<SurfaceRect>)> = Vec::new();
        let mut avc444_parts: BTreeMap<usize, Vec<SurfaceRect>> = BTreeMap::new();
        let unpushed: Vec<&Accepted> = self.unpushed().collect();
        for (index, accepted) in unpushed.into_iter().enumerate().rev() {
            if accepted.surface != Some(surface) {
                continue;
            }
            let (painted, picture) = match &accepted.op {
                PictureOp::Avc420(op) => (op.rects.clone(), Some(&op.picture)),
                PictureOp::Avc444(op) => (avc444::op_painted(op), None),
                PictureOp::Avc444Dropped(_) => continue,
            };
            let mut parts = Vec::new();
            for &rect in &painted {
                parts.extend(
                    remaining
                        .rects()
                        .iter()
                        .filter_map(|&held| held.intersection(rect)),
                );
                remaining.subtract(rect);
            }
            match (parts.is_empty(), picture) {
                (true, _) => {}
                (false, Some(picture)) => conversions.push((Arc::clone(picture), parts)),
                (false, None) => {
                    avc444_parts.insert(index, parts);
                }
            }
        }
        if !avc444_parts.is_empty() {
            self.pay_back_avc444(upstream, channel_id, surface, &avc444_parts, replies)?;
        }
        for (picture, parts) in conversions {
            // Planes were checked when the picture was taken
            // (`check_planes`): not reachable for them, but never lost
            // unreported. A decoder's surface is downloaded here, which can
            // fail (task 7.2).
            let converted = cpu::copy_planes(&picture)
                .and_then(|planes| cpu::upstream_frame(Picture::Planes(planes)));
            let Ok(frame) = converted else {
                log::warn!(
                    "A held H.264 picture of surface {} did not convert",
                    surface.0
                );
                self.report(Unpaid::Unconverted {
                    surface,
                    rects: parts,
                });
                continue;
            };
            let rgba = frame.to_rgba();
            for part in parts {
                self.keep_if_left(surface, part, &rgba);
                let piece = Piece {
                    destination: wire_rect(part),
                    source: Source::SameAsDestination,
                };
                upstream.write(
                    channel_id,
                    surface.0,
                    &piece,
                    &rgba,
                    Codec1Type::Uncompressed,
                    replies,
                )?;
            }
        }
        if !remaining.is_empty() {
            self.read_back(upstream, channel_id, surface, remaining, replies)?;
        }
        upstream.flush(channel_id, Codec1Type::Uncompressed, replies)?;
        self.held.paid_back(surface);
        // Its AVC420 pictures of the frame in progress go; its AVC444
        // updates stay, since its 4:4:4 picture needs them (they paint what
        // was paid back).
        self.pending
            .retain(|accepted| !accepted.is_avc420_of(surface));
        if self.held.read_backs() > MAX_READ_BACKS {
            self.ask_exit(GpuExit::TooManyReadBacks);
        }
        Ok(())
    }

    /// Writes `parts` of `surface` that AVC444 updates not in the store yet
    /// painted last (keyed by their place among [`Self::unpushed`]) into
    /// upstream's surface: each part as the 4:4:4 picture was right after
    /// its update, replayed on the CPU ([`Self::replay_avc444`]). Parts that
    /// cannot be had are reported.
    fn pay_back_avc444(
        &mut self,
        upstream: &mut Upstream,
        channel_id: u32,
        surface: SurfaceId,
        parts: &BTreeMap<usize, Vec<SurfaceRect>>,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        let pieces = match self.replay_avc444(surface, parts) {
            Ok(replayed) => replayed.pieces,
            Err(failed) => {
                let rects = parts.values().flatten().copied().collect();
                self.report(failed.unpaid(surface, rects));
                return Ok(());
            }
        };
        for (part, rgba) in pieces {
            if let (Mode::Left(_), Some(rect)) = (
                self.mode,
                self.held
                    .origin(surface)
                    .and_then(|origin| placed_rect(origin, part)),
            ) {
                self.left_pixels.push(RectPixels {
                    rect,
                    rgba: rgba.clone(),
                });
            }
            let frame = DecodedFrame::new(rgba, u32::from(part.width()), u32::from(part.height()));
            let piece = Piece {
                destination: wire_rect(part),
                source: Source::PictureOrigin { first_row: 0 },
            };
            upstream.write(
                channel_id,
                surface.0,
                &piece,
                &frame,
                Codec1Type::Uncompressed,
                replies,
            )?;
        }
        Ok(())
    }

    /// Reads `region` of `surface` back from the store and writes it into
    /// upstream's surface.
    fn read_back(
        &mut self,
        upstream: &mut Upstream,
        channel_id: u32,
        surface: SurfaceId,
        mut region: Region,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        let origin = self.held.origin(surface);
        let asked = match (self.reach, self.sink.store.upgrade(), origin, self.frame()) {
            // Asking again would block as long, or fail the same way.
            (Reach::Stuck(failure), _, _, _) => Err((failure, None)),
            (Reach::Answers, None, _, _) => {
                Err((ReadBackFailure::NoRenderer, Some(GpuExit::FrameStoreGone)))
            }
            (Reach::Answers, Some(store), Some(origin), Some(frame)) => {
                let asked = OutputRegion::placed(frame, origin, &region);
                #[cfg(test)]
                {
                    self.asked += 1;
                }
                store
                    .read_back(&asked, READ_BACK_WAIT)
                    .map(|answer| (answer, origin))
                    .map_err(|error| {
                        log::warn!(
                            "Held H.264 pixels of surface {} were not read back: {error}",
                            surface.0
                        );
                        let failure = ReadBackFailure::from(&error);
                        (failure, Some(GpuExit::ReadBack(failure)))
                    })
            }
            // Not reachable: pixels are held only on surfaces mapped
            // unscaled to an output of known size.
            (Reach::Answers, Some(_), _, _) => Err((ReadBackFailure::NoPicture, None)),
        };
        match asked {
            Ok((answer, origin)) => {
                if !answer.is_empty() {
                    self.sink.policy.note_read_back();
                }
                for pixels in answer {
                    let Some(rect) = surface_rect(pixels.rect, origin) else {
                        continue;
                    };
                    if let Mode::Left(_) = self.mode {
                        self.left_pixels.push(pixels.clone());
                    }
                    let rgba = DecodedFrame::new(
                        pixels.rgba,
                        u32::from(rect.width()),
                        u32::from(rect.height()),
                    );
                    let piece = Piece {
                        destination: wire_rect(rect),
                        source: Source::PictureOrigin { first_row: 0 },
                    };
                    upstream.write(
                        channel_id,
                        surface.0,
                        &piece,
                        &rgba,
                        Codec1Type::Uncompressed,
                        replies,
                    )?;
                    region.subtract(rect);
                }
                if !region.is_empty() {
                    // Not reachable: the store's frame is the output.
                    self.unpaid_held(surface, origin, &region, ReadBackFailure::NoPicture);
                }
            }
            Err((failure, exit)) => {
                if let ReadBackFailure::TimedOut | ReadBackFailure::Gpu = failure {
                    self.reach = Reach::Stuck(failure);
                }
                if let Some(origin) = origin {
                    self.unpaid_held(surface, origin, &region, failure);
                } else {
                    self.report(Unpaid::Surface {
                        surface,
                        rects: region.rects().to_vec(),
                        why: failure,
                    });
                }
                if let Some(exit) = exit {
                    self.ask_exit(exit);
                }
            }
        }
        Ok(())
    }

    /// `region` of `surface` at `origin` was not paid back: reported, and
    /// kept held in the store, which still shows it.
    fn unpaid_held(
        &mut self,
        surface: SurfaceId,
        origin: OutputPoint,
        region: &Region,
        why: ReadBackFailure,
    ) {
        if let Some(frame) = self.frame() {
            let placed = OutputRegion::placed(frame, origin, region);
            self.join_orphans(placed.clone(), placed);
        }
        self.report(Unpaid::Surface {
            surface,
            rects: region.rects().to_vec(),
            why,
        });
        self.cap_orphans();
    }

    /// After the tap left the GPU, keeps `part` of `surface`'s picture
    /// `rgba`, which a pay-back writes into upstream's surface, placed on
    /// the output, for a switch to the canvas ([`Self::take_left_pixels`]).
    fn keep_if_left(&mut self, surface: SurfaceId, part: SurfaceRect, rgba: &DecodedFrame) {
        let Mode::Left(_) = self.mode else {
            return;
        };
        let placed = self
            .held
            .origin(surface)
            .and_then(|origin| placed_rect(origin, part));
        // Not reachable otherwise: held pixels lie on surfaces mapped
        // unscaled to the output, within their pictures.
        if let (Some(rect), Some(pixels)) = (placed, rect_pixels(rgba, part)) {
            self.left_pixels.push(RectPixels { rect, rgba: pixels });
        }
    }

    /// Keeps `unpaid` for the session: at most [`MAX_UNPAID`] reports, each
    /// with at most [`MAX_UNPAID_RECTS`] rectangles (more are kept as the
    /// rectangle around them); later reports are counted.
    fn report(&mut self, unpaid: Unpaid) {
        if self.unpaid.len() >= MAX_UNPAID {
            self.further = self.further.saturating_add(1);
            return;
        }
        self.unpaid.push(match unpaid {
            Unpaid::Surface {
                surface,
                rects,
                why,
            } => Unpaid::Surface {
                surface,
                rects: capped(rects, bounds),
                why,
            },
            Unpaid::Output { rects } => Unpaid::Output {
                rects: capped(rects, output_bounds),
            },
            Unpaid::Unconverted { surface, rects } => Unpaid::Unconverted {
                surface,
                rects: capped(rects, bounds),
            },
        });
    }

    /// The pixels not paid back since the last call: the session asks the
    /// host to send them again (task 3.8).
    pub(super) fn take_unpaid(&mut self) -> Vec<Unpaid> {
        let further = std::mem::take(&mut self.further);
        if further > 0 {
            // At debug level: a hostile host can cause it on every message.
            log::debug!(
                "{further} more report(s) of H.264 pixels not paid back were only counted \
                 (at most {MAX_UNPAID} are kept)"
            );
        }
        std::mem::take(&mut self.unpaid)
    }

    /// What the pay-backs of leaving the GPU wrote into upstream's
    /// surfaces, placed on the output, which upstream's image does not have
    /// yet: it gets them at the next frame's end.
    pub(super) fn take_left_pixels(&mut self) -> Vec<RectPixels> {
        std::mem::take(&mut self.left_pixels)
    }

    /// Pixels of [`Self::take_left_pixels`] that the paint at a switch to
    /// the canvas could not put into the session's image (task 3.8 review):
    /// the image lacks them until a frame's end, which may not come for a
    /// while, so they are reported, and the session asks the host to draw
    /// the picture again.
    pub(super) fn not_painted(&mut self, rects: Vec<OutputRect>) {
        if rects.is_empty() {
            return;
        }
        log::warn!(
            "{} rectangle(s) of H.264 pixels paid back did not reach the session's image at \
             the switch to the canvas",
            rects.len()
        );
        self.report(Unpaid::Output { rects });
    }

    /// Whether the session's frame store is gone.
    pub(super) fn store_gone(&self) -> bool {
        self.sink.store.strong_count() == 0
    }

    /// The held regions, for tests.
    #[cfg(test)]
    pub(super) fn held(&self) -> &HeldRegions {
        &self.held
    }

    /// The orphans, for tests.
    #[cfg(test)]
    pub(super) fn orphans(&self) -> &OutputRegion {
        &self.orphans
    }

    /// The read-backs asked of the store so far, for tests.
    #[cfg(test)]
    pub(super) fn read_backs_asked(&self) -> u32 {
        self.asked
    }
}

/// Whether upstream's `Yuv444Frame` takes `picture` as an AVC444 view as the
/// GPU takes it (task 4.2): planes `upstream_frame` takes, or a hardware
/// decoder's surface of a size upstream takes. Upstream combines and
/// converts AVC444 with MS-RDPEGFX's own transform whatever the decoder's
/// matrix, and so does the GPU, so the matrix is not read.
fn view_converts_as_upstream(picture: &Picture) -> bool {
    match picture {
        Picture::Planes(planes) => cpu::check_planes(planes).is_ok(),
        Picture::Surface(surface) => {
            let size = surface.visible_size();
            let fits = |side: u32| u16::try_from(side).is_ok();
            fits(size.width) && fits(size.height)
        }
    }
}

/// The bytes a `surface` sized surface's 4:4:4 picture takes on the GPU: its
/// texels, padded to whole macroblocks, and at least [`MIN_AVC444_CHARGE`].
fn avc444_charge(surface: (u16, u16)) -> usize {
    let padded = |side: u16| usize::from(side).next_multiple_of(MACROBLOCK as usize);
    (padded(surface.0) * padded(surface.1) * AVC444_TEXEL_BYTES).max(MIN_AVC444_CHARGE)
}

/// Whether the GPU converts `picture` exactly as upstream's CPU conversion:
/// planes `upstream_frame` takes, with upstream's matrix (the GPU converts
/// with the frame's own; upstream always with MS-RDPEGFX's BT.709). A
/// hardware decoder's surface (task 7.2) is held to what it announces, its
/// matrix and a size upstream takes; its planes are checked by the download
/// that converts it on the CPU (`checked_download`), and a download that
/// fails there is reported rather than drawn.
fn converts_as_upstream(picture: &Picture) -> bool {
    match picture {
        Picture::Planes(planes) => {
            cpu::check_planes(planes).is_ok() && planes.matrix == YuvMatrix::Bt709FullRdpegfx
        }
        Picture::Surface(surface) => {
            let size = surface.visible_size();
            let fits = |side: u32| u16::try_from(side).is_ok();
            surface.matrix() == YuvMatrix::Bt709FullRdpegfx && fits(size.width) && fits(size.height)
        }
    }
}

/// The rectangles of a picture operation for `pieces` on a surface of
/// `surface` size, in surface coordinates, which are the picture's: region
/// rectangles as upstream clipped them, or a whole update without region
/// rectangles whose destination starts at the surface's corner, clipped to
/// the surface. `None` for a picture whose origin is not the surface's.
fn operation_rects(pieces: &[Piece], surface: (u16, u16)) -> Option<Vec<SurfaceRect>> {
    let mut rects = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let destination = &piece.destination;
        match piece.source {
            Source::SameAsDestination => {}
            Source::PictureOrigin { first_row: 0 }
                if destination.left == 0 && destination.top == 0 => {}
            Source::PictureOrigin { .. } => return None,
        }
        let clipped = SurfaceRect::new(
            destination.left,
            destination.top,
            destination.right.min(surface.0),
            destination.bottom.min(surface.1),
        )
        .filter(|rect| !rect.is_empty());
        rects.extend(clipped);
    }
    Some(rects)
}

/// The pixels of `rect` of the RGBA picture `rgba`, tight rows; `None` when
/// `rect` reaches beyond it.
fn rect_pixels(rgba: &DecodedFrame, rect: SurfaceRect) -> Option<Vec<u8>> {
    if u32::from(rect.right()) > rgba.width() || u32::from(rect.bottom()) > rgba.height() {
        return None;
    }
    let stride = usize::try_from(rgba.width()).ok()?.checked_mul(4)?;
    let row = usize::from(rect.width()) * 4;
    let mut pixels = Vec::with_capacity(row * usize::from(rect.height()));
    for y in rect.top()..rect.bottom() {
        let start = usize::from(y)
            .checked_mul(stride)?
            .checked_add(usize::from(rect.left()) * 4)?;
        pixels.extend_from_slice(rgba.data().get(start..start.checked_add(row)?)?);
    }
    Some(pixels)
}

/// `rect` as the wire's rectangle.
fn wire_rect(rect: SurfaceRect) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left: rect.left(),
        top: rect.top(),
        right: rect.right(),
        bottom: rect.bottom(),
    }
}

/// The surface rectangle of output rectangle `rect` of a surface at
/// `origin`; `None` when it does not lie on such a surface.
fn surface_rect(rect: OutputRect, origin: OutputPoint) -> Option<SurfaceRect> {
    let edge = |value: u32, base: u32| u16::try_from(value.checked_sub(base)?).ok();
    SurfaceRect::new(
        edge(rect.left(), origin.x)?,
        edge(rect.top(), origin.y)?,
        edge(rect.right(), origin.x)?,
        edge(rect.bottom(), origin.y)?,
    )
}

/// Whether cutting `rects` out of `held` would leave more than
/// [`MAX_HELD_RECTS`] rectangles (task 3.8, from the 3.7 review). A writer
/// of a few rectangles can fragment a region far past the cap before the cap
/// is checked (256 thin stripes cut by 64 thin lines make about 16,600), and
/// every later operation on the region costs in proportion. A copy is cut,
/// and the check stops once it passes: one cut at most quadruples a region
/// of at most `MAX_HELD_RECTS`, so it costs at most `rects` cuts of about a
/// thousand rectangles, whatever the pattern.
fn cuts_past_cap(held: &Region, rects: &[SurfaceRect]) -> bool {
    let mut left = held.clone();
    rects.iter().any(|&rect| {
        left.subtract(rect);
        left.rects().len() > MAX_HELD_RECTS
    })
}

/// `rects`, or the rectangle around them (`around`) when they are more than
/// [`MAX_UNPAID_RECTS`].
fn capped<R>(rects: Vec<R>, around: fn(&[R]) -> Option<R>) -> Vec<R> {
    if rects.len() <= MAX_UNPAID_RECTS {
        return rects;
    }
    around(&rects).into_iter().collect()
}

/// The smallest output rectangle around `rects`; `None` for none.
fn output_bounds(rects: &[OutputRect]) -> Option<OutputRect> {
    let (first, rest) = rects.split_first()?;
    rest.iter().try_fold(*first, |bounds, rect| {
        OutputRect::new(
            bounds.left().min(rect.left()),
            bounds.top().min(rect.top()),
            bounds.right().max(rect.right()),
            bounds.bottom().max(rect.bottom()),
        )
    })
}

/// The smallest rectangle around `rects`; `None` for none.
fn bounds(rects: &[SurfaceRect]) -> Option<SurfaceRect> {
    let (first, rest) = rects.split_first()?;
    rest.iter().try_fold(*first, |bounds, rect| {
        SurfaceRect::new(
            bounds.left().min(rect.left()),
            bounds.top().min(rect.top()),
            bounds.right().max(rect.right()),
            bounds.bottom().max(rect.bottom()),
        )
    })
}

/// The pixels both output rectangles cover.
fn intersection(a: OutputRect, b: OutputRect) -> Option<OutputRect> {
    meets(a, b)
        .then(|| {
            OutputRect::new(
                a.left().max(b.left()),
                a.top().max(b.top()),
                a.right().min(b.right()),
                a.bottom().min(b.bottom()),
            )
        })
        .flatten()
}

#[cfg(test)]
mod tests;

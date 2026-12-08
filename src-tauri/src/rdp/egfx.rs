//! Task 9.2 (Req 4.1, 4.2, 9.2, 9.4): EGFX adapter.
//!
//! Registers the upstream [`GraphicsPipelineClient`] on the DRDYNVC dynamic
//! virtual channel so a real server's EGFX channel creation resolves to a
//! registered processor (the task 9.1 review checkpoint: 9.1 advertises
//! `support_dyn_vc_gfx_protocol` but nothing was listening on the DVC). The
//! pipeline gets an H.264 decoder only when the connection's choice in force
//! is H.264 (spec rdp-terminal-graphics task 8,
//! `rdp::h264::connection::graphics_in_force`); otherwise `None`.
//!
//! Pixel adaptation deliberately does NOT happen in a hand-rolled drain: the
//! pinned `ironrdp-session` 0.13 `ActiveStage::process` itself drains the
//! EGFX compositor after each X224 PDU (`composite_graphics_pipeline`),
//! composites decoded frames into the session `DecodedImage` (resizing it on
//! `ResetGraphics`) and emits `ActiveStageOutput::GraphicsUpdate` regions.
//! The session loop routes those regions into the SAME SharedFrame + kind-2
//! packet paths as fast-path bitmaps (Req 4.1/4.2: one compositing truth, GPU
//! surface and webview canvas both fed from SharedFrame). Frame
//! acknowledgement is likewise upstream's: `GraphicsPipelineClient` emits the
//! `FrameAcknowledge` PDU automatically after each `EndFrame`, which the
//! DRDYNVC SVC routing returns to the server as a response frame.
//!
//! The exception (spec rdp-h264-zero-copy, task 2.3): when the H.264 picture
//! path is not conversion on the CPU, the tap serves the graphics channel in
//! front of the upstream client ([`GraphicsProcessor::Tap`]). `ActiveStage`
//! finds its pipeline by type and then leaves it alone, so the session drains
//! it with upstream's public `composite_graphics_pipeline`, as upstream
//! documents for that placement ([`GraphicsDrain`]). The tap owns the
//! connection's decoder for AVC420 and AVC444 from a decoder with planes
//! (tasks 2.4, 2.5); otherwise the upstream client keeps it
//! ([`GraphicsChannel`]).
//!
//! Design note (shape resolution, not a fork): design.md's illustrative
//! `attach(active_stage, handler)` resolves to a CONNECTOR-time attachment â€”
//! the DRDYNVC static channel must be attached to the `ClientConnector`
//! before finalize so the client joins it at MCS and the server-assigned
//! channel id is bound; the stage then receives it through
//! `ConnectionResult::static_channels` (`ActiveStageBuilder`), which is the
//! #1435/#1377 shape the 4.1 probe recorded.

use std::sync::{Arc, Weak};

use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::client::{
    BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler, Surface,
};
use ironrdp_egfx::decode::H264Decoder;
use ironrdp_egfx::pdu::{CapabilitySet, GfxPdu};
use ironrdp_pdu::Action;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageOutput, SessionResult};

use crate::rdp::codec_policy::{AvcVariant, CodecErrorPolicy, CodecPolicy};
use crate::rdp::h264::connection::{DecoderInForce, ReadyDecoder};
use crate::rdp::h264::hardware::DecoderFailed;
use crate::rdp::h264::picture::{
    FrameStore, GpuExit, H264Codec, PictureChoice, PictureDecoder, PictureOutput, PlanesDecoder,
    RgbaOnly,
};
use crate::renderer::picture::PicturePath;
use crate::renderer::region::OutputRegion;
use crate::renderer::shared_frame::{QueueFull, SharedFrame};

#[cfg(test)]
mod differential;
mod held;
mod tap;

#[cfg(test)]
pub(crate) use tap::Avc444Views;
#[cfg(test)]
pub(crate) use tap::MAX_PICTURE_RECTS;
use tap::{DecoderKind, GfxTap, PictureSink, UpdateCodec};
pub use tap::{StorePictures, Unpaid};

/// Per-session EGFX handler (design "EGFX Session Handler": one instance per
/// SessionActor, created at connection time).
///
/// The handler owns the codec POLICY surface only: the advertised capability
/// sets are [`crate::rdp::codec_policy::CodecPolicy::egfx_caps`] of the
/// connection's choice in force (carried by the shared [`CodecErrorPolicy`]),
/// and the terminal codec/decode error policy (task
/// 9.3) is reported through the shared [`CodecErrorPolicy`] â€” the handler is
/// the upstream-observable side (unsupported-codec arrivals and codec-tagged
/// decoded deliveries), the session loop the counter-sampling side. Decoded
/// pixels bypass the handler for compositing â€” they surface through the
/// upstream compositor drain inside `ActiveStage::process` â€” so this type
/// intentionally carries no framebuffer state.
///
/// It does not construct or reference an H.264 decoder; the connection's
/// decoder goes to `GraphicsPipelineClient::new` (task 8), or to the tap.
pub struct DriftGfxHandler {
    policy: Arc<CodecErrorPolicy>,
    /// The codec of each bitmap: upstream's tag, or, behind the tap, the
    /// codec of the pictures the tap writes as uncompressed updates.
    codec: UpdateCodec,
}

impl DriftGfxHandler {
    /// One handler per session, reporting to the session's shared
    /// [`CodecErrorPolicy`] (task 9.3).
    pub fn new(policy: Arc<CodecErrorPolicy>) -> Self {
        Self {
            policy,
            codec: UpdateCodec::default(),
        }
    }

    /// The handler of the upstream client behind the tap, which reports the
    /// codec of the pictures the tap writes as the tap names it in `codec`
    /// (spec rdp-h264-zero-copy, requirement 6.2).
    fn behind_tap(policy: Arc<CodecErrorPolicy>, codec: UpdateCodec) -> Self {
        Self { policy, codec }
    }
}

impl GraphicsPipelineHandler for DriftGfxHandler {
    fn on_close(&mut self) {
        self.policy.close_graphics();
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        self.policy.note_output_reset(width, height);
    }

    fn on_surface_created(&mut self, surface: &Surface) {
        self.policy
            .create_surface(surface.id, (surface.width, surface.height));
    }

    fn on_surface_deleted(&mut self, id: u16) {
        self.policy.delete_surface(id);
    }

    fn on_surface_mapped(&mut self, id: u16, x: u32, y: u32) {
        self.policy.map_surface(id, Some((x, y)));
    }

    fn on_map_surface_to_scaled_output(
        &mut self,
        pdu: &ironrdp_egfx::pdu::MapSurfaceToScaledOutputPdu,
    ) {
        let origin = (pdu.target_width != 0 && pdu.target_height != 0)
            .then_some((pdu.output_origin_x, pdu.output_origin_y));
        self.policy.map_surface(pdu.surface_id, origin);
    }

    fn on_map_surface_to_window(&mut self, pdu: &ironrdp_egfx::pdu::MapSurfaceToWindowPdu) {
        self.policy.map_surface(pdu.surface_id, None);
    }

    fn on_map_surface_to_scaled_window(
        &mut self,
        pdu: &ironrdp_egfx::pdu::MapSurfaceToScaledWindowPdu,
    ) {
        self.policy.map_surface(pdu.surface_id, None);
    }

    fn on_solid_fill(&mut self, pdu: &ironrdp_egfx::pdu::SolidFillPdu) {
        self.policy
            .note_surface_draw(pdu.surface_id, &pdu.rectangles);
    }

    fn on_surface_to_surface(&mut self, pdu: &ironrdp_egfx::pdu::SurfaceToSurfacePdu) {
        self.policy.note_surface_copy(pdu);
    }

    fn on_cache_to_surface(&mut self, pdu: &ironrdp_egfx::pdu::CacheToSurfacePdu) {
        self.policy.note_cached_copy(pdu);
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        self.policy.note_frame_complete();
    }

    fn on_capabilities_confirmed(&mut self, _caps: &CapabilitySet) {
        self.policy.note_graphics_channel("egfx");
    }

    fn on_wire_to_surface2(&mut self, _pdu: &ironrdp_egfx::pdu::WireToSurface2Pdu) {
        self.policy.note_progressive_wire();
    }

    /// Capability sets advertised in RDPGFX_CAPS_ADVANCE: the sets of the
    /// connection's choice in force, from the same CodecPolicy the error
    /// policy judges arrivals by (spec rdp-terminal-graphics requirement
    /// 3.1). Upstream additionally drops the sets that promise H.264 when no
    /// ready decoder is configured (`GraphicsPipelineClient::start`).
    fn capabilities(&self) -> Vec<CapabilitySet> {
        self.policy.codecs().egfx_caps()
    }

    /// Codec-tagged decoded delivery: the policy's decode-success signal
    /// for supported codecs, a terminal unsupported-codec error otherwise
    /// (task 9.3, Req 9.6/9.7).
    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        self.policy.note_bitmap_delivered(self.codec.of(update));
        if !update.data.is_empty() {
            self.policy.note_surface_draw(
                update.surface_id,
                std::slice::from_ref(&update.destination_rectangle),
            );
        }
    }

    /// Unsupported-codec arrival hook (dependency spike, research.md "Req
    /// 9.7 hook surfaces"): AVC444/AVC444v2 `WireToSurface1` PDUs arrive
    /// here WITHOUT being decoded whenever no H.264 decoder is configured
    /// (ironrdp-egfx 0.5.0 client.rs L1098â€“1107) â€” the exact pre-decode
    /// observation Req 9.6 requires. Everything else the pipeline cannot
    /// handle also passes through; the policy classifies which arrivals
    /// are codec-policy violations.
    fn on_unhandled_pdu(&mut self, pdu: &GfxPdu) {
        self.policy.note_unhandled_pdu(pdu);
    }
}

/// The graphics pipeline of one connection: the handler reports into
/// `policy`, and `decoder` is the connection's H.264 decoder, present only
/// when the choice in force advertises H.264 (task 8).
fn graphics_pipeline(
    policy: &Arc<CodecErrorPolicy>,
    decoder: Option<Box<dyn H264Decoder>>,
) -> GraphicsPipelineClient {
    debug_assert!(
        decoder.is_none() || policy.codecs().advertises_avc(AvcVariant::Avc420),
        "a decoder goes only to a connection that offers H.264"
    );
    GraphicsPipelineClient::new(Box::new(DriftGfxHandler::new(Arc::clone(policy))), decoder)
}

/// The processor that serves a connection's graphics channel (spec
/// rdp-h264-zero-copy, design "GfxTap").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsProcessor {
    /// The upstream client, which `ActiveStage` drains itself: today's path.
    Upstream,
    /// The tap in front of the upstream client; the session drains the
    /// pipeline ([`GraphicsDrain`]).
    Tap,
}

impl GraphicsProcessor {
    /// The tap serves the channel exactly when the H.264 pictures are to
    /// take a path other than conversion on the CPU. Without H.264 in force,
    /// or on today's path, the upstream client serves it as before the tap
    /// existed (requirement 2.4).
    pub fn for_picture(picture: Option<PictureChoice>) -> Self {
        match picture.map(|choice| choice.path) {
            None | Some(PicturePath::CpuConversion) => Self::Upstream,
            Some(PicturePath::GpuConversion | PicturePath::NoCopy) => Self::Tap,
        }
    }
}

/// The graphics channel of one connection: the processor that serves it,
/// the H.264 decoder that processor owns, and the path the pictures take in
/// effect (spec rdp-h264-zero-copy, task 2.4).
pub struct GraphicsChannel {
    owner: DecoderOwner,
    picture: Option<PictureChoice>,
    /// Whether the tap's pay-backs fail, for tests of that failure.
    #[cfg(test)]
    pay_backs: tap::PayBacks,
}

/// Who decodes the connection's H.264.
enum DecoderOwner {
    /// The upstream client, which `ActiveStage` drains: today's path.
    Upstream(Option<Box<dyn H264Decoder>>),
    /// The tap, in front of an upstream client whose decoder only answers
    /// the capability filter. With the session's frame store, it sends
    /// AVC420 pictures to the GPU (task 3.7). `kind` says what the
    /// decoder's failures mean (task 7.3).
    Tap {
        decoder: Option<Box<dyn PictureDecoder>>,
        store: Option<Weak<SharedFrame>>,
        kind: DecoderKind,
    },
}

impl GraphicsChannel {
    /// The channel of a connection whose graphics are `codecs`, decoded by
    /// `decoder`, with the picture path `picture` chosen, for a session
    /// whose frame store on the native layer is `store`: served by the
    /// processor the path asks for ([`GraphicsProcessor::for_picture`]),
    /// where it can be.
    pub fn for_connection(
        codecs: CodecPolicy,
        decoder: Option<DecoderInForce>,
        picture: Option<PictureChoice>,
        store: Option<Weak<SharedFrame>>,
    ) -> Self {
        Self::new(
            GraphicsProcessor::for_picture(picture),
            codecs,
            decoder,
            picture,
            store,
        )
    }

    /// The channel when `asked` is asked to serve it. The tap owns the
    /// decoder for either H.264 codec in force, AVC420 and AVC444, when the
    /// decoder hands over planes (tasks 2.4, 2.5); it sends AVC420 pictures
    /// to the GPU when the session has a frame store (`store`, task 3.7).
    /// With an RGBA-only decoder the upstream client keeps it as before the
    /// tap existed. A hardware decoder only the tap can own (task 7.2).
    /// Without a decoder the processor asked for serves the channel. The
    /// path in effect says what the pictures take
    /// ([`PictureChoice::in_effect`]).
    pub fn new(
        asked: GraphicsProcessor,
        codecs: CodecPolicy,
        decoder: Option<DecoderInForce>,
        picture: Option<PictureChoice>,
        store: Option<Weak<SharedFrame>>,
    ) -> Self {
        let codec = H264Codec::in_force(codecs);
        // Only the tap can send pictures to the store (AVC420 and, since
        // task 4.2, AVC444).
        let present = store.as_ref().is_some_and(|store| store.strong_count() > 0);
        let decoder = match decoder {
            Some(DecoderInForce::Hardware {
                decoder,
                after_import_failure,
            }) => {
                let kind = DecoderKind::Hardware {
                    after_import_failure,
                };
                return Self::for_hardware(asked, codec, decoder, kind, picture, store, present);
            }
            Some(DecoderInForce::Ready(ready)) => Some(ready),
            None => None,
        };
        let in_effect = |store: FrameStore| {
            picture
                .filter(|_| codec.is_some())
                .map(|choice| choice.in_effect(store, PictureOutput::Planes))
        };
        let upstream = |decoder: Option<ReadyDecoder>, path: Option<PictureChoice>| Self {
            owner: DecoderOwner::Upstream(decoder.map(|ready| ready.decoder)),
            picture: path,
            #[cfg(test)]
            pay_backs: tap::PayBacks::default(),
        };
        let Some(ready) = decoder else {
            return match asked {
                GraphicsProcessor::Upstream => upstream(None, in_effect(FrameStore::Absent)),
                GraphicsProcessor::Tap => Self {
                    owner: DecoderOwner::Tap {
                        decoder: None,
                        store: None,
                        kind: DecoderKind::Ready,
                    },
                    picture: in_effect(FrameStore::Absent),
                    #[cfg(test)]
                    pay_backs: tap::PayBacks::default(),
                },
            };
        };
        match (asked, codec) {
            (GraphicsProcessor::Upstream, _) | (GraphicsProcessor::Tap, None) => {
                upstream(Some(ready), in_effect(FrameStore::Absent))
            }
            (GraphicsProcessor::Tap, Some(H264Codec::Avc420 | H264Codec::Avc444)) => {
                match PlanesDecoder::new(ready) {
                    Ok(planes) => {
                        let frame_store = if present {
                            FrameStore::Present
                        } else {
                            FrameStore::Absent
                        };
                        let in_effect = in_effect(frame_store);
                        let gpu = in_effect
                            .is_some_and(|choice| choice.path == PicturePath::GpuConversion);
                        Self {
                            owner: DecoderOwner::Tap {
                                decoder: Some(Box::new(planes)),
                                store: store.filter(|_| gpu),
                                kind: DecoderKind::Ready,
                            },
                            picture: in_effect,
                            #[cfg(test)]
                            pay_backs: tap::PayBacks::default(),
                        }
                    }
                    Err(RgbaOnly(ready)) => upstream(
                        Some(ready),
                        picture.map(PictureChoice::for_rgba_only_decoder),
                    ),
                }
            }
        }
    }

    /// The channel of a connection whose decoder is the platform's hardware
    /// decoder (spec rdp-h264-zero-copy, task 7.2), which only the tap can
    /// own: the decoder search makes one only where no copy is the path,
    /// which the tap serves. With the session's frame store and H.264 in
    /// force (AVC420, or AVC444 since task 4.2), its surfaces go to the
    /// store (no copy); otherwise nothing can take them, and the decoder is
    /// asked for planes at once. `kind` says what its failures mean (task
    /// 7.3).
    fn for_hardware(
        asked: GraphicsProcessor,
        codec: Option<H264Codec>,
        mut decoder: Box<dyn PictureDecoder>,
        kind: DecoderKind,
        picture: Option<PictureChoice>,
        store: Option<Weak<SharedFrame>>,
        present: bool,
    ) -> Self {
        debug_assert_eq!(
            asked,
            GraphicsProcessor::Tap,
            "a hardware decoder is made only where no copy is the path"
        );
        let frame_store = match (codec, present) {
            (Some(_), true) => FrameStore::Present,
            _ => FrameStore::Absent,
        };
        let in_effect = picture
            .filter(|_| codec.is_some())
            .map(|choice| choice.in_effect(frame_store, decoder.output()));
        let path = in_effect.map(|choice| choice.path);
        if path != Some(PicturePath::NoCopy) {
            // A decoder that cannot hand over planes keeps its surfaces,
            // which the tap downloads where it needs planes.
            decoder.use_planes();
        }
        let on_gpu = matches!(path, Some(PicturePath::NoCopy | PicturePath::GpuConversion));
        Self {
            owner: DecoderOwner::Tap {
                decoder: Some(decoder),
                store: store.filter(|_| on_gpu),
                kind,
            },
            picture: in_effect,
            #[cfg(test)]
            pay_backs: tap::PayBacks::default(),
        }
    }

    /// The channel with a tap whose pay-backs into upstream's surfaces are
    /// refused when it leaves the GPU: a failure no host can cause today
    /// (task 3.8 tests how the session survives it).
    #[cfg(test)]
    pub fn refusing_pay_backs(mut self) -> Self {
        self.pay_backs = tap::PayBacks::Refused;
        self
    }

    /// The processor that serves the channel.
    #[cfg(test)]
    pub fn processor(&self) -> GraphicsProcessor {
        match self.owner {
            DecoderOwner::Upstream(_) => GraphicsProcessor::Upstream,
            DecoderOwner::Tap { .. } => GraphicsProcessor::Tap,
        }
    }

    /// The path the pictures take in effect, for the session's details and
    /// the summary's counts; `None` without H.264 in force.
    pub fn picture_in_effect(&self) -> Option<PictureChoice> {
        self.picture
    }
}

/// What `ActiveStage` does for the upstream client after each processed
/// PDU, done by the session while the tap serves the graphics channel
/// (design "GfxTap", Integration).
///
/// The stage finds its pipeline by type (`get_dvc_mut::<GraphicsPipelineClient>`),
/// so with the tap in its place it leaves the pipeline alone.
/// [`GraphicsDrain::process`] then composites the tap's pipeline into the
/// image with upstream's `composite_graphics_pipeline` and reports the result
/// as the stage reports its own (pinned 0.13 `drain_graphics_pipeline` and
/// `widen_to_full_refresh`): a `GraphicsUpdate` with the union of the changed
/// regions, a `WindowSurfaceUpdates` with the RemoteApp windows' regions, and
/// after a graphics reset the next graphics update widened to the whole
/// image. While the upstream client serves the channel it finds no tap and
/// changes nothing.
///
/// One per connection, kept as long as its stage, through a reactivation,
/// as the stage keeps its own state. Not reproduced: the stage's
/// `take_damage_regions` does not list the tap's regions, as upstream
/// documents; 1-1 does not read it.
#[derive(Debug, Default)]
pub struct GraphicsDrain {
    repaint: Repaint,
    held: HeldSync,
}

/// Whether the session's frame store has this connection's held region
/// (spec rdp-h264-zero-copy, task 3.7). A store outlives a connection, and
/// keeps the held region the last section gave it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum HeldSync {
    /// Not yet: the first section of the connection sets it, empty when the
    /// tap has nothing held, so pixels an earlier connection held are
    /// uploaded again.
    #[default]
    Unset,
    Set,
}

/// What the next graphics update must cover (upstream's
/// `graphics_output_needs_full_refresh`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Repaint {
    /// What changed.
    #[default]
    Changed,
    /// The whole image: a graphics reset cleared it, and no graphics update
    /// has been reported since.
    Whole,
}

impl GraphicsDrain {
    /// [`ActiveStage::process`] without a receive time, as the session
    /// calls it, followed by what the stage does for the upstream client.
    ///
    /// # Errors
    ///
    /// The stage's error, or `composite_graphics_pipeline`'s, as the stage
    /// returns it when it drains its own pipeline.
    pub fn process(
        &mut self,
        stage: &mut ActiveStage,
        image: &mut DecodedImage,
        action: Action,
        frame: &[u8],
    ) -> SessionResult<Vec<ActiveStageOutput>> {
        let mut outputs = stage.process(image, action, frame, None)?;
        // As the stage: graphics data arrive on a dynamic channel, which
        // X.224 frames carry, so the pipeline is drained after those only.
        if action == Action::X224 {
            self.drain(stage, image, &mut outputs)?;
        }
        self.widen_after_reset(image, &mut outputs);
        Ok(outputs)
    }

    /// The stage's `drain_graphics_pipeline` for the tap's pipeline, while
    /// the channel is open. The stage puts these outputs before those of
    /// slow-path updates; they go last here, which is the same order,
    /// because a frame that carries graphics data belongs to the dynamic
    /// channels and has no slow-path updates.
    fn drain(
        &mut self,
        stage: &mut ActiveStage,
        image: &mut DecodedImage,
        outputs: &mut Vec<ActiveStageOutput>,
    ) -> SessionResult<()> {
        let Some(composited) = stage
            .get_dvc_mut::<GfxTap>()
            .map(|mut tap| {
                ironrdp_session::composite_graphics_pipeline(
                    tap.processor_mut().pipeline_mut(),
                    image,
                )
            })
            .transpose()?
        else {
            return Ok(());
        };
        if composited.reset {
            self.repaint = Repaint::Whole;
        }
        if let Some(region) = composited.region {
            outputs.push(ActiveStageOutput::GraphicsUpdate(region));
        }
        if !composited.window_updates.is_empty() {
            outputs.push(ActiveStageOutput::WindowSurfaceUpdates(
                composited.window_updates,
            ));
        }
        Ok(())
    }

    /// The pictures and held region the session writes into its frame store
    /// with the damage that presents what [`Self::process`] composited (spec
    /// rdp-h264-zero-copy, task 3.7): those of the graphics frames completed
    /// since the last take. Call it only for a section that is written. The
    /// first such section of a connection always carries a held region:
    /// empty, unless the tap holds pixels by then. `None` while nothing
    /// changed.
    pub fn pictures_with_damage(&mut self, stage: &mut ActiveStage) -> Option<StorePictures> {
        let pictures = Self::tap_pictures(stage);
        let first = std::mem::replace(&mut self.held, HeldSync::Set) == HeldSync::Unset;
        match pictures {
            Some(pictures) => Some(pictures),
            None if first => Some(StorePictures {
                ops: Vec::new(),
                held: OutputRegion::default(),
            }),
            None => None,
        }
    }

    /// As [`Self::pictures_with_damage`], for graphics frames that changed
    /// nothing upstream composited (their pictures all went to the GPU): the
    /// session writes them in a section of their own. `None` while the tap
    /// has none, or without the tap.
    pub fn pictures_alone(&mut self, stage: &mut ActiveStage) -> Option<StorePictures> {
        let pictures = Self::tap_pictures(stage)?;
        self.held = HeldSync::Set;
        Some(pictures)
    }

    fn tap_pictures(stage: &mut ActiveStage) -> Option<StorePictures> {
        stage
            .get_dvc_mut::<GfxTap>()
            .and_then(|mut tap| tap.processor_mut().take_pictures())
    }

    /// The frame store refused the pictures [`Self::pictures_with_damage`]
    /// or [`Self::pictures_alone`] gave last: the tap leaves the GPU.
    ///
    /// # Errors
    ///
    /// The upstream client refused the pay-back the tap wrote into it.
    pub fn pictures_refused(
        &mut self,
        stage: &mut ActiveStage,
        refused: QueueFull,
    ) -> SessionResult<()> {
        use ironrdp_session::SessionErrorExt as _;
        let Some(mut tap) = stage.get_dvc_mut::<GfxTap>() else {
            return Ok(());
        };
        tap.processor_mut()
            .pictures_refused(refused)
            .map_err(ironrdp_session::SessionError::pdu)
    }

    /// The tap leaves the GPU for `why` (spec rdp-h264-zero-copy, task 3.8):
    /// every held pixel is paid back into upstream's surfaces, and `image`
    /// gets what the pay-backs wrote at once, where upstream's compositor
    /// would put it only at the next frame's end. The session calls it
    /// before it moves to the canvas, while its frame store still exists:
    /// the canvas then gets the complete picture. Pixels that could not be
    /// paid back are reported ([`Self::take_unpaid`]). Without the tap, or
    /// once it left, nothing changes.
    ///
    /// # Errors
    ///
    /// The upstream client refused the pay-back the tap wrote into it, or
    /// the painting failed: pixels may be missing from `image`, and the
    /// session asks the host to draw the picture again. What was paid back
    /// before a refusal is painted all the same.
    pub fn leave_gpu(
        &mut self,
        stage: &mut ActiveStage,
        image: &mut DecodedImage,
        why: GpuExit,
    ) -> SessionResult<()> {
        use ironrdp_session::SessionErrorExt as _;
        let Some(mut tap) = stage.get_dvc_mut::<GfxTap>() else {
            return Ok(());
        };
        let tap = tap.processor_mut();
        let left = tap
            .leave_gpu(why)
            .map_err(ironrdp_session::SessionError::pdu);
        let painted = tap.paint_left(image);
        left.and(painted)
    }

    /// The tap's reports of pixels upstream's image lacks since the last
    /// call, which it could not pay back (task 3.8): the session asks the
    /// host for the picture again. Empty without the tap.
    pub fn take_unpaid(&mut self, stage: &mut ActiveStage) -> Vec<Unpaid> {
        stage
            .get_dvc_mut::<GfxTap>()
            .map(|mut tap| tap.processor_mut().take_unpaid())
            .unwrap_or_default()
    }

    /// Why the tap left the GPU; `None` while it converts on the GPU, and
    /// without the tap or its GPU mode. The session keeps a request to draw
    /// the picture again for leaving it (task 3.8 follow-up).
    pub fn left_gpu_for(&mut self, stage: &mut ActiveStage) -> Option<GpuExit> {
        stage
            .get_dvc_mut::<GfxTap>()
            .and_then(|mut tap| tap.processor_mut().left_gpu_for())
    }

    /// The first decode failure of the platform's hardware decoder on this
    /// connection, once (spec rdp-h264-zero-copy, task 7.3): the session
    /// reconnects without it. `None` without the tap and for other decoders.
    pub fn take_hardware_failure(&mut self, stage: &mut ActiveStage) -> Option<DecoderFailed> {
        stage
            .get_dvc_mut::<GfxTap>()
            .and_then(|mut tap| tap.processor_mut().take_hardware_failure())
    }

    /// The stage's `widen_to_full_refresh`: after a graphics reset, the
    /// first graphics update of a processed PDU, wherever it comes from,
    /// covers the whole image.
    fn widen_after_reset(&mut self, image: &DecodedImage, outputs: &mut [ActiveStageOutput]) {
        if self.repaint == Repaint::Changed {
            return;
        }
        if let Some(ActiveStageOutput::GraphicsUpdate(region)) = outputs
            .iter_mut()
            .find(|output| matches!(output, ActiveStageOutput::GraphicsUpdate(_)))
        {
            *region = InclusiveRectangle {
                left: 0,
                top: 0,
                right: image.width().saturating_sub(1),
                bottom: image.height().saturating_sub(1),
            };
            self.repaint = Repaint::Changed;
        }
    }
}

/// The upstream count of graphics updates that could not be decoded on this
/// connection, whichever processor serves the graphics channel; `None` while
/// the channel is not open.
pub fn dropped_updates(stage: &mut ActiveStage) -> Option<u64> {
    if let Some(mut gfx) = stage.get_dvc_mut::<GraphicsPipelineClient>() {
        return Some(gfx.processor_mut().dropped_updates());
    }
    stage
        .get_dvc_mut::<GfxTap>()
        .map(|mut tap| tap.processor_mut().dropped_updates())
}

/// Each test twice: with the upstream client serving the graphics channel
/// and with the tap in front of it, drained by the session's code (spec
/// rdp-h264-zero-copy, task 2.3). `fn name(processor) { body }` becomes the
/// tests `name::upstream` and `name::tap`, each running `body` with its
/// [`GraphicsProcessor`] as `processor`; the attributes before `fn` (the test
/// attribute included) go to both.
#[cfg(test)]
macro_rules! for_each_graphics_processor {
    ($(#[$attr:meta])* fn $name:ident($processor:ident) $body:block) => {
        mod $name {
            use super::*;

            fn run($processor: $crate::rdp::egfx::GraphicsProcessor) $body

            $(#[$attr])*
            fn upstream() {
                run($crate::rdp::egfx::GraphicsProcessor::Upstream)
            }

            $(#[$attr])*
            fn tap() {
                run($crate::rdp::egfx::GraphicsProcessor::Tap)
            }
        }
    };
    ($(#[$attr:meta])* async fn $name:ident($processor:ident) $body:block) => {
        mod $name {
            use super::*;

            async fn run($processor: $crate::rdp::egfx::GraphicsProcessor) $body

            $(#[$attr])*
            async fn upstream() {
                run($crate::rdp::egfx::GraphicsProcessor::Upstream).await
            }

            $(#[$attr])*
            async fn tap() {
                run($crate::rdp::egfx::GraphicsProcessor::Tap).await
            }
        }
    };
}
#[cfg(test)]
pub(crate) use for_each_graphics_processor;

/// Build the shared DRDYNVC carrying graphics and display-control channels.
/// (the design's `DrdynvcClient::with_dynamic_channel` attach shape).
///
/// The graphics pipeline is registered only when the connection's codec
/// policy asks for it: for RemoteFX without the graphics pipeline
/// (requirement 4.4) a server that opened the channel anyway would meet
/// upstream's own V8 fallback advertisement instead of no pipeline.
/// `channel` says whether the pipeline serves the channel itself or behind
/// the tap, and which of them owns the H.264 decoder.
fn drdynvc_with_display_channels(
    policy: &Arc<CodecErrorPolicy>,
    channel: GraphicsChannel,
) -> DrdynvcClient {
    let mut drdynvc = DrdynvcClient::new();
    #[cfg(test)]
    let pay_backs = channel.pay_backs;
    if policy.codecs().support_dyn_vc_gfx_protocol() {
        drdynvc = match channel.owner {
            DecoderOwner::Upstream(decoder) => {
                drdynvc.with_dynamic_channel(graphics_pipeline(policy, decoder))
            }
            DecoderOwner::Tap {
                decoder,
                store,
                kind,
            } => {
                debug_assert!(
                    decoder.is_none() || policy.codecs().advertises_avc(AvcVariant::Avc420),
                    "a decoder goes only to a connection that offers H.264"
                );
                let sink = store.map(|store| PictureSink::new(store, Arc::clone(policy)));
                let policy = Arc::clone(policy);
                let tap = GfxTap::new(
                    |codec| Box::new(DriftGfxHandler::behind_tap(policy, codec)),
                    decoder,
                    sink,
                )
                .with_decoder_kind(kind);
                #[cfg(test)]
                let tap = tap.with_pay_backs(pay_backs);
                drdynvc.with_dynamic_channel(tap)
            }
        };
    }
    drdynvc.with_dynamic_channel(ironrdp_displaycontrol::client::DisplayControlClient::new(
        |_| Ok(Vec::new()),
    ))
}

/// Attach graphics and display-control DVCs to the connector (production seam).
///
/// Called by `attempt_rdp_connection` next to the CliprdrClient attachment:
/// the connector joins the DRDYNVC static channel at MCS, binds the
/// server-assigned channel id at finalize, and hands the whole set to the
/// session stage through `ConnectionResult::static_channels` — from where
/// `ActiveStage::process` routes EGFX traffic to the graphics pipeline and
/// drains its compositor into the session image. `policy` is the session's
/// shared codec-error policy (task 9.3): the handler constructed here
/// reports into it, the session loop reads it. `channel` is the processor
/// that serves the graphics channel with the connection's H.264 decoder, if
/// its choice in force is H.264 ([`GraphicsChannel::for_connection`]).
pub fn attach_to_connector(
    connector: &mut ironrdp_connector::ClientConnector,
    policy: &Arc<CodecErrorPolicy>,
    channel: GraphicsChannel,
) {
    connector.attach_static_channel(drdynvc_with_display_channels(policy, channel));
}

/// Actor-test seam twin of [`attach_to_connector`] (task 9.2): bind the same
/// DRDYNVC + graphics pipeline wiring to a scripted `ConnectionResult`'s
/// static channels with an explicit server-assigned channel id — mirroring
/// what the connector does at finalize (`attach_channel_id_by_key`) and
/// upstream's own session fixtures — so scripted-server tests exercise the
/// production DVC registration shape end-to-end. No H.264 decoder.
#[cfg(test)]
pub(crate) fn attach_to_stage_channels(
    static_channels: &mut ironrdp_svc::StaticChannelSet,
    drdynvc_channel_id: u16,
    policy: &Arc<CodecErrorPolicy>,
    processor: GraphicsProcessor,
) {
    attach_to_stage_channels_with(
        static_channels,
        drdynvc_channel_id,
        policy,
        GraphicsChannel::new(processor, policy.codecs(), None, None, None),
    );
}

/// [`attach_to_stage_channels`] with the graphics channel `channel`.
#[cfg(test)]
pub(crate) fn attach_to_stage_channels_with(
    static_channels: &mut ironrdp_svc::StaticChannelSet,
    drdynvc_channel_id: u16,
    policy: &Arc<CodecErrorPolicy>,
    channel: GraphicsChannel,
) {
    let existing = static_channels.insert(drdynvc_with_display_channels(policy, channel));
    debug_assert!(
        existing.is_none(),
        "task 9.2: the EGFX wiring attaches the DRDYNVC channel exactly once"
    );
    static_channels.attach_channel_id(std::any::TypeId::of::<DrdynvcClient>(), drdynvc_channel_id);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ironrdp_core::{WriteBuf, encode_buf};
    use ironrdp_dvc::pdu::{CreateRequestPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu};
    use ironrdp_egfx::CHANNEL_NAME;
    use ironrdp_egfx::client::GraphicsPipelineClient;
    use ironrdp_egfx::pdu::{
        CapabilitiesConfirmPdu, Codec1Type, CreateSurfacePdu, EndFramePdu, GfxPdu,
        MapSurfaceToOutputPdu, PixelFormat, RawCapabilitySet, ResetGraphicsPdu, StartFramePdu,
        Timestamp, WireToSurface1Pdu,
    };
    use ironrdp_graphics::image_processing::PixelFormat as SessionPixelFormat;
    use ironrdp_graphics::zgfx::{CompressionMode, Compressor, compress_and_wrap_egfx};
    use ironrdp_pdu::geometry::InclusiveRectangle;
    use ironrdp_pdu::x224::X224;
    use ironrdp_pdu::{Action, encode_vec};
    use ironrdp_session::ActiveStage;
    use ironrdp_session::image::DecodedImage;

    use super::GraphicsProcessor;
    use super::tap::GfxTap;
    use crate::rdp::codec_policy::{CodecErrorPolicy, CodecPolicy};
    use crate::rdp::frame_batch;
    use crate::rdp::frame_transport::{
        PACKET_KIND_DIRTY_RECTS, PACKET_KIND_FULL_FRAME, encode_image_update_packet,
    };
    use crate::renderer::shared_frame::SharedFrame;

    /// Server-assigned static channel id for DRDYNVC in the fixture
    /// (io=1003 / user=1004 mirror `baseline::synthetic_connection_result`).
    const DRDYNVC_CHANNEL_ID: u16 = 1005;
    /// Dynamic channel id the scripted server picks for the graphics channel.
    const GFX_DVC_CHANNEL_ID: u32 = 7;
    pub(super) const W: u16 = 64;
    pub(super) const H: u16 = 64;

    // ------------------------------------------------------------------
    // Fixture payload builders (deterministic patterns)
    // ------------------------------------------------------------------

    /// Deterministic RGBA pattern: pixel n has
    /// (n % 256, 100 + n % 100, 200 + n % 55, 255) â€” every byte differs per
    /// pixel so any channel swap, row reversal or wrong-stride copy fails.
    pub(super) fn expected_rgba(width: u16, height: u16) -> Vec<u8> {
        let pixels = usize::from(width) * usize::from(height);
        let mut rgba = Vec::with_capacity(pixels * 4);
        for n in 0..pixels {
            rgba.extend_from_slice(&[
                (n % 256) as u8,
                100 + (n % 100) as u8,
                200 + (n % 55) as u8,
                255,
            ]);
        }
        rgba
    }

    /// Second pattern (used after reset/resize) with different values.
    fn expected_rgba_after_resize(width: u16, height: u16) -> Vec<u8> {
        let pixels = usize::from(width) * usize::from(height);
        let mut rgba = Vec::with_capacity(pixels * 4);
        for n in 0..pixels {
            rgba.extend_from_slice(&[
                230 - (n % 200) as u8,
                5 + (n % 250) as u8,
                60 + (n % 177) as u8,
                255,
            ]);
        }
        rgba
    }

    /// ClearCodec takes BGRA on the wire side of the encoder (alpha is not
    /// transported; the decoder refills 0xFF).
    pub(super) fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
        let (pixels, _) = rgba.as_chunks::<4>();
        pixels
            .iter()
            .flat_map(|p| [p[2], p[1], p[0], p[3]])
            .collect()
    }

    /// Solid-color RGBA block for the glyph-cache fixture (ClearCodec's glyph
    /// path engages at <= 1024 pixels).
    pub(super) fn solid_rgba(width: u16, height: u16, value: [u8; 3]) -> Vec<u8> {
        let pixels = usize::from(width) * usize::from(height);
        let mut rgba = Vec::with_capacity(pixels * 4);
        for _ in 0..pixels {
            rgba.extend_from_slice(&[value[0], value[1], value[2], 255]);
        }
        rgba
    }

    pub(super) fn clearcodec_payload(bgra: &[u8], width: u16, height: u16) -> Vec<u8> {
        ironrdp_graphics::clearcodec::ClearCodecEncoder::new().encode(bgra, width, height)
    }

    /// Planar (RDP6) payload from expected RGBA. `BitmapStreamEncoder` takes
    /// RGB rows; both RLE modes are exercised across tests.
    pub(super) fn planar_payload(rgba: &[u8], width: u16, height: u16, rle: bool) -> Vec<u8> {
        use ironrdp_graphics::rdp6::{BitmapStreamEncoder, RgbChannels};

        let (pixels, _) = rgba.as_chunks::<4>();
        let rgb: Vec<u8> = pixels.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
        let mut encoded = vec![0u8; rgb.len() * 4 + 64];
        let len = BitmapStreamEncoder::new(usize::from(width), usize::from(height))
            .encode_bitmap::<RgbChannels>(&rgb, &mut encoded, rle)
            .expect("planar encode");
        encoded.truncate(len);
        encoded
    }

    /// Uncompressed wire format is 32-bit LE [B, G, R, A]; the client decodes
    /// to RGBA with alpha forced opaque.
    pub(super) fn uncompressed_payload(rgba: &[u8]) -> Vec<u8> {
        rgba_to_bgra(rgba)
    }

    // ------------------------------------------------------------------
    // Scripted-server plumbing (real ironrdp_pdu encodings, no network)
    // ------------------------------------------------------------------

    /// Encode a GfxPdu exactly like the probe: PDU bytes -> zgfx wrap. This is
    /// the on-the-wire form inside a DVC Data PDU.
    fn zgfx_wrap(pdu: &GfxPdu, compressor: &mut Compressor) -> Vec<u8> {
        let mut buf = WriteBuf::new();
        encode_buf(pdu, &mut buf).expect("GfxPdu encode");
        compress_and_wrap_egfx(buf.filled(), compressor, CompressionMode::Never).expect("zgfx wrap")
    }

    /// A serverâ†’client MCS SendDataIndication on the DRDYNVC static channel
    /// carrying a DRDYNVC PDU â€” byte-identical in shape to what `read_pdu`
    /// delivers from a real transport. The PDU is wrapped in a
    /// single-fragment Channel PDU Header exactly like the SVC layer
    /// (`ChunkProcessor::dechunkify`) expects.
    fn dvc_frame(pdu: &DrdynvcServerPdu) -> Vec<u8> {
        use ironrdp_pdu::mcs::{McsMessage, SendDataIndication};
        use ironrdp_pdu::rdp::capability_sets::SERVER_CHANNEL_ID;
        use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};

        let pdu_bytes = encode_vec(pdu).expect("scripted drdynvc PDU encodes");
        let header = encode_vec(&ChannelPduHeader {
            length: pdu_bytes.len() as u32,
            flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
        })
        .expect("channel pdu header encodes");
        let mut user_data = Vec::with_capacity(header.len() + pdu_bytes.len());
        user_data.extend_from_slice(&header);
        user_data.extend_from_slice(&pdu_bytes);

        encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
            initiator_id: SERVER_CHANNEL_ID,
            channel_id: DRDYNVC_CHANNEL_ID,
            user_data: std::borrow::Cow::Owned(user_data),
        })))
        .expect("scripted x224 frame encodes")
    }

    fn gfx_data(pdu: &GfxPdu, compressor: &mut Compressor) -> DrdynvcServerPdu {
        DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            GFX_DVC_CHANNEL_ID,
            zgfx_wrap(pdu, compressor),
        )))
    }

    pub(super) fn full_rect(width: u16, height: u16) -> ironrdp_pdu::geometry::ExclusiveRectangle {
        ironrdp_pdu::geometry::ExclusiveRectangle {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        }
    }

    pub(super) fn wire_pdu(codec: Codec1Type, bitmap_data: Vec<u8>) -> WireToSurface1Pdu {
        WireToSurface1Pdu {
            surface_id: 1,
            codec_id: codec,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: full_rect(W, H),
            bitmap_data,
        }
    }

    fn sub_rect_wire_pdu(
        codec: Codec1Type,
        bitmap_data: Vec<u8>,
        left: u16,
        top: u16,
        width: u16,
        height: u16,
    ) -> WireToSurface1Pdu {
        WireToSurface1Pdu {
            surface_id: 1,
            codec_id: codec,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: ironrdp_pdu::geometry::ExclusiveRectangle {
                left,
                top,
                right: left + width,
                bottom: top + height,
            },
            bitmap_data,
        }
    }

    pub(super) fn frame_pdus(frame_id: u32, wire: WireToSurface1Pdu) -> Vec<GfxPdu> {
        vec![
            GfxPdu::StartFrame(StartFramePdu {
                timestamp: Timestamp {
                    milliseconds: 0,
                    seconds: 0,
                    minutes: 0,
                    hours: 0,
                },
                frame_id,
            }),
            GfxPdu::WireToSurface1(wire),
            GfxPdu::EndFrame(EndFramePdu { frame_id }),
        ]
    }

    pub(super) fn reset_pdu(width: u16, height: u16) -> GfxPdu {
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: u32::from(width),
            height: u32::from(height),
            monitors: Vec::new(),
        })
    }

    pub(super) fn create_surface_pdu(width: u16, height: u16) -> GfxPdu {
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 1,
            width,
            height,
            pixel_format: PixelFormat::XRgb,
        })
    }

    pub(super) fn map_surface_pdu() -> GfxPdu {
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 1,
            output_origin_x: 0,
            output_origin_y: 0,
        })
    }

    /// A wired stage and the session's drain beside it, as the session loop
    /// holds them. It derefs to the stage so that the tests read as calls
    /// on the stage.
    struct Wired {
        stage: ActiveStage,
        drain: super::GraphicsDrain,
    }

    impl std::ops::Deref for Wired {
        type Target = ActiveStage;

        fn deref(&self) -> &ActiveStage {
            &self.stage
        }
    }

    impl std::ops::DerefMut for Wired {
        fn deref_mut(&mut self) -> &mut ActiveStage {
            &mut self.stage
        }
    }

    impl Wired {
        fn new(stage: ActiveStage) -> Self {
            Self {
                stage,
                drain: super::GraphicsDrain::default(),
            }
        }
    }

    /// Feed one server DRDYNVC PDU through the stage and the drain, as the
    /// session does; collect outputs.
    fn feed(
        stage: &mut Wired,
        image: &mut DecodedImage,
        pdu: &DrdynvcServerPdu,
    ) -> Vec<ironrdp_session::ActiveStageOutput> {
        stage
            .drain
            .process(&mut stage.stage, image, Action::X224, &dvc_frame(pdu))
            .expect("scripted drdynvc frame processes")
    }

    /// Build the production-shaped wired stage (the actor's seam twin).
    fn egfx_stage(processor: GraphicsProcessor) -> (Wired, DecodedImage) {
        egfx_stage_with_policy(&Arc::new(CodecErrorPolicy::new()), processor)
    }

    /// Wired stage with an explicit shared codec-error policy the test can
    /// inspect (task 9.3).
    fn egfx_stage_with_policy(
        policy: &Arc<CodecErrorPolicy>,
        processor: GraphicsProcessor,
    ) -> (Wired, DecodedImage) {
        let mut connection_result = crate::rdp::baseline::synthetic_connection_result(W, H);
        super::attach_to_stage_channels(
            &mut connection_result.static_channels,
            DRDYNVC_CHANNEL_ID,
            policy,
            processor,
        );
        let stage = crate::rdp::client::active_stage_from_connection_result(connection_result);
        let image = DecodedImage::new(SessionPixelFormat::RgbA32, W, H);
        (Wired::new(stage), image)
    }

    /// Unwired control: the pre-task-9.2 stage (no DRDYNVC anywhere).
    fn bare_stage() -> (ActiveStage, DecodedImage) {
        let stage = crate::rdp::client::active_stage_from_connection_result(
            crate::rdp::baseline::synthetic_connection_result(W, H),
        );
        let image = DecodedImage::new(SessionPixelFormat::RgbA32, W, H);
        (stage, image)
    }

    /// Server channel-creation handshake + compositor surface setup. Mirrors
    /// the probe's proven sequence: Create, capabilities confirm, ResetGraphics,
    /// CreateSurface, MapSurfaceToOutput.
    fn open_graphics_channel(
        stage: &mut Wired,
        image: &mut DecodedImage,
        compressor: &mut Compressor,
    ) {
        let confirm = ironrdp_egfx::pdu::CapabilitySet::V10_7 {
            flags: ironrdp_egfx::pdu::CapabilitiesV107Flags::AVC_DISABLED
                | ironrdp_egfx::pdu::CapabilitiesV107Flags::SMALL_CACHE,
        };
        open_graphics_channel_confirming(stage, image, compressor, &confirm);
    }

    /// [`open_graphics_channel`] with the server confirming `confirm`.
    fn open_graphics_channel_confirming(
        stage: &mut Wired,
        image: &mut DecodedImage,
        compressor: &mut Compressor,
        confirm: &ironrdp_egfx::pdu::CapabilitySet,
    ) {
        let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(
            GFX_DVC_CHANNEL_ID,
            CHANNEL_NAME.to_owned(),
        ));
        let outputs = feed(stage, image, &create);
        assert!(
            outputs
                .iter()
                .any(|o| matches!(o, ironrdp_session::ActiveStageOutput::ResponseFrame(f) if !f.is_empty())),
            "channel creation must produce a response frame (create response + caps advertise)"
        );

        feed(
            stage,
            image,
            &gfx_data(
                &GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(RawCapabilitySet::from(
                    confirm,
                ))),
                compressor,
            ),
        );
        feed(stage, image, &gfx_data(&reset_pdu(W, H), compressor));
        feed(
            stage,
            image,
            &gfx_data(&create_surface_pdu(W, H), compressor),
        );
        feed(stage, image, &gfx_data(&map_surface_pdu(), compressor));
    }

    /// Drive one complete EGFX frame (StartFrame/WireToSurface1/EndFrame) and
    /// return the accumulated GraphicsUpdate regions.
    fn feed_frame(
        stage: &mut Wired,
        image: &mut DecodedImage,
        compressor: &mut Compressor,
        frame_id: u32,
        wire: WireToSurface1Pdu,
    ) -> Vec<InclusiveRectangle> {
        let mut regions = Vec::new();
        for pdu in frame_pdus(frame_id, wire) {
            for out in feed(stage, image, &gfx_data(&pdu, compressor)) {
                if let ironrdp_session::ActiveStageOutput::GraphicsUpdate(region) = out {
                    regions.push(region);
                }
            }
        }
        regions
    }

    /// Mirror of the session loop's SharedFrame sync (session.rs), including
    /// the task 9.2 reset/resize branch: when a graphics reset resized the
    /// decoded image, the SharedFrame is resized and fully repainted.
    fn sync_shared_frame(sf: &SharedFrame, image: &DecodedImage, regions: &[InclusiveRectangle]) {
        let stride = image.stride();
        let img_data = image.data();
        let mut guard = sf.begin_write();
        if guard.width() != u32::from(image.width()) || guard.height() != u32::from(image.height())
        {
            guard.update_full(
                u32::from(image.width()),
                u32::from(image.height()),
                img_data,
            );
        }
        for rect in regions {
            use ironrdp_pdu::geometry::Rectangle as _;
            let x_offset = usize::from(rect.left) * 4;
            let row_start = usize::from(rect.top) * stride + x_offset;
            if row_start < img_data.len() {
                guard.update_rect(
                    rect.left,
                    rect.top,
                    rect.width(),
                    rect.height(),
                    &img_data[row_start..],
                    stride,
                );
            }
        }
        drop(guard);
        sf.mark_dirty();
    }

    /// One parsed frame packet: kind byte, surface dims, dirty rects
    /// (left, top, width, height) and the packed RGBA payload.
    struct ParsedPacket {
        kind: u8,
        width: u16,
        height: u16,
        rects: Vec<(u16, u16, u16, u16)>,
        pixels: Vec<u8>,
    }

    /// Parse a kind-1/2 frame packet back. Layouts are frozen wire constants
    /// (`frame_transport.rs`).
    fn parse_packet(packet: &[u8]) -> ParsedPacket {
        assert!(packet.len() >= 7, "packet header present");
        let kind = packet[0];
        let width = u16::from_le_bytes([packet[1], packet[2]]);
        let height = u16::from_le_bytes([packet[3], packet[4]]);
        let count = u16::from_le_bytes([packet[5], packet[6]]) as usize;
        let mut rects = Vec::with_capacity(count);
        let mut offset = 7;
        for _ in 0..count {
            rects.push((
                u16::from_le_bytes([packet[offset], packet[offset + 1]]),
                u16::from_le_bytes([packet[offset + 2], packet[offset + 3]]),
                u16::from_le_bytes([packet[offset + 4], packet[offset + 5]]),
                u16::from_le_bytes([packet[offset + 6], packet[offset + 7]]),
            ));
            offset += 8;
        }
        ParsedPacket {
            kind,
            width,
            height,
            rects,
            pixels: packet[offset..].to_vec(),
        }
    }

    /// The processor registered for the graphics channel, if any.
    fn registered_graphics_processor(
        drdynvc: &ironrdp_dvc::DrdynvcClient,
    ) -> Option<GraphicsProcessor> {
        match (
            drdynvc.has_registered_dvc::<GraphicsPipelineClient>(),
            drdynvc.has_registered_dvc::<GfxTap>(),
        ) {
            (false, false) => None,
            (true, false) => Some(GraphicsProcessor::Upstream),
            (false, true) => Some(GraphicsProcessor::Tap),
            (true, true) => panic!("two processors registered for the graphics channel"),
        }
    }

    /// The id of the open graphics channel, from whichever processor serves
    /// it.
    fn open_graphics_channel_id(drdynvc: &ironrdp_dvc::DrdynvcClient) -> Option<u32> {
        drdynvc
            .get_dvc::<GraphicsPipelineClient>()
            .map(|gfx| gfx.channel_id())
            .or_else(|| drdynvc.get_dvc::<GfxTap>().map(|tap| tap.channel_id()))
    }

    fn full_inclusive_rect(w: u16, h: u16) -> InclusiveRectangle {
        InclusiveRectangle {
            left: 0,
            top: 0,
            right: w - 1,
            bottom: h - 1,
        }
    }

    // ------------------------------------------------------------------
    // (a) DVC registration â€” the task 9.1 review checkpoint
    // ------------------------------------------------------------------

    // Spec rdp-h264-zero-copy, task 2.3 (requirement 2.4): the tap serves the
    // graphics channel only for a picture path other than conversion on the
    // CPU; every other connection keeps the upstream client.
    #[test]
    fn the_tap_serves_the_graphics_channel_only_off_the_cpu_path() {
        use crate::rdp::h264::picture::{H264Codec, PictureChoice, PictureReason};
        use crate::renderer::picture::PicturePath;
        assert_eq!(
            GraphicsProcessor::for_picture(None),
            GraphicsProcessor::Upstream,
            "no H.264 in force"
        );
        let reasons = [
            PictureReason::Canvas,
            PictureReason::Requested,
            PictureReason::NoDecoderSurfaces,
            PictureReason::PlatformDefault(H264Codec::Avc444),
            PictureReason::ImportFailed(crate::renderer::import::ImportError::NotSupported),
        ];
        for reason in reasons {
            for (path, processor) in [
                (PicturePath::CpuConversion, GraphicsProcessor::Upstream),
                (PicturePath::GpuConversion, GraphicsProcessor::Tap),
                (PicturePath::NoCopy, GraphicsProcessor::Tap),
            ] {
                assert_eq!(
                    GraphicsProcessor::for_picture(Some(PictureChoice { path, reason })),
                    processor,
                    "{path} ({reason})"
                );
            }
        }
    }

    // Spec rdp-h264-zero-copy, tasks 2.4, 2.5 and 3.7: the tap owns the
    // connection's decoder for either H.264 codec in force, AVC420 and
    // AVC444, from a decoder that hands over planes; with the session's
    // frame store it sends AVC420 and AVC444 pictures to the GPU (task 4.2),
    // and the path in effect is conversion on the GPU. Without a store, or
    // without the override for AVC444, it converts on the CPU and says why.
    // With an RGBA-only decoder the upstream client keeps the decoder as
    // before the tap.
    #[test]
    fn the_tap_owns_a_decoder_with_planes_for_either_h264_codec() {
        use crate::rdp::h264::picture::{
            H264Codec, HardwareAbsent, PictureChoice, PictureDefaults, PictureOverride,
            PictureReason, Skipped,
        };
        use crate::renderer::display_path::{Path, Platform};
        use crate::renderer::picture::PicturePath;

        // On a platform where no step is a default; the conditions have no
        // frame store, so the hardware decoder is not tried.
        let asking = |requested| PictureConditions {
            display: Path::Native,
            requested,
            defaults: PictureDefaults::of(Platform::Linux),
            ..PictureConditions::canvas()
        };
        let store = SharedFrame::new(u32::from(W), u32::from(H));
        let channel_for = |host,
                           decoder: Result<ReadyDecoder, NotOffered>,
                           requested,
                           store: Option<&Arc<SharedFrame>>| {
            let in_force = graphics_in_force(host, || decoder, asking(requested));
            super::GraphicsChannel::for_connection(
                in_force.codecs,
                in_force.decoder,
                in_force.picture,
                store.map(Arc::downgrade),
            )
        };
        let channel =
            |host, decoder, requested| channel_for(host, decoder, requested, Some(&store));
        let cpu = |reason| PictureChoice {
            path: PicturePath::CpuConversion,
            reason,
        };
        let owns_decoder = |channel: &super::GraphicsChannel| match &channel.owner {
            super::DecoderOwner::Upstream(decoder) => decoder.is_some(),
            super::DecoderOwner::Tap { decoder, .. } => decoder.is_some(),
        };
        let sends_to_store = |channel: &super::GraphicsChannel| match &channel.owner {
            super::DecoderOwner::Upstream(_) => false,
            super::DecoderOwner::Tap { store, .. } => store.is_some(),
        };

        for (requested, reason) in [
            (PictureOverride::Convert, PictureReason::Requested),
            (
                PictureOverride::NoCopy,
                PictureReason::NoHardwareDecoder(HardwareAbsent::NotTried(Skipped::NoFrameStore)),
            ),
        ] {
            let tap = channel(
                GraphicsChoice::Avc420,
                ready(PatternPlanesDecoder),
                requested,
            );
            assert_eq!(tap.processor(), GraphicsProcessor::Tap, "{requested:?}");
            assert!(owns_decoder(&tap));
            assert!(sends_to_store(&tap));
            assert_eq!(
                tap.picture_in_effect(),
                Some(PictureChoice {
                    path: PicturePath::GpuConversion,
                    reason
                })
            );

            let storeless = channel_for(
                GraphicsChoice::Avc420,
                ready(PatternPlanesDecoder),
                requested,
                None,
            );
            assert_eq!(storeless.processor(), GraphicsProcessor::Tap);
            assert!(owns_decoder(&storeless) && !sends_to_store(&storeless));
            assert_eq!(
                storeless.picture_in_effect(),
                Some(cpu(PictureReason::NoFrameStore))
            );
            let gone = {
                let dropped = SharedFrame::new(1, 1);
                let weak = Arc::downgrade(&dropped);
                drop(dropped);
                let in_force = graphics_in_force(
                    GraphicsChoice::Avc420,
                    || ready(PatternPlanesDecoder),
                    asking(requested),
                );
                super::GraphicsChannel::for_connection(
                    in_force.codecs,
                    in_force.decoder,
                    in_force.picture,
                    Some(weak),
                )
            };
            assert!(!sends_to_store(&gone), "a store that is gone");
            assert_eq!(
                gone.picture_in_effect(),
                Some(cpu(PictureReason::NoFrameStore))
            );

            // AVC444 as AVC420 (task 4.2).
            let avc444 = channel(GraphicsChoice::Avc444, ready(GrayPlanesDecoder), requested);
            assert_eq!(avc444.processor(), GraphicsProcessor::Tap, "{requested:?}");
            assert!(owns_decoder(&avc444), "the tap owns the decoder");
            assert!(sends_to_store(&avc444), "AVC444 goes to the GPU");
            assert_eq!(
                avc444.picture_in_effect(),
                Some(PictureChoice {
                    path: PicturePath::GpuConversion,
                    reason
                })
            );
            let storeless = channel_for(
                GraphicsChoice::Avc444,
                ready(GrayPlanesDecoder),
                requested,
                None,
            );
            assert!(!sends_to_store(&storeless));
            assert_eq!(
                storeless.picture_in_effect(),
                Some(cpu(PictureReason::NoFrameStore))
            );
            // Without the override AVC444 stays on the CPU, saying why.
            let default = channel(
                GraphicsChoice::Avc444,
                ready(GrayPlanesDecoder),
                PictureOverride::Defaults,
            );
            assert!(!sends_to_store(&default), "the default is today's path");
            let in_effect = default.picture_in_effect().expect("H.264 in force");
            assert_eq!(
                in_effect,
                cpu(PictureReason::PlatformDefault(H264Codec::Avc444))
            );
            assert_eq!(
                in_effect.reason.to_string(),
                "the default for AVC444 on this platform"
            );

            let rgba = channel(GraphicsChoice::Avc420, ready(RgbaPictureDecoder), requested);
            assert_eq!(rgba.processor(), GraphicsProcessor::Upstream);
            assert!(owns_decoder(&rgba));
            let in_effect = rgba.picture_in_effect().expect("H.264 in force");
            assert_eq!(in_effect, cpu(PictureReason::RgbaOnly));
            assert_eq!(
                in_effect.reason.to_string(),
                "the decoder returns RGBA only"
            );
        }

        // Today's path asked for, no H.264, no decoder: no tap.
        let today = channel(
            GraphicsChoice::Avc420,
            ready(PatternPlanesDecoder),
            PictureOverride::Cpu,
        );
        assert_eq!(today.processor(), GraphicsProcessor::Upstream);
        assert!(owns_decoder(&today));
        assert_eq!(
            today.picture_in_effect(),
            Some(cpu(PictureReason::Requested))
        );
        let automatic = channel(
            GraphicsChoice::Automatic,
            Err(NotOffered::NotInstalled),
            PictureOverride::Convert,
        );
        assert_eq!(automatic.processor(), GraphicsProcessor::Upstream);
        assert_eq!(automatic.picture_in_effect(), None);
        let missing = channel(
            GraphicsChoice::Avc420,
            Err(NotOffered::NotInstalled),
            PictureOverride::Convert,
        );
        assert_eq!(missing.processor(), GraphicsProcessor::Upstream);
        assert_eq!(missing.picture_in_effect(), None, "Automatic in force");
    }

    use crate::rdp::h264::picture::{FrameStore, PictureChoice, PictureDecoder, PictureOutput};
    use std::sync::Weak;

    /// A hardware decoder of surfaces, which can switch to planes, that decodes
    /// nothing.
    struct FakeSurfaceDecoder {
        output: PictureOutput,
    }

    impl PictureDecoder for FakeSurfaceDecoder {
        fn decode(
            &mut self,
            _access_unit: &[u8],
        ) -> ironrdp_egfx::decode::DecoderResult<crate::renderer::picture::Picture> {
            Err(ironrdp_egfx::decode::DecoderError::msg("not decoding"))
        }

        fn name(&self) -> &str {
            "Surface decoder"
        }

        fn output(&self) -> PictureOutput {
            self.output
        }

        fn use_planes(&mut self) -> PictureOutput {
            self.output = PictureOutput::Planes;
            self.output
        }

        fn wait_until_ready(&mut self) -> bool {
            true
        }

        fn reset(&mut self) {}
    }

    // Spec rdp-h264-zero-copy, task 7.2: a hardware decoder the search made
    // is owned by the tap, whose surfaces go to the session's frame store
    // without a copy; the details say no copy. Where nothing can take them
    // (no frame store, or one that is gone), the decoder is asked for
    // planes at once and the pictures are converted on the CPU, saying why.
    #[test]
    fn the_tap_owns_a_hardware_decoder_and_sends_its_surfaces_without_a_copy() {
        use crate::rdp::h264::connection::graphics_in_force_with;
        use crate::rdp::h264::picture::{PictureOverride, PictureReason};
        use crate::renderer::display_path::{Path, RenderAdapter};
        use crate::renderer::picture::PicturePath;

        let conditions = PictureConditions {
            display: Path::Native,
            requested: PictureOverride::NoCopy,
            adapter: RenderAdapter::Unnamed,
            store: FrameStore::Present,
            ..PictureConditions::canvas()
        };
        let channel = |store: Option<Weak<SharedFrame>>| {
            let in_force = graphics_in_force_with(
                GraphicsChoice::Avc420,
                |_| {
                    Ok(Box::new(FakeSurfaceDecoder {
                        output: PictureOutput::Surfaces,
                    }))
                },
                || Err(NotOffered::NotInstalled),
                conditions,
            );
            super::GraphicsChannel::for_connection(
                in_force.codecs,
                in_force.decoder,
                in_force.picture,
                store,
            )
        };
        let decoder_output = |channel: &super::GraphicsChannel| match &channel.owner {
            super::DecoderOwner::Tap {
                decoder: Some(decoder),
                ..
            } => decoder.output(),
            _ => panic!("the tap owns the hardware decoder"),
        };
        let sends_to_store = |channel: &super::GraphicsChannel| match &channel.owner {
            super::DecoderOwner::Upstream(_) => false,
            super::DecoderOwner::Tap { store, .. } => store.is_some(),
        };

        let store = SharedFrame::new(u32::from(W), u32::from(H));
        let tap = channel(Some(Arc::downgrade(&store)));
        assert_eq!(tap.processor(), GraphicsProcessor::Tap);
        assert!(sends_to_store(&tap));
        assert_eq!(decoder_output(&tap), PictureOutput::Surfaces);
        let in_effect = tap.picture_in_effect().expect("H.264 in force");
        assert_eq!(
            in_effect,
            PictureChoice {
                path: PicturePath::NoCopy,
                reason: PictureReason::Requested,
            }
        );
        assert_eq!(
            in_effect.to_string(),
            "no copy (chosen with ONE_ONE_H264_PICTURE)"
        );

        let gone = {
            let dropped = SharedFrame::new(1, 1);
            let weak = Arc::downgrade(&dropped);
            drop(dropped);
            weak
        };
        for storeless in [channel(None), channel(Some(gone))] {
            assert_eq!(storeless.processor(), GraphicsProcessor::Tap);
            assert!(!sends_to_store(&storeless));
            assert_eq!(
                decoder_output(&storeless),
                PictureOutput::Planes,
                "asked for planes"
            );
            assert_eq!(
                storeless.picture_in_effect(),
                Some(PictureChoice {
                    path: PicturePath::CpuConversion,
                    reason: PictureReason::NoFrameStore,
                })
            );
        }
    }

    for_each_graphics_processor! {
    #[test]
    fn attach_to_connector_registers_the_drdynvc_static_channel(processor) {
        // The production seam (REQUIRED CHECKPOINT from the 9.1 review):
        // attempt_rdp_connection's connector carries the DRDYNVC static
        // channel after attach_to_connector, so the server's EGFX DVC
        // creation meets a registered processor.
        let config = crate::store::connections::ConnectionConfig {
            id: "egfx-attach".to_string(),
            name: "egfx-attach".to_string(),
            host: "127.0.0.1".to_string(),
            port: 3389,
            username: String::new(),
            domain: String::new(),
            color_accent: None,
            tags: vec![],
            display_width: Some(64),
            display_height: Some(64),
            font_smoothing: true,

            host_profile: Default::default(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            last_connected_at: None,
            mock: false,
            library_id: String::new(),
            folder_id: None,
        };
        let connector_config = crate::rdp::client::build_connector_config(&config, "", 64, 64);
        let mut connector = ironrdp_connector::ClientConnector::new(
            connector_config,
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        );

        assert!(
            connector
                .static_channels
                .get_by_type::<ironrdp_dvc::DrdynvcClient>()
                .is_none(),
            "pre-attach control: no DRDYNVC channel on the connector"
        );
        let policy = Arc::new(CodecErrorPolicy::new());
        crate::rdp::egfx::attach_to_connector(
            &mut connector,
            &policy,
            crate::rdp::egfx::GraphicsChannel::new(processor, policy.codecs(), None, None, None),
        );
        let drdynvc = connector
            .static_channels
            .get_by_type::<ironrdp_dvc::DrdynvcClient>()
            .and_then(|svc| svc.channel_processor_downcast_ref::<ironrdp_dvc::DrdynvcClient>())
            .expect("attach_to_connector lands the DRDYNVC static channel");
        assert_eq!(
            registered_graphics_processor(drdynvc),
            Some(processor),
            "the graphics channel is served by the processor asked for"
        );
    }
    }

    for_each_graphics_processor! {
    #[test]
    fn display_control_is_registered_and_waits_for_server_capabilities(processor) {
        use ironrdp_displaycontrol::pdu::{DisplayControlCapabilities, DisplayControlPdu};
        let (mut stage, mut image) = egfx_stage(processor);
        let mut pending = Some((800, 600));
        let (mut bare, _) = bare_stage();
        assert!(
            crate::rdp::session::encode_pending_resize(&mut pending, None, &mut bare).is_none()
        );
        assert_eq!(pending, Some((800, 600)));
        assert_eq!(stage.display_control_ready(), Some(false));
        assert!(
            crate::rdp::session::encode_pending_resize(&mut pending, None, &mut stage).is_none()
        );
        pending = Some((1024, 768)); // latest viewport replaces, rather than queues, the old one
        feed(
            &mut stage,
            &mut image,
            &DrdynvcServerPdu::Create(CreateRequestPdu::new(
                9,
                ironrdp_displaycontrol::CHANNEL_NAME.to_owned(),
            )),
        );
        assert_eq!(stage.display_control_ready(), Some(false));
        let caps = DisplayControlPdu::Caps(DisplayControlCapabilities::new(1, 8192, 8192).unwrap());
        feed(
            &mut stage,
            &mut image,
            &DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
                9,
                ironrdp_core::encode_vec(&caps).unwrap(),
            ))),
        );
        assert_eq!(stage.display_control_ready(), Some(true));
        let expected = stage.encode_resize(1024, 768, None, None).unwrap().unwrap();
        let encoded = crate::rdp::session::encode_pending_resize(&mut pending, None, &mut stage)
            .unwrap()
            .unwrap();
        assert_eq!(encoded, expected);
        assert!(pending.is_none());
        assert!(
            crate::rdp::session::encode_pending_resize(&mut pending, None, &mut stage).is_none()
        );
    }
    }

    for_each_graphics_processor! {
    #[test]
    fn egfx_dvc_creation_resolves_to_registered_graphics_pipeline(processor) {
        // Unwired control (pre-9.2 shape): no DRDYNVC SVC, no graphics DVC.
        let (mut bare, _bare_image) = bare_stage();
        assert!(
            bare.get_svc_processor::<ironrdp_dvc::DrdynvcClient>()
                .is_none(),
            "without the 9.2 wiring the stage carries no DRDYNVC static channel"
        );

        // Wired stage: the server's EGFX channel creation resolves to the
        // registered processor (typed accessor #1377): the upstream client,
        // or the tap in front of it.
        let (mut stage, mut image) = egfx_stage(processor);
        assert!(
            stage
                .get_svc_processor::<ironrdp_dvc::DrdynvcClient>()
                .is_some(),
            "the wired stage carries the DRDYNVC static channel"
        );
        {
            let drdynvc = stage
                .get_svc_processor::<ironrdp_dvc::DrdynvcClient>()
                .expect("drdynvc registered");
            assert_eq!(
                registered_graphics_processor(drdynvc),
                Some(processor),
                "the graphics pipeline DVC is pre-registered"
            );
            assert_eq!(
                open_graphics_channel_id(drdynvc),
                None,
                "before the server creates the channel there is no active processor"
            );
        }

        let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(
            GFX_DVC_CHANNEL_ID,
            CHANNEL_NAME.to_owned(),
        ));
        feed(&mut stage, &mut image, &create);

        let drdynvc = stage
            .get_svc_processor::<ironrdp_dvc::DrdynvcClient>()
            .expect("drdynvc registered");
        assert_eq!(
            open_graphics_channel_id(drdynvc),
            Some(GFX_DVC_CHANNEL_ID),
            "server EGFX channel creation resolves to the registered processor"
        );
    }
    }

    for_each_graphics_processor! {
    #[test]
    fn advertised_capabilities_are_the_codec_policy_set_without_avc(processor) {
        // The handler's advertisement IS the 9.1 codec policy â€” the exact
        // AVC-free set CodecPolicy pins (ClearCodec/Planar/Uncompressed/
        // RFX-Progressive selectable, no AVC variant).
        let handler = crate::rdp::egfx::DriftGfxHandler::new(Arc::new(CodecErrorPolicy::new()));
        assert_eq!(
            ironrdp_egfx::client::GraphicsPipelineHandler::capabilities(&handler),
            CodecPolicy::default().egfx_caps()
        );

        // Through the real client: channel creation on the wired stage
        // responds with the create response + caps advertise payload.
        let (mut stage, mut image) = egfx_stage(processor);
        let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(
            GFX_DVC_CHANNEL_ID,
            CHANNEL_NAME.to_owned(),
        ));
        let outputs = feed(&mut stage, &mut image, &create);
        let frames: Vec<&[u8]> = outputs
            .iter()
            .filter_map(|o| match o {
                ironrdp_session::ActiveStageOutput::ResponseFrame(f) => Some(f.as_slice()),
                _ => None,
            })
            .collect();
        assert!(
            frames.iter().any(|f| f.len() > 16),
            "channel creation responded with the caps advertise payload"
        );
    }
    }

    // Spec rdp-terminal-graphics requirement 3.1: the handler advertises the
    // sets of the connection's choice in force, from the same policy its
    // arrivals are judged by.
    #[test]
    fn the_handler_advertises_the_choice_in_force() {
        use crate::store::connections::GraphicsChoice;
        for choice in [
            GraphicsChoice::Automatic,
            GraphicsChoice::Avc420,
            GraphicsChoice::Avc444,
        ] {
            let codecs = CodecPolicy::new(choice);
            let handler =
                super::DriftGfxHandler::new(Arc::new(CodecErrorPolicy::for_codecs(codecs)));
            assert_eq!(
                ironrdp_egfx::client::GraphicsPipelineHandler::capabilities(&handler),
                codecs.egfx_caps(),
                "{choice:?}"
            );
        }
    }

    // Requirement 4.4: with RemoteFX there is no graphics pipeline for a
    // server to open; Display Control stays.
    for_each_graphics_processor! {
    #[test]
    fn remotefx_registers_no_graphics_pipeline(processor) {
        use crate::store::connections::GraphicsChoice;
        let policy = Arc::new(CodecErrorPolicy::for_codecs(CodecPolicy::new(
            GraphicsChoice::RemoteFx,
        )));
        let (mut stage, _image) = egfx_stage_with_policy(&policy, processor);
        let drdynvc = stage
            .get_svc_processor::<ironrdp_dvc::DrdynvcClient>()
            .expect("drdynvc registered");
        assert_eq!(registered_graphics_processor(drdynvc), None);
        assert!(
            drdynvc.has_registered_dvc::<ironrdp_displaycontrol::client::DisplayControlClient>()
        );
    }
    }

    /// One 64x64 RemoteFX tile whose coefficients are all zero (mid gray),
    /// as one frame of [MS-RDPRFX] 2.2.2.3 blocks; inside the graphics
    /// pipeline the header blocks may be left out.
    fn remotefx_gray_tile() -> Vec<u8> {
        use ironrdp_pdu::codecs::rfx::{
            Block, CodecChannel, EntropyAlgorithm, FrameBeginPdu, FrameEndPdu, Quant, RegionPdu,
            RfxRectangle, Tile, TileSetPdu,
        };

        let mut component = vec![0u8; 4096];
        let len =
            ironrdp_graphics::rlgr::encode(EntropyAlgorithm::Rlgr3, &[0; 4096], &mut component)
                .expect("zero coefficients encode");
        component.truncate(len);
        let tile = Tile {
            y_quant_index: 0,
            cb_quant_index: 0,
            cr_quant_index: 0,
            x: 0,
            y: 0,
            y_data: &component,
            cb_data: &component,
            cr_data: &component,
        };
        [
            Block::CodecChannel(CodecChannel::FrameBegin(FrameBeginPdu {
                index: 0,
                number_of_regions: 1,
            })),
            Block::CodecChannel(CodecChannel::Region(RegionPdu {
                rectangles: vec![RfxRectangle {
                    x: 0,
                    y: 0,
                    width: W,
                    height: H,
                }],
            })),
            Block::CodecChannel(CodecChannel::TileSet(TileSetPdu {
                entropy_algorithm: EntropyAlgorithm::Rlgr3,
                quants: vec![Quant::default()],
                tiles: vec![tile],
            })),
            Block::CodecChannel(CodecChannel::FrameEnd(FrameEndPdu)),
        ]
        .iter()
        .flat_map(|block| encode_vec(block).expect("RemoteFX block encodes"))
        .collect()
    }

    // Requirement 8.1: a RemoteFX update (codec 0x3) inside the graphics
    // pipeline is decoded by upstream and reaches the session image; the
    // codec policy counts it as a decoded frame, not an unsupported codec.
    for_each_graphics_processor! {
    #[test]
    fn remotefx_inside_the_graphics_pipeline_reaches_the_image(processor) {
        let policy = Arc::new(CodecErrorPolicy::new());
        let (mut stage, mut image) = egfx_stage_with_policy(&policy, processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        let regions = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            1,
            wire_pdu(Codec1Type::RemoteFx, remotefx_gray_tile()),
        );

        assert_eq!(policy.terminal_error(), None);
        assert_eq!(dropped_updates(&mut stage), 0, "the tile decodes");
        assert!(policy.take_graphics_activity().bitmap_delivered);
        assert_eq!(policy.observation().codecs, ["remotefx"]);
        assert!(!regions.is_empty(), "the frame reaches the session output");
        let (pixels, _) = image.data().as_chunks::<4>();
        let gray = pixels[0];
        assert!(
            gray[0] == gray[1]
                && gray[1] == gray[2]
                && gray[3] == 255
                && (100..=156).contains(&gray[0]),
            "mid gray: {gray:?}"
        );
        assert!(
            pixels.iter().all(|p| *p == gray),
            "the whole tile is one gray"
        );
    }
    }

    // ------------------------------------------------------------------
    // Spec rdp-terminal-graphics task 8: the connection's H.264 decoder
    // ------------------------------------------------------------------

    use crate::rdp::h264::connection::{
        GraphicsInForce, NotOffered, ReadyDecoder, graphics_in_force,
    };
    use crate::rdp::h264::picture::PictureConditions;
    use crate::store::connections::GraphicsChoice;
    use ironrdp_egfx::decode::{
        DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame,
    };

    /// Stands in for a decoder on the RGBA path only: every picture is
    /// `expected_rgba(W, H)`. The tap cannot own it.
    struct RgbaPictureDecoder;

    impl H264Decoder for RgbaPictureDecoder {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Ok(DecodedFrame::new(
                expected_rgba(W, H),
                u32::from(W),
                u32::from(H),
            ))
        }
    }

    /// Stands in for Cisco's decoder on the planes path AVC444 needs: every
    /// picture is a flat gray (Y 180, no chroma).
    struct GrayPlanesDecoder;

    impl H264Decoder for GrayPlanesDecoder {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("planes only"))
        }

        fn decode_yuv420(&mut self, _data: &[u8]) -> DecoderResult<Yuv420Frame> {
            let (w, h) = (usize::from(W), usize::from(H));
            Yuv420Frame::new(
                W,
                H,
                vec![180; w * h],
                w,
                vec![128; w * h / 4],
                vec![128; w * h / 4],
                w / 2,
            )
        }

        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    /// A `W` x `H` picture whose every sample differs by place.
    fn pattern_planes() -> Yuv420Frame {
        let (w, h) = (usize::from(W), usize::from(H));
        let plane = |len: usize, step: usize| -> Vec<u8> {
            (0..len).map(|i| ((i * step + 17) % 256) as u8).collect()
        };
        Yuv420Frame::new(
            W,
            H,
            plane(w * h, 3),
            w,
            plane(w * h / 4, 5),
            plane(w * h / 4, 11),
            w / 2,
        )
        .expect("valid planes")
    }

    /// Stands in for Cisco's decoder: every picture is [`pattern_planes`],
    /// which upstream converts to [`pattern_rgba`].
    struct PatternPlanesDecoder;

    impl H264Decoder for PatternPlanesDecoder {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("planes only"))
        }

        fn decode_yuv420(&mut self, _data: &[u8]) -> DecoderResult<Yuv420Frame> {
            Ok(pattern_planes())
        }

        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    /// The image of a whole-surface [`PatternPlanesDecoder`] picture.
    fn pattern_rgba() -> Vec<u8> {
        pattern_planes().to_rgba().data().to_vec()
    }

    fn ready(decoder: impl H264Decoder + 'static) -> Result<ReadyDecoder, NotOffered> {
        Ok(ReadyDecoder {
            name: "Test decoder".into(),
            decoder: Box::new(decoder),
        })
    }

    fn policy_of(in_force: &GraphicsInForce) -> Arc<CodecErrorPolicy> {
        Arc::new(CodecErrorPolicy::for_codecs(in_force.codecs).with_h264(in_force.h264.as_ref()))
    }

    /// The graphics channel of a connection whose graphics are `in_force`
    /// when `processor` is asked to serve it.
    fn channel_in_force(
        in_force: GraphicsInForce,
        processor: GraphicsProcessor,
    ) -> super::GraphicsChannel {
        super::GraphicsChannel::new(
            processor,
            in_force.codecs,
            in_force.decoder,
            in_force.picture,
            None,
        )
    }

    /// The wired stage of a connection whose graphics are `in_force`, as
    /// `attempt_rdp_connection_with_share` builds it.
    fn stage_in_force(
        in_force: GraphicsInForce,
        processor: GraphicsProcessor,
    ) -> (Wired, DecodedImage, Arc<CodecErrorPolicy>) {
        let policy = policy_of(&in_force);
        let mut connection_result = crate::rdp::baseline::synthetic_connection_result(W, H);
        super::attach_to_stage_channels_with(
            &mut connection_result.static_channels,
            DRDYNVC_CHANNEL_ID,
            &policy,
            channel_in_force(in_force, processor),
        );
        let stage = crate::rdp::client::active_stage_from_connection_result(connection_result);
        (
            Wired::new(stage),
            DecodedImage::new(SessionPixelFormat::RgbA32, W, H),
            policy,
        )
    }

    /// What the graphics channel of `in_force`, `processor` asked to serve
    /// it, advertises when it opens.
    fn advertised(
        in_force: GraphicsInForce,
        processor: GraphicsProcessor,
    ) -> Vec<ironrdp_egfx::pdu::CapabilitySet> {
        use ironrdp_core::ReadCursor;
        use ironrdp_dvc::DvcProcessor;
        let policy = policy_of(&in_force);
        let messages = match channel_in_force(in_force, processor).owner {
            super::DecoderOwner::Upstream(decoder) => {
                super::graphics_pipeline(&policy, decoder).start(GFX_DVC_CHANNEL_ID)
            }
            super::DecoderOwner::Tap { decoder, .. } => GfxTap::new(
                |codec| Box::new(super::DriftGfxHandler::behind_tap(policy, codec)),
                decoder,
                None,
            )
            .start(GFX_DVC_CHANNEL_ID),
        };
        let mut sets = Vec::new();
        for message in messages.expect("start") {
            let mut buf = WriteBuf::new();
            encode_buf(message.as_ref(), &mut buf).expect("advertise encodes");
            let mut cursor = ReadCursor::new(buf.filled());
            if let GfxPdu::CapabilitiesAdvertise(advertise) =
                ironrdp_pdu::decode_cursor::<GfxPdu>(&mut cursor).expect("advertise decodes")
            {
                sets.extend(advertise.0.iter().filter_map(|raw| raw.parsed().unwrap()));
            }
        }
        sets
    }

    // Requirement 4.3: with a ready decoder the pipeline advertises the H.264
    // sets of the host's value; without one, exactly Automatic's sets (not
    // upstream's V8-only fallback).
    for_each_graphics_processor! {
    #[test]
    fn a_ready_decoder_advertises_h264_and_a_missing_one_advertises_automatic(processor) {
        let avc444 = advertised(
            graphics_in_force(
                GraphicsChoice::Avc444,
                || ready(GrayPlanesDecoder),
                PictureConditions::canvas(),
            ),
            processor,
        );
        assert_eq!(avc444, CodecPolicy::new(GraphicsChoice::Avc444).egfx_caps());
        assert!(
            avc444.contains(&ironrdp_egfx::pdu::CapabilitySet::V10_7 {
                flags: ironrdp_egfx::pdu::CapabilitiesV107Flags::SMALL_CACHE,
            }),
            "10.7 without AVC_DISABLED offers AVC444: {avc444:?}"
        );

        // An RGBA-only decoder stays with the upstream client; one with
        // planes goes to the tap when the tap serves the channel.
        for decoder in [
            ready(RgbaPictureDecoder),
            ready(PatternPlanesDecoder),
        ] {
            let avc420 = advertised(
                graphics_in_force(
                    GraphicsChoice::Avc420,
                    || decoder,
                    PictureConditions::canvas(),
                ),
                processor,
            );
            assert_eq!(avc420, CodecPolicy::new(GraphicsChoice::Avc420).egfx_caps());
        }

        for reason in [
            NotOffered::NotInstalled,
            NotOffered::Mismatch,
            NotOffered::Unavailable,
            NotOffered::LoadFailed("no".into()),
        ] {
            for host in [GraphicsChoice::Avc420, GraphicsChoice::Avc444] {
                let reason = reason.clone();
                assert_eq!(
                    advertised(
                        graphics_in_force(host, || Err(reason), PictureConditions::canvas()),
                        processor,
                    ),
                    CodecPolicy::new(GraphicsChoice::Automatic).egfx_caps(),
                    "{host:?}"
                );
            }
        }
    }
    }

    // Requirements 4.7 and 5.1: AVC420 frames decoded by the connection's
    // decoder reach the session image, and the details name the codec and
    // the decoder. Behind the tap, the tap owns the decoder (spec
    // rdp-h264-zero-copy, task 2.4).
    for_each_graphics_processor! {
    #[test]
    fn avc420_frames_decoded_by_the_connections_decoder_reach_the_image(processor) {
        let in_force = graphics_in_force(
            GraphicsChoice::Avc420,
            || ready(PatternPlanesDecoder),
            PictureConditions::canvas(),
        );
        assert_eq!(
            channel_in_force(
                graphics_in_force(
                    GraphicsChoice::Avc420,
                    || ready(PatternPlanesDecoder),
                    PictureConditions::canvas(),
                ),
                processor,
            )
            .processor(),
            processor,
            "the processor asked for owns the decoder"
        );
        let (mut stage, mut image, policy) = stage_in_force(in_force, processor);
        let mut compressor = Compressor::new();
        open_graphics_channel_confirming(
            &mut stage,
            &mut image,
            &mut compressor,
            &ironrdp_egfx::pdu::CapabilitySet::V8_1 {
                flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED
                    | ironrdp_egfx::pdu::CapabilitiesV81Flags::SMALL_CACHE,
            },
        );

        let stream = ironrdp_egfx::pdu::encode_avc420_bitmap_stream(
            &[ironrdp_egfx::pdu::Avc420Region::full_frame(W, H, 22)],
            &[0, 0, 0, 1, 0x65],
        );
        let regions = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            1,
            wire_pdu(Codec1Type::Avc420, stream),
        );

        assert_eq!(policy.terminal_error(), None);
        assert_eq!(dropped_updates(&mut stage), 0, "the picture decodes");
        assert!(!regions.is_empty(), "the frame reaches the session output");
        assert_eq!(image.data(), pattern_rgba().as_slice());
        let observation = policy.observation();
        assert_eq!(observation.codecs, ["avc420"]);
        assert_eq!(observation.choice, Some(GraphicsChoice::Avc420));
        assert_eq!(observation.decoder.as_deref(), Some("Test decoder"));
        assert_eq!(observation.h264_not_offered, None);
    }
    }

    // A decoder that returns RGBA only stays with the upstream client, also
    // when the tap is asked to serve the channel (spec rdp-h264-zero-copy,
    // task 2.4), and the pictures it paints reach the session image.
    #[test]
    fn avc420_frames_of_an_rgba_only_decoder_reach_the_image_through_the_upstream_client() {
        let in_force = || {
            graphics_in_force(
                GraphicsChoice::Avc420,
                || ready(RgbaPictureDecoder),
                PictureConditions::canvas(),
            )
        };
        assert_eq!(
            channel_in_force(in_force(), GraphicsProcessor::Tap).processor(),
            GraphicsProcessor::Upstream,
            "the tap owns only decoders with planes"
        );
        let (mut stage, mut image, policy) =
            stage_in_force(in_force(), GraphicsProcessor::Upstream);
        let mut compressor = Compressor::new();
        open_graphics_channel_confirming(
            &mut stage,
            &mut image,
            &mut compressor,
            &ironrdp_egfx::pdu::CapabilitySet::V8_1 {
                flags: ironrdp_egfx::pdu::CapabilitiesV81Flags::AVC420_ENABLED
                    | ironrdp_egfx::pdu::CapabilitiesV81Flags::SMALL_CACHE,
            },
        );

        let stream = ironrdp_egfx::pdu::encode_avc420_bitmap_stream(
            &[ironrdp_egfx::pdu::Avc420Region::full_frame(W, H, 22)],
            &[0, 0, 0, 1, 0x65],
        );
        let regions = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            1,
            wire_pdu(Codec1Type::Avc420, stream),
        );

        assert_eq!(policy.terminal_error(), None);
        assert_eq!(dropped_updates(&mut stage), 0, "the picture decodes");
        assert!(!regions.is_empty(), "the frame reaches the session output");
        assert_eq!(image.data(), expected_rgba(W, H).as_slice());
        assert_eq!(policy.observation().codecs, ["avc420"]);
    }

    // AVC444 needs a decoder returning planes: its frames reach the image too.
    for_each_graphics_processor! {
    #[test]
    fn avc444_frames_decoded_from_planes_reach_the_image(processor) {
        use ironrdp_egfx::pdu::{Avc420BitmapStream, Avc444BitmapStream, Encoding};
        let (mut stage, mut image, policy) = stage_in_force(
            graphics_in_force(
                GraphicsChoice::Avc444,
                || ready(GrayPlanesDecoder),
                PictureConditions::canvas(),
            ),
            processor,
        );
        let mut compressor = Compressor::new();
        open_graphics_channel_confirming(
            &mut stage,
            &mut image,
            &mut compressor,
            &ironrdp_egfx::pdu::CapabilitySet::V10_7 {
                flags: ironrdp_egfx::pdu::CapabilitiesV107Flags::SMALL_CACHE,
            },
        );

        let main_view = Avc444BitmapStream {
            encoding: Encoding::LUMA,
            stream1: Avc420BitmapStream {
                rectangles: vec![full_rect(W, H)],
                quant_qual_vals: vec![ironrdp_egfx::pdu::QuantQuality {
                    quantization_parameter: 22,
                    progressive: false,
                    quality: 100,
                }],
                data: &[0, 0, 0, 1, 0x65],
            },
            stream2: None,
        };
        let regions = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            1,
            wire_pdu(Codec1Type::Avc444, encode_vec(&main_view).unwrap()),
        );

        assert_eq!(policy.terminal_error(), None);
        assert_eq!(dropped_updates(&mut stage), 0, "the views decode");
        assert!(!regions.is_empty(), "the frame reaches the session output");
        assert_eq!(policy.observation().codecs, ["avc444"]);
        let (pixels, _) = image.data().as_chunks::<4>();
        assert!(
            pixels.iter().all(|p| p[0] == p[1]
                && p[1] == p[2]
                && p[3] == 255
                && (179..=181).contains(&p[0])),
            "the gray picture: {:?}",
            pixels[0]
        );
    }
    }

    #[test]
    fn graphics_observation_distinguishes_wire_progressive_from_decoded_uncompressed() {
        use ironrdp_egfx::client::GraphicsPipelineHandler;
        let policy = Arc::new(CodecErrorPolicy::new());
        let mut handler = super::DriftGfxHandler::new(policy.clone());
        let _ = handler.capabilities();
        assert!(
            policy.observation().channels.is_empty(),
            "advertisement is not observation"
        );
        assert!(policy.observation().codecs.is_empty());
        handler.on_capabilities_confirmed(&CodecPolicy::default().egfx_caps()[0]);
        assert_eq!(policy.observation().channels, ["egfx"]);
        assert!(
            policy.observation().codecs.is_empty(),
            "EGFX alone is not ClearCodec"
        );
        handler.on_wire_to_surface2(&ironrdp_egfx::pdu::WireToSurface2Pdu {
            surface_id: 1,
            codec_id: ironrdp_egfx::pdu::Codec2Type::RemoteFxProgressive,
            codec_context_id: 7,
            pixel_format: ironrdp_egfx::pdu::PixelFormat::XRgb,
            bitmap_data: vec![],
        });
        policy.note_bitmap_delivered(Codec1Type::Uncompressed);
        assert_eq!(
            policy.observation().codecs,
            ["rfx-progressive"],
            "decoded tile tag is not raw wire encoding"
        );
        policy.note_bitmap_delivered(Codec1Type::ClearCodec);
        policy.note_bitmap_delivered(Codec1Type::Planar);
        policy.note_bitmap_delivered(Codec1Type::ClearCodec);
        assert_eq!(
            policy.observation().codecs,
            ["rfx-progressive", "clearcodec", "planar"]
        );
        assert_eq!(
            CodecErrorPolicy::new().observation(),
            crate::rdp::codec_policy::GraphicsObservation {
                choice: Some(crate::store::connections::GraphicsChoice::Automatic),
                ..Default::default()
            },
            "new connection resets observations; only the choice in force is known"
        );
    }

    // ------------------------------------------------------------------
    // (b) ClearCodec fixture -> handler drain -> SharedFrame + packets
    // ------------------------------------------------------------------

    for_each_graphics_processor! {
    #[test]
    fn clearcodec_frames_reach_shared_frame_and_packets_with_matching_pixels(processor) {
        let (mut stage, mut image) = egfx_stage(processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        // Frame 1: full-surface ClearCodec gradient. The initial
        // ResetGraphics widened this to a full refresh.
        let expected = expected_rgba(W, H);
        let wire = wire_pdu(
            Codec1Type::ClearCodec,
            clearcodec_payload(&rgba_to_bgra(&expected), W, H),
        );
        let regions = feed_frame(&mut stage, &mut image, &mut compressor, 1, wire);
        assert_eq!(
            regions,
            vec![full_inclusive_rect(W, H)],
            "first frame after the initial reset is a full-surface region"
        );
        assert_eq!(image.data(), expected.as_slice());

        // The existing frame paths: SharedFrame (GPU feed) + kind-2 packet.
        let sf = SharedFrame::new(u32::from(W), u32::from(H));
        sync_shared_frame(&sf, &image, &regions);
        let mut scratch = Vec::new();
        let packet = encode_image_update_packet(&image, &regions, &mut scratch);
        let parsed = parse_packet(&packet);
        assert_eq!(parsed.kind, PACKET_KIND_DIRTY_RECTS);
        assert_eq!((parsed.width, parsed.height), (W, H));
        assert_eq!(parsed.rects, vec![(0, 0, W, H)]);
        assert_eq!(parsed.pixels, expected);

        // Frame 2: 32x32 ClearCodec sub-rect (glyph-cache path: <= 1024 px).
        let sub = solid_rgba(32, 32, [9, 130, 240]);
        let sub_wire = sub_rect_wire_pdu(
            Codec1Type::ClearCodec,
            clearcodec_payload(&rgba_to_bgra(&sub), 32, 32),
            16,
            16,
            32,
            32,
        );
        let regions2 = feed_frame(&mut stage, &mut image, &mut compressor, 2, sub_wire);
        assert_eq!(
            regions2,
            vec![InclusiveRectangle {
                left: 16,
                top: 16,
                right: 47,
                bottom: 47
            }]
        );
        let mut expected2 = expected.clone();
        for y in 16..48 {
            for x in 16..48 {
                let idx = ((y as usize) * W as usize + x as usize) * 4;
                expected2[idx..idx + 4].copy_from_slice(&[9, 130, 240, 255]);
            }
        }
        assert_eq!(image.data(), expected2.as_slice());

        // Frame 3: identical sub-rect â€” a glyph-cache HIT must decode to the
        // same pixels (no dropped/corrupted update).
        let sub_wire_repeat = sub_rect_wire_pdu(
            Codec1Type::ClearCodec,
            clearcodec_payload(&rgba_to_bgra(&sub), 32, 32),
            16,
            16,
            32,
            32,
        );
        let regions3 = feed_frame(&mut stage, &mut image, &mut compressor, 3, sub_wire_repeat);
        assert_eq!(regions3.len(), 1);
        assert_eq!(image.data(), expected2.as_slice());
    }
    }

    // ------------------------------------------------------------------
    // (c) Allowed alternate codecs
    // ------------------------------------------------------------------

    for_each_graphics_processor! {
    #[test]
    fn planar_frames_decode_to_matching_pixels_rle_and_non_rle(processor) {
        let (mut stage, mut image) = egfx_stage(processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        // Non-RLE planar.
        let expected = expected_rgba(W, H);
        let wire = wire_pdu(Codec1Type::Planar, planar_payload(&expected, W, H, false));
        let regions = feed_frame(&mut stage, &mut image, &mut compressor, 1, wire);
        assert_eq!(regions, vec![full_inclusive_rect(W, H)]);
        assert_eq!(image.data(), expected.as_slice());

        // RLE planar with the second pattern.
        let expected2 = expected_rgba_after_resize(W, H);
        let wire2 = wire_pdu(Codec1Type::Planar, planar_payload(&expected2, W, H, true));
        let regions2 = feed_frame(&mut stage, &mut image, &mut compressor, 2, wire2);
        assert_eq!(regions2.len(), 1);
        assert_eq!(image.data(), expected2.as_slice());
    }
    }

    for_each_graphics_processor! {
    #[test]
    fn uncompressed_frames_decode_to_matching_pixels(processor) {
        let (mut stage, mut image) = egfx_stage(processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        let expected = expected_rgba(W, H);
        let wire = wire_pdu(Codec1Type::Uncompressed, uncompressed_payload(&expected));
        let regions = feed_frame(&mut stage, &mut image, &mut compressor, 1, wire);
        assert_eq!(regions, vec![full_inclusive_rect(W, H)]);
        assert_eq!(image.data(), expected.as_slice());
    }
    }

    // ------------------------------------------------------------------
    // (d) Surface reset / resize
    // ------------------------------------------------------------------

    for_each_graphics_processor! {
    #[test]
    fn reset_graphics_resizes_image_and_full_refreshes_shared_frame(processor) {
        let (mut stage, mut image) = egfx_stage(processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        // Initial full frame at 64x64.
        let expected = expected_rgba(W, H);
        let wire = wire_pdu(
            Codec1Type::ClearCodec,
            clearcodec_payload(&rgba_to_bgra(&expected), W, H),
        );
        let regions = feed_frame(&mut stage, &mut image, &mut compressor, 1, wire);
        let sf = SharedFrame::new(u32::from(W), u32::from(H));
        sync_shared_frame(&sf, &image, &regions);
        assert_eq!(image.width(), W);
        assert_eq!(image.height(), H);

        // Server resets the graphics output to 96x64 (e.g. after a resize).
        feed(
            &mut stage,
            &mut image,
            &gfx_data(&reset_pdu(96, 64), &mut compressor),
        );
        feed(
            &mut stage,
            &mut image,
            &gfx_data(&create_surface_pdu(96, 64), &mut compressor),
        );
        feed(
            &mut stage,
            &mut image,
            &gfx_data(&map_surface_pdu(), &mut compressor),
        );
        assert_eq!(image.width(), 96, "ResetGraphics resized the decoded image");
        assert_eq!(image.height(), 64);

        // Next frame at the new size is widened to a full-surface refresh.
        let expected2 = expected_rgba_after_resize(96, 64);
        let wire2 = WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::ClearCodec,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: full_rect(96, 64),
            bitmap_data: clearcodec_payload(&rgba_to_bgra(&expected2), 96, 64),
        };
        let regions2 = feed_frame(&mut stage, &mut image, &mut compressor, 2, wire2);
        assert_eq!(regions2, vec![full_inclusive_rect(96, 64)]);
        assert_eq!(image.data(), expected2.as_slice());

        // The 9.2 loop adaptation resizes the SharedFrame and repaints in
        // full; the packet carries the new surface dimensions.
        sync_shared_frame(&sf, &image, &regions2);
        let snapshot = sf.publish().expect("dirty after sync");
        assert_eq!(snapshot.width, 96);
        assert_eq!(snapshot.height, 64);
        assert_eq!(snapshot.data, expected2);

        let mut scratch = Vec::new();
        let packet = encode_image_update_packet(&image, &regions2, &mut scratch);
        let parsed = parse_packet(&packet);
        assert_eq!(parsed.kind, PACKET_KIND_DIRTY_RECTS);
        assert_eq!((parsed.width, parsed.height), (96, 64));
        assert_eq!(parsed.rects, vec![(0, 0, 96, 64)]);
        assert_eq!(parsed.pixels, expected2);
    }
    }

    // ------------------------------------------------------------------
    // (d-batch) Task 9.4: one drained batch's regions merge into ONE
    // bounding kind-2 rect whose pixels come complete from the composited
    // framebuffer (design L316; Reqs 4.1/4.4/9.8).
    // ------------------------------------------------------------------

    /// Overlay a solid block onto a full RGBA surface buffer.
    fn overlay_solid(
        full: &mut [u8],
        surface_w: u16,
        left: u16,
        top: u16,
        w: u16,
        h: u16,
        value: [u8; 3],
    ) {
        for y in top..top + h {
            for x in left..left + w {
                let idx = (usize::from(y) * usize::from(surface_w) + usize::from(x)) * 4;
                full[idx..idx + 4].copy_from_slice(&[value[0], value[1], value[2], 255]);
            }
        }
    }

    /// Extract one rect's packed RGBA rows from a full RGBA surface
    /// buffer â€” the byte-exact expectation for the packet payload.
    fn extract_rect_pixels(full: &[u8], surface_w: u16, rect: &InclusiveRectangle) -> Vec<u8> {
        use ironrdp_pdu::geometry::Rectangle as _;
        let row = usize::from(rect.width()) * 4;
        let mut out = Vec::with_capacity(row * usize::from(rect.height()));
        for y in rect.top..=rect.bottom {
            let start = (usize::from(y) * usize::from(surface_w) + usize::from(rect.left)) * 4;
            out.extend_from_slice(&full[start..start + row]);
        }
        out
    }

    for_each_graphics_processor! {
    /// DISJOINT dirty regions inside ONE drained update batch: a single
    /// kind-2 packet carries the merged bounding rectangle, and its
    /// payload holds the complete pixels of that rect â€” including the
    /// unchanged pixels between the two regions, copied from the
    /// composited framebuffer (they are composited there already, so
    /// nothing accumulated is lost; Req 9.8).
    ///
    /// The batch shape (two GraphicsUpdate regions from one processed
    /// PDU batch) mirrors upstream's pointer-plus-bitmap combination; the
    /// planning and packet construction below are the production calls
    /// the session drain makes (`frame_batch::plan_batch` +
    /// `encode_image_update_packet` with the single merged rect).
    #[test]
    fn batched_disjoint_regions_emit_one_bounding_kind2_packet_with_complete_pixels(processor) {
        let (mut stage, mut image) = egfx_stage(processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        let base = expected_rgba(W, H);
        let regions1 = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            1,
            wire_pdu(
                Codec1Type::ClearCodec,
                clearcodec_payload(&rgba_to_bgra(&base), W, H),
            ),
        );
        assert_eq!(regions1, vec![full_inclusive_rect(W, H)]);

        // Two disjoint sub-rect frames; their regions land in ONE drained
        // batch (collected like the drain loop collects a batch).
        let color_a: [u8; 3] = [9, 130, 240];
        let color_b: [u8; 3] = [240, 9, 130];
        let regions2 = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            2,
            sub_rect_wire_pdu(
                Codec1Type::ClearCodec,
                clearcodec_payload(&rgba_to_bgra(&solid_rgba(16, 16, color_a)), 16, 16),
                8,
                8,
                16,
                16,
            ),
        );
        let regions3 = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            3,
            sub_rect_wire_pdu(
                Codec1Type::ClearCodec,
                clearcodec_payload(&rgba_to_bgra(&solid_rgba(16, 16, color_b)), 16, 16),
                40,
                48,
                16,
                16,
            ),
        );
        assert_eq!(regions2.len(), 1);
        assert_eq!(regions3.len(), 1);

        let mut batch = regions2;
        batch.extend(regions3);
        let plan = frame_batch::plan_batch(&batch, (W, H), Some((W, H)))
            .expect("disjoint regions in one batch plan");
        assert!(
            !plan.full_refresh,
            "partial disjoint damage on a delivered surface stays kind 2"
        );
        assert_eq!(
            plan.rect,
            InclusiveRectangle {
                left: 8,
                top: 8,
                right: 55,
                bottom: 63
            },
            "bounding rectangle spans both disjoint regions"
        );

        // The composited framebuffer holds base + A + B.
        let mut composite = base.clone();
        overlay_solid(&mut composite, W, 8, 8, 16, 16, color_a);
        overlay_solid(&mut composite, W, 40, 48, 16, 16, color_b);
        assert_eq!(image.data(), composite.as_slice());

        // One kind-2 packet with ONE rect; unchanged pixels inside the
        // bounds (between the two regions) are present from the
        // framebuffer.
        let bounding = plan.rect;
        let mut scratch = Vec::new();
        let packet =
            encode_image_update_packet(&image, std::slice::from_ref(&bounding), &mut scratch);
        let parsed = parse_packet(&packet);
        assert_eq!(parsed.kind, PACKET_KIND_DIRTY_RECTS);
        assert_eq!((parsed.width, parsed.height), (W, H));
        assert_eq!(parsed.rects, vec![(8, 8, 48, 56)]);
        assert_eq!(parsed.pixels, extract_rect_pixels(&composite, W, &bounding));

        // SharedFrame follows the production delivery sequence â€” the
        // initial full frame, then the merged batch rect â€” and ends
        // holding the complete composited image.
        let sf = SharedFrame::new(u32::from(W), u32::from(H));
        sync_shared_frame(&sf, &image, &regions1);
        sync_shared_frame(&sf, &image, &[bounding]);
        let snapshot = sf.publish().expect("dirty after sync");
        assert_eq!(snapshot.data, composite);
    }
    }

    for_each_graphics_processor! {
    /// OVERLAPPING dirty regions inside one drained batch: the union is
    /// correct and the payload carries each pixel's FINAL composited
    /// value exactly once â€” no double-apply artifacts.
    #[test]
    fn batched_overlapping_regions_union_once_with_final_pixels(processor) {
        let (mut stage, mut image) = egfx_stage(processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        let base = expected_rgba(W, H);
        let regions1 = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            1,
            wire_pdu(
                Codec1Type::ClearCodec,
                clearcodec_payload(&rgba_to_bgra(&base), W, H),
            ),
        );

        // B overlaps A's bottom-right corner (32..=47 x 32..=47).
        let color_a: [u8; 3] = [9, 130, 240];
        let color_b: [u8; 3] = [240, 9, 130];
        let regions2 = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            2,
            sub_rect_wire_pdu(
                Codec1Type::ClearCodec,
                clearcodec_payload(&rgba_to_bgra(&solid_rgba(32, 32, color_a)), 32, 32),
                16,
                16,
                32,
                32,
            ),
        );
        let regions3 = feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            3,
            sub_rect_wire_pdu(
                Codec1Type::ClearCodec,
                clearcodec_payload(&rgba_to_bgra(&solid_rgba(16, 16, color_b)), 16, 16),
                32,
                32,
                16,
                16,
            ),
        );

        let mut batch = regions2;
        batch.extend(regions3);
        let plan = frame_batch::plan_batch(&batch, (W, H), Some((W, H)))
            .expect("overlapping regions in one batch plan");
        assert!(!plan.full_refresh);
        assert_eq!(
            plan.rect,
            InclusiveRectangle {
                left: 16,
                top: 16,
                right: 47,
                bottom: 47
            }
        );

        let mut composite = base.clone();
        overlay_solid(&mut composite, W, 16, 16, 32, 32, color_a);
        overlay_solid(&mut composite, W, 32, 32, 16, 16, color_b);
        assert_eq!(image.data(), composite.as_slice());

        let mut scratch = Vec::new();
        let packet =
            encode_image_update_packet(&image, std::slice::from_ref(&plan.rect), &mut scratch);
        let parsed = parse_packet(&packet);
        assert_eq!(parsed.kind, PACKET_KIND_DIRTY_RECTS);
        assert_eq!(parsed.rects, vec![(16, 16, 32, 32)]);
        assert_eq!(
            parsed.pixels,
            extract_rect_pixels(&composite, W, &plan.rect)
        );

        // SharedFrame follows the production delivery sequence â€” the
        // initial full frame, then the merged batch rect â€” and ends
        // holding the complete composited image.
        let sf = SharedFrame::new(u32::from(W), u32::from(H));
        sync_shared_frame(&sf, &image, &regions1);
        sync_shared_frame(&sf, &image, &[plan.rect]);
        let snapshot = sf.publish().expect("dirty after sync");
        assert_eq!(snapshot.data, composite);
    }
    }

    // ------------------------------------------------------------------
    // (e) GPU feed â€” SharedFrame publish() is exactly what GpuRenderer
    //     uploads to the wgpu texture (renderer/gpu.rs render()).
    // ------------------------------------------------------------------

    for_each_graphics_processor! {
    #[test]
    fn composited_output_publishes_to_shared_frame_snapshot_for_gpu_feed(processor) {
        let (mut stage, mut image) = egfx_stage(processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        let expected = expected_rgba(W, H);
        let wire = wire_pdu(
            Codec1Type::ClearCodec,
            clearcodec_payload(&rgba_to_bgra(&expected), W, H),
        );
        let regions = feed_frame(&mut stage, &mut image, &mut compressor, 1, wire);

        let sf = SharedFrame::new(u32::from(W), u32::from(H));
        sync_shared_frame(&sf, &image, &regions);
        let snapshot = sf.publish().expect("dirty after the EGFX frame sync");
        assert_eq!(snapshot.width, u32::from(W));
        assert_eq!(snapshot.height, u32::from(H));
        assert_eq!(
            snapshot.data, expected,
            "the GPU texture upload source matches the decoded ClearCodec pixels"
        );
    }
    }

    // ------------------------------------------------------------------
    // (f) Kinds: EGFX-sourced packets are exclusively kind 1/2 (no H.264
    //     transport â€” Req 9.4). Existing pins freeze kind values; this test
    //     pins the EGFX route's emission set.
    // ------------------------------------------------------------------

    for_each_graphics_processor! {
    #[test]
    fn egfx_route_emits_only_bitmap_packet_kinds(processor) {
        let (mut stage, mut image) = egfx_stage(processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        let expected = expected_rgba(W, H);
        let wire = wire_pdu(
            Codec1Type::ClearCodec,
            clearcodec_payload(&rgba_to_bgra(&expected), W, H),
        );
        let regions = feed_frame(&mut stage, &mut image, &mut compressor, 1, wire);

        let mut scratch = Vec::new();
        let packet = encode_image_update_packet(&image, &regions, &mut scratch);
        let kind = packet[0];
        assert!(
            kind == PACKET_KIND_FULL_FRAME || kind == PACKET_KIND_DIRTY_RECTS,
            "EGFX-sourced packets must be bitmap packets (kind 1/2), got {kind}"
        );
        assert_ne!(kind, 3, "no H.264 transport packet may be produced");
    }
    }

    // ------------------------------------------------------------------
    // (g) Task 9.3 (Req 9.6/9.7): terminal codec/decode error policy at
    //     the wired-stage level â€” the dependency-spike observables
    //     (on_unhandled_pdu pre-decode forward, dropped_updates counter)
    //     drive the shared CodecErrorPolicy.
    // ------------------------------------------------------------------

    /// The upstream `dropped_updates` counter of the wired graphics
    /// pipeline, sampled exactly like the session loop samples it.
    fn dropped_updates(stage: &mut ActiveStage) -> u64 {
        crate::rdp::egfx::dropped_updates(stage).expect("the graphics channel is open")
    }

    for_each_graphics_processor! {
    /// Req 9.6: an AVC444 wire update arriving on the EGFX route is
    /// forwarded by upstream WITHOUT decoding (no H.264 decoder configured
    /// â€” the spike's client.rs L1098â€“1107 path) and Drift's policy turns
    /// it into a terminal actionable error: zero decode drops, terminal
    /// set, naming the variant.
    #[test]
    fn avc444_arrival_is_forwarded_pre_decode_and_terminal(processor) {
        let policy = Arc::new(CodecErrorPolicy::new());
        let (mut stage, mut image) = egfx_stage_with_policy(&policy, processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        for pdu in frame_pdus(7, wire_pdu(Codec1Type::Avc444, vec![0; 16])) {
            feed(&mut stage, &mut image, &gfx_data(&pdu, &mut compressor));
        }

        assert_eq!(
            dropped_updates(&mut stage),
            0,
            "AVC444 without a decoder is forwarded pre-decode, not dropped: \
             distinct from a decode failure"
        );
        let terminal = policy.terminal_error().expect("AVC444 arrival is terminal");
        assert!(terminal.contains("avc444"), "names the variant: {terminal}");
        assert!(
            terminal.to_lowercase().contains("h.264"),
            "says what the codec is: {terminal}"
        );
    }
    }

    for_each_graphics_processor! {
    /// Req 9.7 (spike observables): an undecodable supported-codec update
    /// counts exactly one upstream decode drop and does NOT trip the
    /// terminal by itself â€” the three-strike rule lives in the policy the
    /// session loop drives.
    #[test]
    fn malformed_supported_codec_update_counts_one_drop_not_terminal(processor) {
        let policy = Arc::new(CodecErrorPolicy::new());
        let (mut stage, mut image) = egfx_stage_with_policy(&policy, processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        // Valid ClearCodec frame first: baseline decode success.
        let expected = expected_rgba(W, H);
        feed_frame(
            &mut stage,
            &mut image,
            &mut compressor,
            1,
            wire_pdu(
                Codec1Type::ClearCodec,
                clearcodec_payload(&rgba_to_bgra(&expected), W, H),
            ),
        );
        assert_eq!(dropped_updates(&mut stage), 0, "baseline frame decodes");

        // One malformed ClearCodec update: upstream counts the drop and
        // continues; nothing is terminal yet.
        for pdu in frame_pdus(2, wire_pdu(Codec1Type::ClearCodec, vec![0xAB; 8])) {
            feed(&mut stage, &mut image, &gfx_data(&pdu, &mut compressor));
        }
        assert_eq!(
            dropped_updates(&mut stage),
            1,
            "the undecodable update is observable as exactly one decode drop"
        );
        assert!(
            policy.terminal_error().is_none(),
            "one failed frame is not terminal (Req 9.7: three consecutive)"
        );
    }
    }

    for_each_graphics_processor! {
    /// Research.md "Req 9.7 hook surfaces" recorded gap, PINNED (not
    /// worked around): a well-formed AVC420 arrival without an H.264
    /// decoder is silently skipped by pinned ironrdp-egfx 0.5.0
    /// (`decode_avc420`, client.rs L1236â€“1239) â€” no handler callback, no
    /// counter change. Drift closes AVC420 at negotiation time (9.1's
    /// AVC-free advertisement; a compliant server never sends it) and the
    /// policy terminates the moment ANY observable surfaces it; making the
    /// silent skip itself observable would require re-parsing zgfx/PDU
    /// bytes, which the task forbids. This test documents the residual so
    /// a future crate bump that adds the hook flips it RED.
    #[test]
    fn wellformed_avc420_silent_skip_is_the_pinned_upstream_gap(processor) {
        let policy = Arc::new(CodecErrorPolicy::new());
        let (mut stage, mut image) = egfx_stage_with_policy(&policy, processor);
        let mut compressor = Compressor::new();
        open_graphics_channel(&mut stage, &mut image, &mut compressor);

        for pdu in frame_pdus(9, wire_pdu(Codec1Type::Avc420, vec![0; 16])) {
            feed(&mut stage, &mut image, &gfx_data(&pdu, &mut compressor));
        }

        assert_eq!(
            dropped_updates(&mut stage),
            0,
            "pinned-gap pin: well-formed AVC420 is invisible to the drop counter"
        );
        assert!(
            policy.terminal_error().is_none(),
            "pinned-gap pin: 0.5.0 produces no handler callback for AVC420 â€” \
             negotiation-time AVC_DISABLED (task 9.1) is its defense"
        );
    }
    }
}

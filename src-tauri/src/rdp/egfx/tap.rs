//! The graphics tap (spec rdp-h264-zero-copy, design "GfxTap"): a channel
//! processor of 1-1's own under the graphics channel's name, in front of
//! upstream's `GraphicsPipelineClient`. This is the placement upstream
//! documents for an application that runs the pipeline itself
//! (`ironrdp_session::composite_graphics_pipeline`): the application then
//! composites the pipeline into its image, which is why the tap hands the
//! client out with [`GfxTap::pipeline_mut`].
//!
//! The tap decompresses each message with a ZGFX decompressor of its own and
//! walks its PDUs with upstream's `GfxPdu` decoder. It owns the connection's
//! H.264 decoder and decodes every H.264 update itself, in arrival order:
//! AVC420 (task 2.4), AVC444 and AVC444v2 (task 2.5, [`avc444`]); everything
//! else goes to the upstream client, re-wrapped as uncompressed ZGFX
//! segments.
//!
//! Each picture takes one of two modes. The CPU mode ([`cpu`]) converts it
//! with upstream's own functions and writes it into the upstream surface as
//! uncompressed updates, so the upstream compositor, its cache and its
//! surface copies hold the true pixels, as without the tap. The GPU mode
//! ([`gpu`], task 3.7, AVC420 only) sends it to the session's frame store
//! instead and holds its pixels, which are paid back into upstream's
//! surface before anything reads them. A tap built without a sink
//! ([`PictureSink`]) takes the CPU mode for every picture.
//!
//! A hardware decoder's picture is a surface on the GPU (task 7.2): the GPU
//! mode sends it as it is (no copy), and the CPU mode converts its download.
//! Once the layer fails to import one, or the tap leaves the GPU, the
//! decoder is asked for planes before its next access unit.

use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_core::{DecodeResult, Encode as _, ReadCursor, decode_cursor, encode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_egfx::CHANNEL_NAME;
use ironrdp_egfx::avc444::Avc444Layout;
use ironrdp_egfx::client::{
    BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler, Surface,
};
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{
    Avc420BitmapStream, CacheImportReplyPdu, CacheToSurfacePdu, CapabilitySet, Codec1Type,
    DeleteEncodingContextPdu, EvictCacheEntryPdu, GfxPdu, MapSurfaceToScaledOutputPdu,
    MapSurfaceToScaledWindowPdu, MapSurfaceToWindowPdu, SolidFillPdu, SurfaceToCachePdu,
    SurfaceToSurfacePdu, WireToSurface1Pdu, WireToSurface2Pdu,
};
use ironrdp_graphics::zgfx;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::{PduError, PduErrorKind, PduResult, decode_err, encode_err};
use ironrdp_session::SessionResult;
use ironrdp_session::image::DecodedImage;

use crate::rdp::h264::hardware::DecoderFailed;
use crate::rdp::h264::picture::{GpuExit, ImportFallback, PictureDecoder, PictureOutput};
use crate::renderer::picture::{Picture, SurfaceId, SurfaceRect};
use crate::renderer::shared_frame::QueueFull;

mod avc444;
mod canvas;
mod cpu;
mod gpu;

pub use gpu::{PictureSink, StorePictures, Unpaid};

/// Upstream's views of an AVC444 update and its rules for them, for the CPU
/// model of the render side (task 4.2), which applies them as the CPU mode
/// does.
#[cfg(test)]
pub(crate) use avc444::Views as Avc444Views;
#[cfg(test)]
pub(crate) use gpu::MAX_PICTURE_RECTS;

/// Capacity of the decompressed-message buffer kept between messages; the
/// upstream client keeps the same.
const KEPT_MESSAGE_CAPACITY: usize = 16 * 1024;

/// The most bytes upstream's ZGFX decompressor accepts from one payload
/// (`MAX_DECOMPRESSED_TOTAL`, private in ironrdp-graphics 0.11; re-check on a
/// version change). The pictures the tap writes are sent in payloads within
/// it.
const PAYLOAD_LIMIT: usize = 256 * 1024 * 1024;

/// The bytes of pictures the tap collects before it hands them to upstream,
/// and keeps allocated between payloads: a payload holds updates up to this
/// size, or a single larger one (up to [`PAYLOAD_LIMIT`]). A rectangle
/// larger than this goes alone, and on its way to upstream exists several
/// times at once: the converted picture, its encoded update here, the
/// wrapped payload and upstream's decompressed copy; upstream alone holds
/// the picture and one rectangle's pixels. Below it, the tap holds at most
/// about this much more than upstream alone.
pub(super) const FLUSH_AT: usize = 1024 * 1024;

/// What the upstream client's decoder answers when asked to decode: it must
/// never be, the tap decodes every H.264 update.
const NOT_FOR_DECODING: &str = "bug: the upstream graphics client was asked to decode H.264, \
     which the graphics tap decodes itself";

/// The connection's picture decoder, shared by the tap, which decodes with
/// it, and the stand-in the upstream client holds, which passes upstream's
/// readiness check and resets on to it. Empty without H.264, and once
/// upstream dropped a decoder that was not ready.
type SharedDecoder = Arc<Mutex<Option<Box<dyn PictureDecoder>>>>;

/// What the upstream client released of its AVC444 pictures, told by its
/// handler and its decoder, until the tap follows it.
type SharedReleases = Arc<Mutex<avc444::Releases>>;

/// The output size of the latest graphics reset upstream accepted, told by
/// its handler, until the tap follows it.
type SharedOutput = Arc<Mutex<Option<(u32, u32)>>>;

/// The lock of a mutex only the session's thread takes; a panic while it was
/// held leaves nothing half-done that the next holder could see.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The H.264 decoder the upstream client holds while the tap owns the
/// connection's decoder. It answers upstream's capability filter and passes
/// `wait_until_ready` and `reset` on to the real decoder, so that upstream
/// advertises, and resets the decoder, exactly when and as it would with the
/// real one. It never decodes: [`NOT_FOR_DECODING`] is an error, not a panic.
///
/// Upstream resets its decoder exactly where it drops every AVC444 picture
/// (ironrdp-egfx 0.5.0: a graphics reset and a protocol reset), so a reset
/// also tells the tap to drop its own.
struct CapabilityOnlyDecoder {
    decoder: SharedDecoder,
    released: SharedReleases,
}

impl H264Decoder for CapabilityOnlyDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg(NOT_FOR_DECODING))
    }

    fn decode_yuv420(&mut self, _data: &[u8]) -> DecoderResult<Yuv420Frame> {
        Err(DecoderError::msg(NOT_FOR_DECODING))
    }

    /// As the decoders the tap owns: `PlanesDecoder` takes only those whose
    /// `supports_yuv420` is true. Upstream then advertises the AVC444 sets
    /// as with the real decoder, and would decode AVC444 updates; the tap
    /// takes every such update before upstream meets it.
    fn supports_yuv420(&self) -> bool {
        true
    }

    /// Upstream drops a decoder that is not ready and then skips every AVC420
    /// update and hands AVC444 ones to the handler undecoded; the real
    /// decoder is dropped with it, and the tap hands those updates to
    /// upstream.
    fn wait_until_ready(&mut self) -> bool {
        let mut decoder = lock(&self.decoder);
        let ready = decoder
            .as_mut()
            .is_some_and(|decoder| decoder.wait_until_ready());
        if !ready {
            *decoder = None;
        }
        ready
    }

    fn reset(&mut self) {
        lock(&self.released).every();
        if let Some(decoder) = lock(&self.decoder).as_mut() {
            decoder.reset();
        }
    }
}

/// The handler of the upstream client behind the tap: 1-1's handler, told
/// every callback unchanged, and the tap told which surfaces' AVC444
/// pictures upstream dropped. Upstream drops a surface's picture when the
/// surface is created again or deleted, right before it calls
/// `on_surface_created` and `on_surface_deleted` (ironrdp-egfx 0.5.0, which
/// keeps a picture only for a surface it knows). Every callback of the
/// trait is passed on; re-check the trait on an ironrdp-egfx version change,
/// since a callback this misses would fall back to the trait's no-op.
struct WatchingHandler {
    inner: Box<dyn GraphicsPipelineHandler>,
    released: SharedReleases,
    /// The output size of each graphics reset upstream accepts, for the GPU
    /// mode.
    output: SharedOutput,
}

impl GraphicsPipelineHandler for WatchingHandler {
    fn capabilities(&self) -> Vec<CapabilitySet> {
        self.inner.capabilities()
    }

    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        self.inner.on_capabilities_confirmed(caps);
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        *lock(&self.output) = Some((width, height));
        self.inner.on_reset_graphics(width, height);
    }

    fn on_reset_graphics_rejected(&mut self, width: u32, height: u32) {
        self.inner.on_reset_graphics_rejected(width, height);
    }

    fn on_surface_created(&mut self, surface: &Surface) {
        lock(&self.released).surface(surface.id);
        self.inner.on_surface_created(surface);
    }

    fn on_surface_deleted(&mut self, surface_id: u16) {
        lock(&self.released).surface(surface_id);
        self.inner.on_surface_deleted(surface_id);
    }

    fn on_surface_mapped(&mut self, surface_id: u16, origin_x: u32, origin_y: u32) {
        self.inner.on_surface_mapped(surface_id, origin_x, origin_y);
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        self.inner.on_bitmap_updated(update);
    }

    fn on_frame_complete(&mut self, frame_id: u32) {
        self.inner.on_frame_complete(frame_id);
    }

    fn on_close(&mut self) {
        self.inner.on_close();
    }

    fn on_solid_fill(&mut self, pdu: &SolidFillPdu) {
        self.inner.on_solid_fill(pdu);
    }

    fn on_surface_to_surface(&mut self, pdu: &SurfaceToSurfacePdu) {
        self.inner.on_surface_to_surface(pdu);
    }

    fn on_surface_to_cache(&mut self, pdu: &SurfaceToCachePdu) {
        self.inner.on_surface_to_cache(pdu);
    }

    fn on_cache_to_surface(&mut self, pdu: &CacheToSurfacePdu) {
        self.inner.on_cache_to_surface(pdu);
    }

    fn on_evict_cache_entry(&mut self, pdu: &EvictCacheEntryPdu) {
        self.inner.on_evict_cache_entry(pdu);
    }

    fn on_map_surface_to_window(&mut self, pdu: &MapSurfaceToWindowPdu) {
        self.inner.on_map_surface_to_window(pdu);
    }

    fn on_map_surface_to_scaled_output(&mut self, pdu: &MapSurfaceToScaledOutputPdu) {
        self.inner.on_map_surface_to_scaled_output(pdu);
    }

    fn on_map_surface_to_scaled_window(&mut self, pdu: &MapSurfaceToScaledWindowPdu) {
        self.inner.on_map_surface_to_scaled_window(pdu);
    }

    fn on_wire_to_surface2(&mut self, pdu: &WireToSurface2Pdu) {
        self.inner.on_wire_to_surface2(pdu);
    }

    fn on_delete_encoding_context(&mut self, pdu: &DeleteEncodingContextPdu) {
        self.inner.on_delete_encoding_context(pdu);
    }

    fn on_cache_import_reply(&mut self, pdu: &CacheImportReplyPdu) {
        self.inner.on_cache_import_reply(pdu);
    }

    fn on_unhandled_pdu(&mut self, pdu: &GfxPdu) {
        self.inner.on_unhandled_pdu(pdu);
    }
}

/// The codec a handler of the upstream client behind the tap reports for an
/// update.
///
/// The tap writes the pictures it decodes into the upstream surfaces as
/// uncompressed updates, so upstream tags their `on_bitmap_updated` calls
/// `Uncompressed`. While it writes them, this names the codec the server
/// sent; a handler that reports codecs asks [`UpdateCodec::of`] instead of
/// reading the tag. Everything else about such a call (surface, rectangle,
/// pixels, order) is what upstream alone reports.
#[derive(Debug, Clone, Default)]
pub struct UpdateCodec(Arc<Mutex<Option<Codec1Type>>>);

impl UpdateCodec {
    /// The codec the server sent `update` with.
    pub fn of(&self, update: &BitmapUpdate) -> Codec1Type {
        match *lock(&self.0) {
            Some(codec) if update.codec_id == Codec1Type::Uncompressed => codec,
            _ => update.codec_id,
        }
    }

    fn writing(&self, codec: Codec1Type) {
        *lock(&self.0) = Some(codec);
    }

    fn written(&self) {
        *lock(&self.0) = None;
    }
}

/// Whether upstream takes the pay-backs of leaving the GPU (tests only: no
/// host can make it refuse them today, task 3.8).
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayBacks {
    #[default]
    Written,
    /// Leaving the GPU fails after it paid back, as a refused write would.
    Refused,
}

/// Which decoder the tap owns, which says what its failures mean (spec
/// rdp-h264-zero-copy, task 7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderKind {
    /// A decoder of `rdp-terminal-graphics` (Cisco's, VA-API with
    /// read-back), or none: an update it fails on is dropped and counted, as
    /// upstream drops it.
    Ready,
    /// The platform's hardware decoder (step 2): an update it fails on is
    /// dropped the same way, and the first failure is kept for the session,
    /// which reconnects without the decoder ([`GfxTap::take_hardware_failure`]).
    /// Once the layer could not import its pictures, they take
    /// `after_import_failure`.
    Hardware {
        after_import_failure: ImportFallback,
    },
}

/// Where the tap is with a failure of the platform's hardware decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HardwareFailure {
    /// None so far, or the decoder is not the platform's hardware decoder.
    None,
    /// The first one, until the session takes it.
    Kept(DecoderFailed),
    /// The session took it; later ones are only dropped and counted.
    Taken,
}

/// What the tap does with one H.264 update.
enum Handling {
    /// Upstream gets the PDU as it came: it ignores it during a protocol
    /// reset, refuses it for an unknown surface or a reversed rectangle, and
    /// without a decoder skips AVC420 and hands AVC444 to the handler.
    Upstream,
    /// Decoded and written into the upstream surface as uncompressed updates.
    Written,
    /// Decoded and sent to the GPU; its pixels are held.
    OnGpu,
    /// Not decodable: dropped and counted, as upstream drops it.
    Dropped,
}

/// The upstream client behind the tap, and the pictures the tap writes into
/// it.
struct Upstream {
    client: GraphicsPipelineClient,
    codec: UpdateCodec,
    /// Uncompressed updates not yet handed to the client; at most
    /// [`FLUSH_AT`] bytes, or one larger update, and as much of its
    /// allocation is kept between payloads.
    pictures: Vec<u8>,
    /// The pixels of one update; reused.
    pixels: Vec<u8>,
    /// The size of each payload of pictures handed to the client.
    #[cfg(test)]
    payloads: Vec<usize>,
}

impl Upstream {
    /// `client`, whose handler reports codecs through `codec`.
    fn new(client: GraphicsPipelineClient, codec: UpdateCodec) -> Self {
        Self {
            client,
            codec,
            pictures: Vec::new(),
            pixels: Vec::new(),
            #[cfg(test)]
            payloads: Vec::new(),
        }
    }

    /// Hands `pdus`, whole PDUs of a decompressed message, to the client as
    /// one uncompressed payload and returns its replies.
    fn forward(&mut self, channel_id: u32, pdus: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let payload = zgfx::wrap_uncompressed(pdus);
        self.client.process(channel_id, &payload)
    }

    /// Whether the client is in a protocol reset the application asked for:
    /// it ignores everything but the confirmation.
    fn resetting(&self) -> bool {
        !self.client.is_active() && self.client.negotiated_capabilities().is_some()
    }

    /// Writes `piece` of surface `surface_id`, its pixels taken from
    /// `picture`, as uncompressed updates that the handler reports as
    /// `codec`; a piece too large for one payload is written in bands of
    /// rows. The updates are handed over whenever [`FLUSH_AT`] bytes are
    /// collected; [`Upstream::flush`] hands over the rest. Their replies (an
    /// uncompressed update has none) join `replies`. On an error the updates
    /// not handed over are dropped with the message.
    fn write(
        &mut self,
        channel_id: u32,
        surface_id: u16,
        piece: &cpu::Piece,
        picture: &DecodedFrame,
        codec: Codec1Type,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        let written = self.write_bands(channel_id, surface_id, piece, picture, codec, replies);
        if written.is_err() {
            self.pictures.clear();
            self.pictures.shrink_to(FLUSH_AT);
        }
        written
    }

    fn write_bands(
        &mut self,
        channel_id: u32,
        surface_id: u16,
        piece: &cpu::Piece,
        picture: &DecodedFrame,
        codec: Codec1Type,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        for band in piece.bands(piece.rows_within(PAYLOAD_LIMIT)) {
            let pixels = std::mem::take(&mut self.pixels);
            let update = cpu::uncompressed_update(surface_id, &band, picture, pixels);
            let size = update.size();
            if self.pictures.len().saturating_add(size) > FLUSH_AT {
                self.flush(channel_id, codec, replies)?;
            }
            let start = self.pictures.len();
            self.pictures.resize(start.saturating_add(size), 0);
            // An update within the limit encodes into its own size; the
            // error is not reachable from the wire.
            if let Err(error) = encode(&update, &mut self.pictures[start..]) {
                self.pictures.truncate(start);
                return Err(encode_err!(error));
            }
            self.pixels = cpu::into_pixels(update);
            if self.pictures.len() >= FLUSH_AT {
                self.flush(channel_id, codec, replies)?;
            }
        }
        Ok(())
    }

    /// Hands the updates written so far to the client as one payload, and
    /// has the handler report them as `codec`.
    fn flush(
        &mut self,
        channel_id: u32,
        codec: Codec1Type,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        if self.pictures.is_empty() {
            return Ok(());
        }
        let payload = zgfx::wrap_uncompressed(&self.pictures);
        #[cfg(test)]
        self.payloads.push(self.pictures.len());
        self.pictures.clear();
        self.pictures.shrink_to(FLUSH_AT);
        // As `pictures`: the largest rectangle ever written is not kept.
        self.pixels.shrink_to(FLUSH_AT);
        self.codec.writing(codec);
        let written = self.client.process(channel_id, &payload);
        self.codec.written();
        replies.extend(written?);
        Ok(())
    }
}

/// The graphics channel's processor, in front of the upstream client.
///
/// Transparency: for every payload the tap returns what the upstream client
/// alone returns, with the same calls of the H.264 decoder, including the
/// failures. In the CPU mode the handler gets the same calls too (the codec
/// as [`UpdateCodec`] reports it). In the GPU mode it does not: an update
/// sent to the GPU reaches upstream's surface only when its pixels are paid
/// back, as uncompressed updates, and the tap reports it to the
/// connection's counters itself ([`PictureSink`]). Upstream's decompressor
/// only ever sees uncompressed segments, whose bytes it writes to its
/// history; it never reads that history, because only compressed segments
/// refer to it.
///
/// Forwarding: the PDUs of a message go to upstream as runs of consecutive
/// PDUs, one re-wrapped payload per run, so that upstream decodes a run
/// before it handles any PDU of it and returns its replies in order. A
/// message without H.264 updates is one run. An H.264 update ends a run:
/// the PDUs before it reach upstream first, so that it meets the surfaces,
/// the AVC444 pictures and the decoder as upstream alone would; its pictures
/// follow in payloads of their own. While pixels are held (GPU mode), a
/// command that reads them, or writes them, ends a run too and goes alone:
/// the pixels it reads are paid back first, and a write upstream drops is
/// followed by a pay-back. When a run fails, the message fails and the
/// replies of its earlier runs are dropped, as upstream drops every reply
/// of a payload in which a PDU fails.
pub struct GfxTap {
    upstream: Upstream,
    decoder: SharedDecoder,
    /// What upstream released of its AVC444 pictures since the tap last
    /// followed it.
    released: SharedReleases,
    /// The output size of a graphics reset upstream accepted since the tap
    /// last followed it.
    output: SharedOutput,
    /// The combined AVC444 picture of each surface, kept as upstream keeps
    /// its own.
    avc444: avc444::Frames,
    decompressor: zgfx::Decompressor,
    /// The decompressed message; its allocation is reused across messages.
    message: Vec<u8>,
    /// H.264 updates the tap dropped because they did not decode.
    dropped: u64,
    /// Which decoder the tap owns.
    decoder_kind: DecoderKind,
    /// The first failure of a hardware decoder (task 7.3).
    hardware_failure: HardwareFailure,
    /// Whether leaving the GPU fails, for tests of that failure.
    #[cfg(test)]
    pay_backs: PayBacks,
    /// The GPU mode (task 3.7); `None` for a tap that converts every
    /// picture on the CPU.
    gpu: Option<gpu::GpuMode>,
    /// The graphics channel's id once it started: the GPU mode writes
    /// pay-backs to it when it leaves the GPU between messages.
    channel_id: Option<u32>,
    /// The layout commands logged so far, up to [`MAX_LOGGED_LAYOUT`].
    logged_layout: u32,
    /// The H.264 codecs whose first update was logged.
    logged_first: Vec<Codec1Type>,
}

/// The PDUs of a message not forwarded yet.
struct Run {
    /// Where they start in the message.
    start: usize,
    /// The PDUs, for the GPU mode's bookkeeping once they are forwarded;
    /// empty without the GPU mode.
    pdus: Vec<GfxPdu>,
    forwarded: Forwarded,
}

/// Whether any part of the message reached upstream yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forwarded {
    No,
    Yes,
}

impl GfxTap {
    /// A tap that owns `decoder`, the connection's H.264 decoder if it has
    /// one, in front of an upstream client whose handler `handler` makes. The
    /// handler gets the [`UpdateCodec`] to report codecs with. With `sink`,
    /// AVC420 pictures go to the GPU where they can (task 3.7); without, every
    /// picture is converted on the CPU.
    pub fn new(
        handler: impl FnOnce(UpdateCodec) -> Box<dyn GraphicsPipelineHandler>,
        decoder: Option<Box<dyn PictureDecoder>>,
        sink: Option<PictureSink>,
    ) -> Self {
        let codec = UpdateCodec::default();
        let released = SharedReleases::default();
        let output = SharedOutput::default();
        let pictures = decoder
            .as_ref()
            .map_or(PictureOutput::Planes, |decoder| decoder.output());
        let shared: SharedDecoder = Arc::new(Mutex::new(None));
        let stand_in = decoder.map(|decoder| {
            *lock(&shared) = Some(decoder);
            Box::new(CapabilityOnlyDecoder {
                decoder: Arc::clone(&shared),
                released: Arc::clone(&released),
            }) as Box<dyn H264Decoder>
        });
        let handler = Box::new(WatchingHandler {
            inner: handler(codec.clone()),
            released: Arc::clone(&released),
            output: Arc::clone(&output),
        });
        Self {
            upstream: Upstream::new(GraphicsPipelineClient::new(handler, stand_in), codec),
            decoder: shared,
            released,
            output,
            avc444: avc444::Frames::default(),
            decompressor: zgfx::Decompressor::new(),
            message: Vec::new(),
            dropped: 0,
            decoder_kind: DecoderKind::Ready,
            hardware_failure: HardwareFailure::None,
            #[cfg(test)]
            pay_backs: PayBacks::Written,
            gpu: sink.map(|sink| gpu::GpuMode::new(sink, pictures)),
            channel_id: None,
            logged_layout: 0,
            logged_first: Vec::new(),
        }
    }

    /// The tap, its decoder of `kind` (task 7.3); [`DecoderKind::Ready`]
    /// unless said otherwise.
    pub fn with_decoder_kind(mut self, kind: DecoderKind) -> Self {
        self.decoder_kind = kind;
        if let (
            DecoderKind::Hardware {
                after_import_failure,
            },
            Some(gpu),
        ) = (kind, &mut self.gpu)
        {
            gpu.after_import_failure(after_import_failure);
        }
        self
    }

    /// The first decode failure of the platform's hardware decoder since the
    /// connection started (task 7.3), once: the stream cannot go on with
    /// another decoder, so the session reconnects without it. `None` for
    /// any other decoder, which fails as upstream's does.
    pub fn take_hardware_failure(&mut self) -> Option<DecoderFailed> {
        match std::mem::replace(&mut self.hardware_failure, HardwareFailure::Taken) {
            HardwareFailure::Kept(failed) => Some(failed),
            HardwareFailure::None => {
                self.hardware_failure = HardwareFailure::None;
                None
            }
            HardwareFailure::Taken => None,
        }
    }

    /// The tap, its pay-backs on leaving the GPU as `pay_backs` says.
    #[cfg(test)]
    pub(super) fn with_pay_backs(mut self, pay_backs: PayBacks) -> Self {
        self.pay_backs = pay_backs;
        self
    }

    /// The sizes of the payloads of pictures handed to upstream since the
    /// last call.
    #[cfg(test)]
    pub(super) fn take_picture_payloads(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.upstream.payloads)
    }

    /// The GPU mode, for tests.
    #[cfg(test)]
    fn gpu_mode(&self) -> Option<&gpu::GpuMode> {
        self.gpu.as_ref()
    }

    /// The read-backs the GPU mode asked of the store, for tests.
    #[cfg(test)]
    pub(super) fn read_backs_asked(&self) -> u32 {
        self.gpu.as_ref().map_or(0, gpu::GpuMode::read_backs_asked)
    }

    /// The GPU mode's budget for 4:4:4 pictures, for tests.
    #[cfg(test)]
    pub(super) fn set_avc444_budget(&mut self, bytes: usize) {
        if let Some(gpu) = &mut self.gpu {
            gpu.set_avc444_budget(bytes);
        }
    }

    /// The GPU mode's cap of 4:4:4 pictures, for tests.
    #[cfg(test)]
    pub(super) fn set_avc444_cap(&mut self, pictures: usize) {
        if let Some(gpu) = &mut self.gpu {
            gpu.set_avc444_cap(pictures);
        }
    }

    /// Whether the GPU holds AVC444 surface `surface_id`'s 4:4:4 picture
    /// (task 4.2), for tests; and whether the CPU mode holds one.
    #[cfg(test)]
    pub(super) fn avc444_held(&self, surface_id: u16) -> (bool, bool) {
        let on_gpu = self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.holds_avc444(SurfaceId(surface_id)));
        (on_gpu, self.avc444.holds(surface_id))
    }

    /// The part of AVC444 surface `surface_id` where its 4:4:4 picture
    /// still builds on a seed (its take-back failed, task 4.2 fix round),
    /// for tests; `None` when nothing does.
    #[cfg(test)]
    pub(super) fn seeded_avc444(&self, surface_id: u16) -> Option<Vec<SurfaceRect>> {
        let gpu = self.gpu.as_ref()?;
        gpu.seeded_avc444(SurfaceId(surface_id))
            .map(|region| region.rects().to_vec())
    }

    /// The upstream client, for `composite_graphics_pipeline`.
    pub fn pipeline_mut(&mut self) -> &mut GraphicsPipelineClient {
        &mut self.upstream.client
    }

    /// The lifetime number of updates dropped after a decoding failure, as
    /// upstream's `dropped_updates` counts them without the tap.
    pub fn dropped_updates(&self) -> u64 {
        self.upstream
            .client
            .dropped_updates()
            .saturating_add(self.dropped)
    }

    /// The pictures and held region the session writes, in one section of
    /// its frame store, with the damage of the graphics frames the last
    /// composite took (`WriteGuard::push_pictures`); `None` when no frame
    /// completed since the last call, or without the GPU mode.
    pub fn take_pictures(&mut self) -> Option<StorePictures> {
        self.gpu.as_mut()?.take_pictures()
    }

    /// The frame store refused the pictures [`Self::take_pictures`] gave
    /// last, which the tap had asked room for: a broken contract, handled
    /// by leaving the GPU (their pixels are converted on the CPU into
    /// upstream's surfaces instead).
    ///
    /// # Errors
    ///
    /// Upstream refused the uncompressed updates of the pay-back.
    pub fn pictures_refused(&mut self, refused: QueueFull) -> PduResult<()> {
        if let Some(gpu) = &mut self.gpu {
            gpu.refused(refused);
        }
        // Uncompressed updates have no replies.
        self.leave_if_asked(&mut Vec::new())
    }

    /// Leaves the GPU for `why` (design `leave_gpu`): pays back every held
    /// pixel into upstream's surfaces, and converts every later picture on
    /// the CPU; the session's details give the reason. Pixels that cannot
    /// be read back, and those only the store has (left by surfaces that
    /// went or moved while holding pixels), are reported
    /// ([`Self::take_unpaid`]). Leaving again, or without the GPU mode,
    /// changes nothing.
    ///
    /// Upstream composites the paid-back pixels into the session's image at
    /// the next frame's end; [`Self::paint_left`] puts them there at once,
    /// for a switch to the canvas (task 3.8).
    ///
    /// # Errors
    ///
    /// Upstream refused the uncompressed updates of the pay-back.
    pub fn leave_gpu(&mut self, why: GpuExit) -> PduResult<()> {
        let Some(gpu) = &mut self.gpu else {
            return Ok(());
        };
        // Before the channel started nothing is held, so nothing is written
        // to the id.
        let channel_id = self.channel_id.unwrap_or_default();
        // Uncompressed updates have no replies.
        let left = gpu.leave(
            &mut self.upstream,
            &mut self.avc444,
            channel_id,
            why,
            &mut Vec::new(),
        );
        #[cfg(test)]
        if left.is_ok() && self.pay_backs == PayBacks::Refused {
            return Err(ironrdp_pdu::pdu_other_err!("a pay-back refused by a test"));
        }
        left
    }

    /// Pixels upstream's image lacks since the last call, which the tap
    /// could not pay back: the session asks the host to send them again
    /// (task 3.8). At most [`gpu::MAX_UNPAID`] reports.
    pub fn take_unpaid(&mut self) -> Vec<Unpaid> {
        self.gpu
            .as_mut()
            .map(gpu::GpuMode::take_unpaid)
            .unwrap_or_default()
    }

    /// Why the tap left the GPU ([`Self::leave_gpu`]); `None` while it
    /// converts on the GPU, and without the GPU mode.
    pub fn left_gpu_for(&self) -> Option<GpuExit> {
        self.gpu.as_ref()?.left_gpu_for()
    }

    /// Paints into `image`, the session's image this tap's upstream client
    /// is composited into, what the tap paid back into upstream's surfaces
    /// when it left the GPU and upstream's compositor has not put there yet
    /// (it does at the next frame's end): the canvas gets the complete
    /// picture at once (task 3.8). Pixels the painting could not put there
    /// are reported ([`Self::take_unpaid`]). After a frame's end, or without
    /// the GPU mode, nothing changes.
    ///
    /// # Errors
    ///
    /// The painting failed (not reachable: it writes uncompressed updates
    /// within the image).
    pub fn paint_left(&mut self, image: &mut DecodedImage) -> SessionResult<()> {
        let Some(gpu) = &mut self.gpu else {
            return Ok(());
        };
        let not_painted = canvas::paint(image, gpu.take_left_pixels())?;
        gpu.not_painted(not_painted);
        Ok(())
    }

    /// Hands `run` of the decompressed message to upstream as one payload and
    /// returns upstream's replies, then follows what upstream did meanwhile:
    /// the AVC444 pictures it dropped (whether or not it failed part way)
    /// and a graphics reset it accepted.
    fn forward(&mut self, channel_id: u32, run: Range<usize>) -> PduResult<Vec<DvcMessage>> {
        let replies = self.upstream.forward(channel_id, &self.message[run]);
        self.follow_releases();
        self.follow_output();
        replies
    }

    /// Drops the AVC444 pictures upstream dropped since the last call, the
    /// CPU mode's and the GPU's (task 4.2).
    fn follow_releases(&mut self) {
        let released = std::mem::take(&mut *lock(&self.released));
        if let Some(gpu) = &mut self.gpu {
            gpu.release_avc444(&released);
        }
        self.avc444.release(released);
    }

    /// Tells the GPU mode the output size of a graphics reset upstream
    /// accepted since the last call.
    fn follow_output(&mut self) {
        let reset = lock(&self.output).take();
        if let (Some((width, height)), Some(gpu)) = (reset, &mut self.gpu) {
            gpu.output_reset(width, height);
        }
    }

    /// Hands the PDUs of the decompressed message, walked as `walk`, to
    /// upstream, and decodes its H.264 updates in their place.
    fn forward_pdus(&mut self, channel_id: u32, walk: Walk) -> PduResult<Vec<DvcMessage>> {
        let mut replies = Vec::new();
        let mut run = Run {
            start: 0,
            pdus: Vec::new(),
            forwarded: Forwarded::No,
        };
        for walked in walk.pdus {
            match walked.pdu {
                WalkedPdu::H264(pdu) => {
                    // Upstream's state where upstream alone meets the
                    // update; the first forward also finds a closed channel
                    // before any decoding.
                    self.forward_run(channel_id, &mut run, walked.span.start, &mut replies)?;
                    match self.take_h264(channel_id, &pdu, &mut replies)? {
                        Handling::Upstream => self.forward_other(
                            channel_id,
                            &mut run,
                            walked.span,
                            GfxPdu::WireToSurface1(pdu),
                            &mut replies,
                        )?,
                        Handling::Written | Handling::OnGpu | Handling::Dropped => {
                            run.start = walked.span.end;
                            self.leave_if_asked(&mut replies)?;
                        }
                    }
                }
                WalkedPdu::Other(pdu) => {
                    self.log_layout(&pdu);
                    self.forward_other(channel_id, &mut run, walked.span, pdu, &mut replies)?;
                }
            }
        }
        // The rest; a message without PDUs is forwarded as well, so that
        // upstream answers it as it would (with an error on a closed
        // channel).
        self.forward_run(channel_id, &mut run, walk.end, &mut replies)?;
        Ok(replies)
    }

    /// Logs `pdu` at INFO if it is a layout command (a graphics reset, a
    /// surface created, deleted or mapped, the capabilities confirmed): the
    /// facts that decide where H.264 pictures can go, as the host sent them
    /// (task 4.2 fix round). Rare; at most [`MAX_LOGGED_LAYOUT`] of them.
    fn log_layout(&mut self, pdu: &GfxPdu) {
        let Some(text) = layout_text(pdu) else {
            return;
        };
        self.logged_layout = self.logged_layout.saturating_add(1);
        match self.logged_layout.cmp(&MAX_LOGGED_LAYOUT) {
            std::cmp::Ordering::Less | std::cmp::Ordering::Equal => {
                log::info!("Graphics: {text}");
            }
            std::cmp::Ordering::Greater if self.logged_layout == MAX_LOGGED_LAYOUT + 1 => {
                log::info!(
                    "Graphics: more than {MAX_LOGGED_LAYOUT} layout commands; the rest are not \
                     logged"
                );
            }
            std::cmp::Ordering::Greater => {}
        }
    }

    /// Logs the first update of `codec` on the connection at INFO with
    /// what it brought, `facts` (task 4.2 fix round).
    fn log_first(&mut self, codec: Codec1Type, facts: impl FnOnce() -> String) {
        if !self.logged_first.contains(&codec) {
            self.logged_first.push(codec);
            log::info!("Graphics: the first {codec:?} update: {}", facts());
        }
    }

    /// `pdu`, at `span` of the message, joins `run`, unless the GPU mode
    /// needs it alone: then the run goes first, and `pdu` follows with its
    /// pay-backs.
    fn forward_other(
        &mut self,
        channel_id: u32,
        run: &mut Run,
        span: Range<usize>,
        pdu: GfxPdu,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        let Some(gpu) = &self.gpu else {
            return Ok(());
        };
        // A mapping may show a surface the run creates over held pixels of
        // another: the bookkeeping knows that surface's size only once the
        // run is followed, so the run goes first and the care is asked then
        // (found with task 4.2; mappings are rare).
        let care = if gpu.needs_the_run_followed(&pdu) && !run.pdus.is_empty() {
            self.forward_run(channel_id, run, span.start, replies)?;
            match &self.gpu {
                Some(gpu) => gpu.care(&pdu),
                None => return Ok(()),
            }
        } else {
            gpu.care(&pdu)
        };
        if !care.is_needed() {
            run.pdus.push(pdu);
            return Ok(());
        }
        self.forward_run(channel_id, run, span.start, replies)?;
        run.start = span.end;
        self.forward_with_care(channel_id, span, &pdu, &care, replies)?;
        self.leave_if_asked(replies)
    }

    /// Forwards `run` up to `until` (at least once per message), then
    /// follows its PDUs in the GPU mode's bookkeeping.
    fn forward_run(
        &mut self,
        channel_id: u32,
        run: &mut Run,
        until: usize,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        if run.start == until && run.forwarded == Forwarded::Yes {
            return Ok(());
        }
        let resetting = self.upstream.resetting();
        replies.extend(self.forward(channel_id, run.start..until)?);
        run.start = until;
        run.forwarded = Forwarded::Yes;
        let pdus = std::mem::take(&mut run.pdus);
        if let Some(gpu) = &mut self.gpu {
            follow_forwarded(gpu, &pdus, resetting);
        }
        Ok(())
    }

    /// Forwards `pdu`, at `span` of the message, on its own, as `care`
    /// asks: the held pixels it reads are paid back first, and if upstream
    /// drops the update it writes over held pixels, those stay the newest
    /// and are paid back after it.
    fn forward_with_care(
        &mut self,
        channel_id: u32,
        span: Range<usize>,
        pdu: &GfxPdu,
        care: &gpu::Care,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        if let Some(gpu) = &mut self.gpu {
            for &surface in &care.pay_back {
                gpu.pay_back(&mut self.upstream, channel_id, surface, replies)?;
            }
        }
        let resetting = self.upstream.resetting();
        let dropped = self.upstream.client.dropped_updates();
        replies.extend(self.forward(channel_id, span)?);
        let grew = self.upstream.client.dropped_updates() > dropped;
        if let Some(gpu) = &mut self.gpu {
            if let (Some(surface), true) = (care.watch, grew) {
                gpu.pay_back(&mut self.upstream, channel_id, surface, replies)?;
            }
            follow_forwarded(gpu, std::slice::from_ref(pdu), resetting);
        }
        // A region the command cut too finely is paid back.
        self.pay_back_overgrown(channel_id, replies)
    }

    /// Pays back `surfaces` (GPU mode).
    fn pay_back_surfaces(
        &mut self,
        channel_id: u32,
        surfaces: &[super::held::SurfaceId],
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        if let Some(gpu) = &mut self.gpu {
            for &surface in surfaces {
                gpu.pay_back(&mut self.upstream, channel_id, surface, replies)?;
            }
        }
        Ok(())
    }

    /// Pays back the surfaces whose held regions passed a cap of rectangles
    /// (`gpu::MAX_HELD_RECTS`, `gpu::MAX_OUTPUT_HELD_RECTS`).
    fn pay_back_overgrown(
        &mut self,
        channel_id: u32,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<()> {
        let overgrown = self
            .gpu
            .as_ref()
            .map(gpu::GpuMode::overgrown)
            .unwrap_or_default();
        self.pay_back_surfaces(channel_id, &overgrown, replies)
    }

    /// Leaves the GPU if the GPU mode found a reason to since the last
    /// call. Call it between PDUs, when no run waits.
    fn leave_if_asked(&mut self, replies: &mut Vec<DvcMessage>) -> PduResult<()> {
        let Some(gpu) = &mut self.gpu else {
            return Ok(());
        };
        let Some(why) = gpu.take_exit() else {
            return Ok(());
        };
        let channel_id = self.channel_id.unwrap_or_default();
        gpu.leave(
            &mut self.upstream,
            &mut self.avc444,
            channel_id,
            why,
            replies,
        )
    }

    /// Takes over the H.264 update `pdu` where upstream alone would decode
    /// it, which upstream's state shows: the surface exists, the destination
    /// is ordered, no protocol reset is pending and a decoder is there. The
    /// pictures' replies (none) join `replies`.
    fn take_h264(
        &mut self,
        channel_id: u32,
        pdu: &WireToSurface1Pdu,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<Handling> {
        // A reason to leave found when the run before was followed (an
        // import that failed, read at a frame's end, task 7.3) is acted on
        // before this update is decoded, so it is decoded for the CPU.
        self.leave_if_asked(replies)?;
        self.ask_for_planes();
        let resetting = self.upstream.resetting();
        let client = &self.upstream.client;
        let destination = &pdu.destination_rectangle;
        let ordered =
            destination.left <= destination.right && destination.top <= destination.bottom;
        let surface = match client.get_surface(pdu.surface_id) {
            Some(surface) if ordered && !resetting => (surface.width, surface.height),
            _ => return Ok(Handling::Upstream),
        };
        match (pdu.codec_id, avc444::layout(pdu.codec_id)) {
            (_, Some(layout)) => self.take_avc444(channel_id, pdu, surface, layout, replies),
            (Codec1Type::Avc420, None) => self.take_avc420(channel_id, pdu, surface, replies),
            // The walk finds no other codec.
            _ => Ok(Handling::Upstream),
        }
    }

    /// Decodes the AVC420 update `pdu` to a surface of `surface` size and
    /// sends its picture to the GPU where it can (GPU mode), or else writes
    /// what upstream's `decode_avc420` paints.
    fn take_avc420(
        &mut self,
        channel_id: u32,
        pdu: &WireToSurface1Pdu,
        surface: (u16, u16),
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<Handling> {
        let decoded = {
            let mut decoder = lock(&self.decoder);
            let Some(decoder) = decoder.as_mut() else {
                return Ok(Handling::Upstream);
            };
            avc420_picture(decoder.as_mut(), &pdu.bitmap_data)
        };
        let (picture, regions) = match decoded {
            Ok(decoded) => decoded,
            Err(why) => {
                self.drop_update(pdu, &why);
                return Ok(Handling::Dropped);
            }
        };
        let size = picture.size();
        let pieces = match cpu::pieces(
            &pdu.destination_rectangle,
            &regions,
            surface,
            (size.width, size.height),
        ) {
            Ok(pieces) => pieces,
            Err(why) => {
                self.drop_update(pdu, &why);
                return Ok(Handling::Dropped);
            }
        };
        self.log_first(Codec1Type::Avc420, || {
            avc420_facts(pdu, surface, &picture, &regions)
        });
        let (picture, pay_first) = match &mut self.gpu {
            Some(gpu) => match gpu.offer(pdu.surface_id, surface, &pieces, picture) {
                gpu::Offer::Taken => return Ok(Handling::OnGpu),
                gpu::Offer::Declined(picture, why) => {
                    gpu.note_cpu(why, SurfaceId(pdu.surface_id), || {
                        avc420_facts(pdu, surface, &picture, &regions)
                    });
                    let painted: Vec<ExclusiveRectangle> = pieces
                        .iter()
                        .map(|piece| piece.destination.clone())
                        .collect();
                    let pay_first = gpu.before_cpu_write(pdu.surface_id, &painted, Some(why));
                    (picture, pay_first)
                }
            },
            None => (Arc::new(picture), Vec::new()),
        };
        self.pay_back_surfaces(channel_id, &pay_first, replies)?;
        let frame = match cpu::unshared(picture).and_then(cpu::upstream_frame) {
            Ok(frame) => frame.to_rgba(),
            Err(error) => {
                self.drop_update(pdu, &cpu::Dropped::Decoder(error));
                return Ok(Handling::Dropped);
            }
        };
        let codec = Codec1Type::Avc420;
        for piece in &pieces {
            self.upstream
                .write(channel_id, pdu.surface_id, piece, &frame, codec, replies)?;
        }
        self.upstream.flush(channel_id, codec, replies)?;
        if let Some(gpu) = &mut self.gpu {
            let painted: Vec<ExclusiveRectangle> =
                pieces.into_iter().map(|piece| piece.destination).collect();
            gpu.written(pdu.surface_id, &painted);
        }
        self.pay_back_overgrown(channel_id, replies)?;
        Ok(Handling::Written)
    }

    /// Decodes the AVC444 or AVC444v2 update `pdu` (auxiliary view in
    /// `layout`) to a surface of `surface` size and sends its views to the
    /// GPU where it can (GPU mode, task 4.2), or else combines them into the
    /// surface's picture and writes what upstream's `decode_avc444` paints:
    /// each rectangle converted by the picture's own `to_rgba`. In the GPU
    /// mode, an update that takes the CPU mode writes over held pixels, and
    /// takes the surface's 4:4:4 picture back from the GPU first.
    fn take_avc444(
        &mut self,
        channel_id: u32,
        pdu: &WireToSurface1Pdu,
        surface: (u16, u16),
        layout: Avc444Layout,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<Handling> {
        let decoded = {
            let mut decoder = lock(&self.decoder);
            let Some(decoder) = decoder.as_mut() else {
                return Ok(Handling::Upstream);
            };
            avc444::Decoded::decode(decoder.as_mut(), &pdu.bitmap_data)
        };
        let decoded = match decoded {
            Ok(decoded) => decoded,
            Err(why) => {
                self.drop_update(pdu, &why);
                return Ok(Handling::Dropped);
            }
        };
        self.log_first(pdu.codec_id, || {
            decoded.facts(pdu.codec_id, surface, &pdu.destination_rectangle)
        });
        // The pictures upstream dropped before it would meet this update.
        self.follow_releases();
        let surface_id = SurfaceId(pdu.surface_id);
        let declined = match &mut self.gpu {
            Some(gpu) => match gpu.offer_avc444(pdu, surface, layout, &decoded, &mut self.avc444) {
                gpu::Avc444Offer::Taken => {
                    if gpu.is_seeded(surface_id) {
                        let painted: Vec<SurfaceRect> = decoded
                            .painted(surface)
                            .iter()
                            .filter_map(|r| SurfaceRect::new(r.left, r.top, r.right, r.bottom))
                            .collect();
                        gpu.painted_avc444(surface_id, &decoded.main_rects(), &painted);
                    }
                    return Ok(Handling::OnGpu);
                }
                gpu::Avc444Offer::Declined(why) => {
                    gpu.note_cpu(why, surface_id, || {
                        decoded.facts(pdu.codec_id, surface, &pdu.destination_rectangle)
                    });
                    Some(why)
                }
            },
            None => None,
        };
        let views = match decoded.into_upstream() {
            Ok(views) => views,
            Err(why) => {
                // Dropped as upstream drops it: the 4:4:4 picture stays
                // where it is.
                self.drop_update(pdu, &why);
                return Ok(Handling::Dropped);
            }
        };
        // The rectangles it paints, written as the CPU mode writes; held
        // pixels they would cut too finely are paid back first, and the
        // surface's 4:4:4 picture comes back from the GPU.
        let painted = views.painted(surface);
        let pay_first = match &mut self.gpu {
            Some(gpu) => {
                gpu.take_back_avc444(surface_id, &mut self.avc444, declined);
                gpu.before_cpu_write(pdu.surface_id, &painted, declined)
            }
            None => Vec::new(),
        };
        self.pay_back_surfaces(channel_id, &pay_first, replies)?;
        let frame = match self.avc444.frame(pdu.surface_id, surface) {
            Ok(frame) => frame,
            Err(why) => {
                self.drop_update(pdu, &why);
                return Ok(Handling::Dropped);
            }
        };
        views.apply(frame, layout);
        for rectangle in &painted {
            let width = rectangle.right.saturating_sub(rectangle.left);
            let height = rectangle.bottom.saturating_sub(rectangle.top);
            let rgba = DecodedFrame::new(
                frame.to_rgba(rectangle),
                u32::from(width),
                u32::from(height),
            );
            let piece = cpu::Piece {
                destination: rectangle.clone(),
                source: cpu::Source::PictureOrigin { first_row: 0 },
            };
            self.upstream.write(
                channel_id,
                pdu.surface_id,
                &piece,
                &rgba,
                pdu.codec_id,
                replies,
            )?;
        }
        self.upstream.flush(channel_id, pdu.codec_id, replies)?;
        if let Some(gpu) = &mut self.gpu {
            // On a seeded picture (its take-back failed, now or before),
            // what the views painted on the part no main view has painted
            // since is reported (task 4.2 fix round).
            if gpu.is_seeded(surface_id) {
                let rects: Vec<SurfaceRect> = painted
                    .iter()
                    .filter_map(|r| SurfaceRect::new(r.left, r.top, r.right, r.bottom))
                    .collect();
                gpu.painted_avc444(surface_id, &views.main_rects(), &rects);
            }
            gpu.written(pdu.surface_id, &painted);
        }
        self.pay_back_overgrown(channel_id, replies)?;
        Ok(Handling::Written)
    }

    /// Asks the decoder for planes where the GPU mode wants them (spec
    /// rdp-h264-zero-copy, task 7.2): the layer did not import its surfaces,
    /// or the tap left the GPU. Called when the channel starts and before
    /// each H.264 update, so the next access unit is decoded to planes; the
    /// decoder still decodes every update, in arrival order.
    fn ask_for_planes(&mut self) {
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        if !gpu.wants_planes() {
            return;
        }
        let output = lock(&self.decoder)
            .as_mut()
            .map_or(PictureOutput::Planes, |decoder| decoder.use_planes());
        gpu.planes_answered(output);
    }

    /// Counts an update the tap could not decode, and logs it as upstream
    /// logs its own drops: the first, then every 64th. A failure of the
    /// platform's hardware decoder itself, the first one, is kept for the
    /// session (task 7.3): its `decode`, for either view of an AVC444
    /// update, or its picture that did not become planes (a download, or
    /// planes upstream does not take). A bitmap stream that does not parse,
    /// a picture smaller than its destination and an AVC444 picture over
    /// budget are the host's or the compositor's, whatever the decoder: they
    /// are only dropped.
    fn drop_update(&mut self, pdu: &WireToSurface1Pdu, why: &cpu::Dropped) {
        if let (DecoderKind::Hardware { .. }, HardwareFailure::None, cpu::Dropped::Decoder(error)) =
            (self.decoder_kind, &self.hardware_failure, why)
        {
            let name = lock(&self.decoder).as_ref().map_or_else(
                || "the hardware H.264 decoder".to_owned(),
                |decoder| decoder.name().to_owned(),
            );
            let failed = DecoderFailed::new(&name, error);
            log::warn!(
                "H.264 pictures: {failed} (codec {:?}, surface {}); the session reconnects \
                 without the hardware decoder",
                pdu.codec_id,
                pdu.surface_id
            );
            self.hardware_failure = HardwareFailure::Kept(failed);
        }
        self.dropped = self.dropped.saturating_add(1);
        let total = self.dropped_updates();
        if total == 1 || total.is_multiple_of(64) {
            log::warn!(
                "Dropping an undecodable surface update: {why} (codec {:?}, surface {}, \
                 {} bytes, {total} dropped in all)",
                pdu.codec_id,
                pdu.surface_id,
                pdu.bitmap_data.len()
            );
        }
    }

    /// The error for a payload the tap could not decompress (`error`), as
    /// upstream alone would have reported it.
    ///
    /// Upstream never sees the original bytes, so it is handed an empty
    /// payload, which no ZGFX decoder accepts and which touches neither its
    /// history nor its handler: it takes its own failure path, in which a
    /// channel in a protocol reset closes. If it rejects the payload for a
    /// reason other than decoding, a closed channel, that is the error
    /// upstream alone would have returned before decompressing; otherwise it
    /// is the tap's decompression error.
    fn reject_undecompressed(&mut self, channel_id: u32, error: PduError) -> PduError {
        match self.upstream.client.process(channel_id, &[]) {
            Err(rejected) if !matches!(rejected.kind(), PduErrorKind::Decode) => rejected,
            _ => error,
        }
    }
}

/// Follows the forwarded `pdus` in the GPU mode's bookkeeping, in order.
/// Upstream ignores everything during a protocol reset (`resetting` when
/// they were forwarded) up to its confirmation, and so does the
/// bookkeeping.
fn follow_forwarded(gpu: &mut gpu::GpuMode, pdus: &[GfxPdu], mut resetting: bool) {
    for pdu in pdus {
        if resetting {
            if let GfxPdu::CapabilitiesConfirm(_) = pdu {
                resetting = false;
                gpu.follow_protocol(resetting);
            }
            continue;
        }
        gpu.after_forward(pdu);
    }
}

/// Decodes the AVC420 bitmap stream `bitmap` with `decoder`; the picture
/// and the stream's region rectangles.
fn avc420_picture(
    decoder: &mut dyn PictureDecoder,
    bitmap: &[u8],
) -> Result<(Picture, Vec<ExclusiveRectangle>), cpu::Dropped> {
    let stream = decode_cursor::<Avc420BitmapStream<'_>>(&mut ReadCursor::new(bitmap))
        .map_err(cpu::Dropped::Stream)?;
    let picture = decoder.decode(stream.data).map_err(cpu::Dropped::Decoder)?;
    Ok((picture, stream.rectangles))
}

/// The most graphics layout commands (resets, surfaces created, deleted and
/// mapped) a connection logs at INFO; hosts send a handful, and one that
/// loops creating surfaces cannot fill the log.
const MAX_LOGGED_LAYOUT: u32 = 64;

/// A decoded picture as the decoder handed it over, for the log: planes
/// with their size and the stride and rows the decoder gave (its coded
/// size), or a hardware decoder's surface with its visible size (its
/// decoder logs the coded size).
fn picture_facts(picture: &Picture) -> String {
    match picture {
        Picture::Planes(planes) => {
            let rows = planes
                .y
                .len()
                .checked_div(planes.y_stride as usize)
                .unwrap_or_default();
            format!(
                "planes {}x{} (luma stride {}, {rows} rows) {:?}",
                planes.width, planes.height, planes.y_stride, planes.matrix
            )
        }
        Picture::Surface(surface) => {
            let size = surface.visible_size();
            format!(
                "decoder surface {}x{} {:?}",
                size.width,
                size.height,
                surface.matrix()
            )
        }
    }
}

/// `rect` as the log writes it.
fn rect_text(rect: &ExclusiveRectangle) -> String {
    format!(
        "({}, {})-({}, {})",
        rect.left, rect.top, rect.right, rect.bottom
    )
}

/// The bounds of `rects`, as the log writes them; "none" without any.
fn bounds_text(rects: &[ExclusiveRectangle]) -> String {
    let Some(first) = rects.first() else {
        return "none".to_owned();
    };
    let bounds = rects
        .iter()
        .fold(first.clone(), |bounds, rect| ExclusiveRectangle {
            left: bounds.left.min(rect.left),
            top: bounds.top.min(rect.top),
            right: bounds.right.max(rect.right),
            bottom: bounds.bottom.max(rect.bottom),
        });
    rect_text(&bounds)
}

/// What an AVC420 update brought, for the log.
fn avc420_facts(
    pdu: &WireToSurface1Pdu,
    surface: (u16, u16),
    picture: &Picture,
    regions: &[ExclusiveRectangle],
) -> String {
    format!(
        "AVC420 to surface {} of {}x{}, destination {}, {} region rectangles within {}, picture {}",
        pdu.surface_id,
        surface.0,
        surface.1,
        rect_text(&pdu.destination_rectangle),
        regions.len(),
        bounds_text(regions),
        picture_facts(picture)
    )
}

/// A graphics layout command as the log writes it; `None` for any other
/// command.
fn layout_text(pdu: &GfxPdu) -> Option<String> {
    Some(match pdu {
        GfxPdu::CapabilitiesConfirm(confirm) => match confirm.0.parsed() {
            Ok(Some(set)) => format!("capabilities confirmed: {set:?}"),
            _ => format!("capabilities confirmed: {:?}", confirm.0),
        },
        GfxPdu::ResetGraphics(reset) => format!(
            "graphics reset to {}x{} with {} monitors",
            reset.width,
            reset.height,
            reset.monitors.len()
        ),
        GfxPdu::CreateSurface(create) => format!(
            "surface {} created: {}x{} {:?}",
            create.surface_id, create.width, create.height, create.pixel_format
        ),
        GfxPdu::DeleteSurface(delete) => format!("surface {} deleted", delete.surface_id),
        GfxPdu::MapSurfaceToOutput(map) => format!(
            "surface {} mapped to the output at ({}, {})",
            map.surface_id, map.output_origin_x, map.output_origin_y
        ),
        GfxPdu::MapSurfaceToScaledOutput(map) => format!(
            "surface {} mapped scaled to the output at ({}, {}), target {}x{}",
            map.surface_id,
            map.output_origin_x,
            map.output_origin_y,
            map.target_width,
            map.target_height
        ),
        GfxPdu::MapSurfaceToWindow(map) => format!(
            "surface {} mapped to window {}, {}x{}",
            map.surface_id, map.window_id, map.mapped_width, map.mapped_height
        ),
        GfxPdu::MapSurfaceToScaledWindow(map) => format!(
            "surface {} mapped scaled to window {}, {}x{}, target {}x{}",
            map.surface_id,
            map.window_id,
            map.mapped_width,
            map.mapped_height,
            map.target_width,
            map.target_height
        ),
        _ => return None,
    })
}

impl fmt::Debug for GfxTap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GfxTap")
            .field("message_len", &self.message.len())
            .field("dropped", &self.dropped)
            .finish_non_exhaustive()
    }
}

/// One PDU of a message as the walk keeps it.
enum WalkedPdu {
    /// An H.264 update (AVC420, AVC444 or AVC444v2), whole.
    H264(WireToSurface1Pdu),
    /// Any other PDU, without the bitmap of an update ([`without_bitmap`]).
    Other(GfxPdu),
}

/// A PDU of a message and where it lies in the message.
struct Walked {
    span: Range<usize>,
    pdu: WalkedPdu,
}

/// The PDUs of a decompressed message as upstream's `GfxPdu` decoder
/// delimits them (it reads each body to its end and does not skip by the
/// header's length field): where the last ends, and each PDU.
struct Walk {
    end: usize,
    pdus: Vec<Walked>,
}

/// Walks a decompressed message. It fails where upstream fails to decode the
/// message. Upstream decodes every PDU of a payload before it handles any,
/// so the walk covers the whole message before anything is forwarded or
/// decoded; a message split into several runs is then still accepted or
/// rejected as a whole.
fn walk(message: &[u8]) -> DecodeResult<Walk> {
    let mut cursor = ReadCursor::new(message);
    let mut pdus = Vec::new();
    while !cursor.is_empty() {
        let start = cursor.pos();
        let pdu = match decode_cursor::<GfxPdu>(&mut cursor)? {
            GfxPdu::WireToSurface1(pdu)
                if matches!(
                    pdu.codec_id,
                    Codec1Type::Avc420 | Codec1Type::Avc444 | Codec1Type::Avc444v2
                ) =>
            {
                WalkedPdu::H264(pdu)
            }
            other => WalkedPdu::Other(without_bitmap(other)),
        };
        pdus.push(Walked {
            span: start..cursor.pos(),
            pdu,
        });
    }
    Ok(Walk {
        end: cursor.pos(),
        pdus,
    })
}

/// `pdu` without the bitmap of an update, which the GPU mode's bookkeeping
/// never reads: the walk then holds no second copy of a message's pixels
/// beyond one PDU at a time, as before the GPU mode.
fn without_bitmap(pdu: GfxPdu) -> GfxPdu {
    match pdu {
        GfxPdu::WireToSurface1(mut update) => {
            update.bitmap_data = Vec::new();
            GfxPdu::WireToSurface1(update)
        }
        GfxPdu::WireToSurface2(mut update) => {
            update.bitmap_data = Vec::new();
            GfxPdu::WireToSurface2(update)
        }
        other => other,
    }
}

impl_as_any!(GfxTap);

impl DvcProcessor for GfxTap {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.channel_id = Some(channel_id);
        // A session that moved to the canvas before the channel opened has
        // no store: the GPU path cannot start, so the pictures take the CPU
        // from the first, and the details say why (task 3.8). Nothing is
        // held yet, so nothing is written.
        if self.gpu.as_ref().is_some_and(gpu::GpuMode::store_gone) {
            self.leave_gpu(GpuExit::FrameStoreGone)?;
        }
        // A connection made after the layer failed to import a surface of
        // the session starts on planes (task 7.2). Until the host resets the
        // graphics, the output's size is not known (task 4.2 fix round).
        if let Some(gpu) = &mut self.gpu {
            gpu.follow_imports();
            gpu.output_unknown();
        }
        self.ask_for_planes();
        self.upstream.client.start(channel_id)
    }

    fn close(&mut self, channel_id: u32) {
        self.upstream.client.close(channel_id);
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.channel_id = Some(channel_id);
        // A protocol reset the application asked for since the last message.
        self.follow_releases();
        let resetting = self.upstream.resetting();
        if let Some(gpu) = &mut self.gpu {
            gpu.follow_protocol(resetting);
        }
        self.message.clear();
        self.message.shrink_to(KEPT_MESSAGE_CAPACITY);
        if let Err(error) = self.decompressor.decompress(payload, &mut self.message) {
            return Err(self.reject_undecompressed(channel_id, decode_err!(error)));
        }
        match walk(&self.message) {
            Ok(walk) => self.forward_pdus(channel_id, walk),
            // Upstream decodes the same bytes with the same decoder, fails
            // on the same PDU and takes its own failure path before handling
            // any of them.
            Err(_) => self.forward(channel_id, 0..self.message.len()),
        }
    }
}

impl DvcClientProcessor for GfxTap {}

#[cfg(test)]
mod avc420_tests;
#[cfg(test)]
mod avc444_gpu_streams;
#[cfg(test)]
mod avc444_tests;
#[cfg(test)]
mod gpu_declines_streams;
#[cfg(test)]
mod gpu_streams;
#[cfg(test)]
mod hardware_failure_streams;
#[cfg(test)]
mod surface_streams;

#[cfg(test)]
mod tests {
    use ironrdp_egfx::pdu::{
        Avc420Region, CacheImportOfferPdu, CacheToSurfacePdu, CapabilitiesConfirmPdu,
        CapabilitiesV81Flags, CapabilitiesV107Flags, CapabilitySet, Codec1Type, Color,
        CreateSurfacePdu, EndFramePdu, EvictCacheEntryPdu, FrameAcknowledgePdu, GfxPdu,
        MapSurfaceToOutputPdu, PixelFormat, Point, QueueDepth, RawCapabilitySet, SolidFillPdu,
        StartFramePdu, SurfaceToCachePdu, SurfaceToSurfacePdu, Timestamp, WireToSurface1Pdu,
        encode_avc420_bitmap_stream,
    };
    use ironrdp_pdu::geometry::ExclusiveRectangle;

    use crate::rdp::egfx::differential::{Call, Decoder, Differential, Outcome, ServerStream};
    use crate::rdp::egfx::tests::{
        H, W, clearcodec_payload, create_surface_pdu, expected_rgba, frame_pdus, full_rect,
        map_surface_pdu, planar_payload, reset_pdu, rgba_to_bgra, uncompressed_payload, wire_pdu,
    };

    /// A second, larger surface whose full update needs a multipart message.
    pub(super) const LARGE: (u16, u16) = (256, 128);

    pub(super) fn confirm(set: &CapabilitySet) -> GfxPdu {
        GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(RawCapabilitySet::from(set)))
    }

    fn without_avc() -> CapabilitySet {
        CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
        }
    }

    pub(super) fn with_avc420() -> CapabilitySet {
        CapabilitySet::V8_1 {
            flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
        }
    }

    pub(super) fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
        ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        }
    }

    /// `commands` between a StartFrame and an EndFrame of `frame_id`.
    pub(super) fn framed(frame_id: u32, commands: Vec<GfxPdu>) -> Vec<GfxPdu> {
        let start = GfxPdu::StartFrame(StartFramePdu {
            timestamp: Timestamp {
                milliseconds: 0,
                seconds: 0,
                minutes: 0,
                hours: 0,
            },
            frame_id,
        });
        let mut pdus = vec![start];
        pdus.extend(commands);
        pdus.push(GfxPdu::EndFrame(EndFramePdu { frame_id }));
        pdus
    }

    /// The frames an outcome acknowledges, in reply order.
    pub(super) fn acknowledged(outcome: &Outcome) -> Vec<u32> {
        let replies = outcome.replies.as_ref().expect("the step succeeds");
        replies
            .iter()
            .map(|reply| match ironrdp_core::decode::<GfxPdu>(reply) {
                Ok(GfxPdu::FrameAcknowledge(ack)) => ack.frame_id,
                other => panic!("not a frame acknowledgement: {other:?}"),
            })
            .collect()
    }

    /// Opens the channel and sets up surface 1 (`W` x `H`, at the origin).
    pub(super) fn opened(
        decoder: Decoder,
        confirmed: &CapabilitySet,
    ) -> (Differential, ServerStream) {
        opened_with(Differential::new(decoder), confirmed)
    }

    /// [`opened`] for the sides of `diff`.
    pub(super) fn opened_with(
        mut diff: Differential,
        confirmed: &CapabilitySet,
    ) -> (Differential, ServerStream) {
        let mut server = ServerStream::new();
        let advertised = diff.start();
        let advertised = advertised.assert_same();
        assert!(
            !advertised.replies.as_ref().expect("start").is_empty(),
            "the channel advertises its capabilities"
        );
        let confirmed = diff.send(&server.uncompressed(&[confirm(confirmed)]));
        assert!(
            matches!(
                confirmed.assert_same().calls.as_slice(),
                [Call::CapabilitiesConfirmed(_)]
            ),
            "{:?}",
            confirmed.direct.calls
        );
        let setup = diff.send(&server.uncompressed(&[
            reset_pdu(W, H),
            create_surface_pdu(W, H),
            map_surface_pdu(),
        ]));
        assert_eq!(setup.assert_same().calls.len(), 3, "reset, create, map");
        (diff, server)
    }

    pub(super) fn uncompressed_frame(frame_id: u32) -> Vec<GfxPdu> {
        frame_pdus(
            frame_id,
            wire_pdu(
                Codec1Type::Uncompressed,
                uncompressed_payload(&expected_rgba(W, H)),
            ),
        )
    }

    // The tap registers under the name upstream's client registers under.
    #[test]
    fn the_tap_takes_the_graphics_channels_name() {
        use ironrdp_dvc::DvcProcessor as _;
        use ironrdp_egfx::client::GraphicsPipelineHandler;

        struct Silent;
        impl GraphicsPipelineHandler for Silent {}

        let tap = super::GfxTap::new(|_| Box::new(Silent), None, None);
        assert_eq!(tap.channel_name(), ironrdp_egfx::CHANNEL_NAME);
    }

    // The walk delimits each PDU where upstream's decoder does, finds the
    // H.264 updates (AVC420, AVC444, AVC444v2) and only those, and fails
    // where upstream fails.
    #[test]
    fn the_walk_delimits_the_pdus_as_upstream_decodes_them() {
        let avc420 = |frame_id: u8| {
            wire_pdu(
                Codec1Type::Avc420,
                encode_avc420_bitmap_stream(
                    &[Avc420Region::full_frame(W, H, 22)],
                    &[0, 0, 0, 1, 0x65, frame_id],
                ),
            )
        };
        let avc444 = wire_pdu(Codec1Type::Avc444, vec![0; 16]);
        let avc444v2 = wire_pdu(Codec1Type::Avc444v2, vec![1; 16]);
        let mut pdus = uncompressed_frame(1);
        pdus.extend(frame_pdus(2, avc420(2)));
        pdus.push(GfxPdu::WireToSurface1(avc444.clone()));
        pdus.push(GfxPdu::WireToSurface1(avc420(3)));
        pdus.push(GfxPdu::WireToSurface1(avc444v2.clone()));
        let message = ServerStream::message(&pdus);
        let mut spans = Vec::new();
        let mut start = 0;
        for pdu in &pdus {
            let end = start + ServerStream::message(std::slice::from_ref(pdu)).len();
            spans.push(start..end);
            start = end;
        }
        let walk = super::walk(&message).unwrap();
        assert_eq!(walk.end, message.len());
        assert_eq!(
            walk.pdus
                .iter()
                .map(|walked| walked.span.clone())
                .collect::<Vec<_>>(),
            spans,
            "every PDU where upstream delimits it"
        );
        let found: Vec<_> = walk
            .pdus
            .iter()
            .filter_map(|walked| match &walked.pdu {
                super::WalkedPdu::H264(pdu) => Some((walked.span.clone(), pdu.clone())),
                super::WalkedPdu::Other(_) => None,
            })
            .collect();
        assert_eq!(
            found,
            [
                (spans[4].clone(), avc420(2)),
                (spans[6].clone(), avc444),
                (spans[7].clone(), avc420(3)),
                (spans[8].clone(), avc444v2),
            ]
        );
        // The other updates are kept without their pixels.
        let super::WalkedPdu::Other(GfxPdu::WireToSurface1(uncompressed)) = &walk.pdus[1].pdu
        else {
            panic!("the uncompressed update of the first frame");
        };
        assert!(uncompressed.bitmap_data.is_empty());
        assert_eq!(uncompressed.destination_rectangle, full_rect(W, H));
        let empty = super::walk(&[]).unwrap();
        assert_eq!((empty.end, empty.pdus.len()), (0, 0));
        assert!(super::walk(&message[..message.len() - 1]).is_err());
    }

    // The capability exchange, the surface commands, frames of several codecs
    // with their acknowledgements, solid fills, surface copies and the cache
    // commands give the same replies, images and callbacks.
    #[test]
    fn frames_and_their_acknowledgements_are_the_same_through_the_tap() {
        let (mut diff, mut server) = opened(Decoder::None, &without_avc());

        let step = diff.send(&server.uncompressed(&uncompressed_frame(1)));
        let outcome = step.assert_same();
        assert_eq!(acknowledged(outcome), [1]);
        assert_eq!(outcome.composited.image.0, expected_rgba(W, H));

        let planar = frame_pdus(
            2,
            wire_pdu(
                Codec1Type::Planar,
                planar_payload(&expected_rgba(W, H), W, H, true),
            ),
        );
        assert_eq!(
            acknowledged(diff.send(&server.uncompressed(&planar)).assert_same()),
            [2]
        );

        let clear = frame_pdus(
            3,
            wire_pdu(
                Codec1Type::ClearCodec,
                clearcodec_payload(&rgba_to_bgra(&expected_rgba(W, H)), W, H),
            ),
        );
        assert_eq!(
            acknowledged(diff.send(&server.uncompressed(&clear)).assert_same()),
            [3]
        );

        let commands = framed(
            4,
            vec![
                GfxPdu::SolidFill(SolidFillPdu {
                    surface_id: 1,
                    fill_pixel: Color {
                        b: 10,
                        g: 20,
                        r: 30,
                        xa: 255,
                    },
                    rectangles: vec![rect(0, 0, 16, 16), rect(40, 40, 64, 50)],
                }),
                GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                    source_surface_id: 1,
                    destination_surface_id: 1,
                    source_rectangle: rect(0, 0, 20, 20),
                    destination_points: vec![Point { x: 30, y: 5 }, Point { x: 2, y: 44 }],
                }),
                GfxPdu::SurfaceToCache(SurfaceToCachePdu {
                    surface_id: 1,
                    cache_key: 0x1122_3344_5566_7788,
                    cache_slot: 1,
                    source_rectangle: rect(8, 8, 24, 24),
                }),
                GfxPdu::CacheToSurface(CacheToSurfacePdu {
                    cache_slot: 1,
                    surface_id: 1,
                    destination_points: vec![Point { x: 48, y: 0 }],
                }),
                GfxPdu::EvictCacheEntry(EvictCacheEntryPdu { cache_slot: 1 }),
            ],
        );
        let outcome = diff.send(&server.uncompressed(&commands));
        let outcome = outcome.assert_same();
        assert_eq!(acknowledged(outcome), [4]);
        assert_eq!(outcome.calls.len(), 6, "five commands and the frame");

        // Several frames in one message: one reply per frame, in order.
        let mut two_frames = uncompressed_frame(5);
        two_frames.extend(uncompressed_frame(6));
        let outcome = diff.send(&server.uncompressed(&two_frames));
        assert_eq!(acknowledged(outcome.assert_same()), [5, 6]);
    }

    fn large_surface_setup() -> Vec<GfxPdu> {
        let (width, height) = LARGE;
        vec![
            reset_pdu(width, H + height),
            create_surface_pdu(W, H),
            map_surface_pdu(),
            GfxPdu::CreateSurface(CreateSurfacePdu {
                surface_id: 2,
                width,
                height,
                pixel_format: PixelFormat::XRgb,
            }),
            GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
                surface_id: 2,
                output_origin_x: 0,
                output_origin_y: u32::from(H),
            }),
        ]
    }

    fn large_frame(frame_id: u32) -> Vec<GfxPdu> {
        let (width, height) = LARGE;
        frame_pdus(
            frame_id,
            WireToSurface1Pdu {
                surface_id: 2,
                codec_id: Codec1Type::Uncompressed,
                pixel_format: PixelFormat::XRgb,
                destination_rectangle: full_rect(width, height),
                bitmap_data: uncompressed_payload(&expected_rgba(width, height)),
            },
        )
    }

    const SINGLE: u8 = 0xE0;
    const MULTIPART: u8 = 0xE1;
    const COMPRESSED_RDP8: u8 = 0x24;

    // Compressed single segments, compressed and uncompressed multipart
    // messages, and back-references into earlier messages' history.
    #[test]
    fn compressed_and_multipart_messages_are_the_same_through_the_tap() {
        let (mut diff, mut server) = opened(Decoder::None, &without_avc());

        let setup = server.compressed(&large_surface_setup());
        assert_eq!(
            setup[..2],
            [SINGLE, COMPRESSED_RDP8],
            "one compressed segment"
        );
        diff.send(&setup).assert_same();

        for frame_id in 1..=2 {
            // The second frame repeats the first: its segments refer back.
            let small = server.compressed(&uncompressed_frame(frame_id));
            assert_eq!(small[..2], [SINGLE, COMPRESSED_RDP8]);
            assert_eq!(acknowledged(diff.send(&small).assert_same()), [frame_id]);
        }

        let compressed = server.compressed(&large_frame(3));
        assert_eq!(compressed[0], MULTIPART, "a compressed multipart message");
        let outcome = diff.send(&compressed);
        let outcome = outcome.assert_same();
        assert_eq!(acknowledged(outcome), [3]);
        let (width, height) = LARGE;
        assert_eq!(outcome.composited.size, (width, H + height));

        let uncompressed = server.uncompressed(&large_frame(4));
        assert_eq!(
            uncompressed[0], MULTIPART,
            "an uncompressed multipart message"
        );
        assert_eq!(acknowledged(diff.send(&uncompressed).assert_same()), [4]);

        let after = server.compressed(&large_frame(5));
        assert_eq!(acknowledged(diff.send(&after).assert_same()), [5]);
    }

    // PDUs that upstream hands to `on_unhandled_pdu` (client-to-server PDUs,
    // AVC444 without a decoder) do not make the tap fail first.
    #[test]
    fn unhandled_pdus_reach_the_handler_through_the_tap() {
        let (mut diff, mut server) = opened(Decoder::None, &without_avc());
        let unhandled = [
            GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
                queue_depth: QueueDepth::Unavailable,
                frame_id: 9,
                total_frames_decoded: 9,
            }),
            GfxPdu::CacheImportOffer(CacheImportOfferPdu {
                cache_entries: Vec::new(),
            }),
        ];
        let outcome = diff.send(&server.uncompressed(&unhandled));
        let outcome = outcome.assert_same();
        assert_eq!(outcome.calls.len(), 2);
        assert!(
            outcome
                .calls
                .iter()
                .all(|call| matches!(call, Call::Unhandled(_)))
        );

        let avc444 = frame_pdus(1, wire_pdu(Codec1Type::Avc444, vec![0; 16]));
        let outcome = diff.send(&server.uncompressed(&avc444));
        outcome.assert_same();
    }

    /// A payload no ZGFX decoder accepts: its descriptor is neither single
    /// nor multipart.
    const NOT_ZGFX: [u8; 3] = [0x00, 0x01, 0x02];

    // A message that does not decompress is rejected as upstream rejects it,
    // also when the decompressor wrote part of it to its history first; the
    // stream continues the same way afterwards.
    #[test]
    fn a_message_that_does_not_decompress_is_rejected_as_upstream_rejects_it() {
        let (mut diff, mut server) = opened(Decoder::None, &without_avc());

        let rejected = diff.send(&NOT_ZGFX);
        let rejected = rejected.assert_same();
        assert!(rejected.replies.is_err());

        // A multipart message that declares one byte more than its segments
        // hold: the segments reach the history, then the size check fails.
        let mut wrong_size = server.uncompressed(&large_frame(1));
        assert_eq!(wrong_size[0], MULTIPART);
        let declared = u32::from_le_bytes(wrong_size[3..7].try_into().unwrap());
        wrong_size[3..7].copy_from_slice(&(declared + 1).to_le_bytes());
        let rejected = diff.send(&wrong_size);
        let rejected = rejected.assert_same();
        assert!(rejected.replies.is_err());
        assert!(rejected.calls.is_empty());

        let after = server.compressed(&uncompressed_frame(2));
        assert_eq!(acknowledged(diff.send(&after).assert_same()), [2]);
    }

    // A message with a truncated PDU or a PDU of an unknown type is rejected
    // as a whole: no PDU of it is handled, through the tap as upstream alone.
    #[test]
    fn a_message_with_an_undecodable_pdu_is_rejected_before_any_pdu_is_handled() {
        let (mut diff, mut server) = opened(Decoder::None, &without_avc());
        let fill = GfxPdu::SolidFill(SolidFillPdu {
            surface_id: 1,
            fill_pixel: Color {
                b: 1,
                g: 2,
                r: 3,
                xa: 255,
            },
            rectangles: vec![rect(0, 0, 8, 8)],
        });

        let mut truncated = ServerStream::message(std::slice::from_ref(&fill));
        let end = ServerStream::message(&[GfxPdu::EndFrame(EndFramePdu { frame_id: 1 })]);
        truncated.extend_from_slice(&end[..end.len() - 1]);
        let rejected = diff.send(&server.uncompressed_bytes(&truncated));
        let rejected = rejected.assert_same();
        assert!(rejected.replies.is_err());
        assert!(rejected.calls.is_empty(), "{:?}", rejected.calls);

        // RDPGFX_HEADER with command id 0xFFFF and an 8-byte length.
        let mut unknown = ServerStream::message(&[fill]);
        unknown.extend_from_slice(&[0xFF, 0xFF, 0, 0, 8, 0, 0, 0]);
        let rejected = diff.send(&server.uncompressed_bytes(&unknown));
        let rejected = rejected.assert_same();
        assert!(rejected.replies.is_err());
        assert!(rejected.calls.is_empty(), "{:?}", rejected.calls);
    }

    // A PDU upstream fails to handle stops the message where upstream stops
    // it: the PDUs before it are handled, the replies are dropped.
    #[test]
    fn a_pdu_that_fails_mid_message_stops_the_message_as_upstream_does() {
        let (mut diff, mut server) = opened(Decoder::None, &without_avc());
        let mut to_unknown_surface = wire_pdu(
            Codec1Type::Uncompressed,
            uncompressed_payload(&expected_rgba(W, H)),
        );
        to_unknown_surface.surface_id = 9;
        let mut pdus = uncompressed_frame(1);
        pdus.extend(frame_pdus(2, to_unknown_surface));
        let rejected = diff.send(&server.uncompressed(&pdus));
        let rejected = rejected.assert_same();
        assert!(rejected.replies.is_err());
        assert!(
            rejected.calls.contains(&Call::FrameComplete(1)),
            "the first frame is handled: {:?}",
            rejected.calls.len()
        );
    }

    // After the channel closes, every message is rejected, whether it holds
    // PDUs, none, or does not decompress.
    #[test]
    fn a_closed_channel_rejects_messages_through_the_tap_as_upstream_does() {
        let (mut diff, mut server) = opened(Decoder::None, &without_avc());
        assert_eq!(diff.close().assert_same().calls, [Call::Close]);

        let frame = diff.send(&server.uncompressed(&uncompressed_frame(1)));
        let closed = frame.assert_same();
        assert!(closed.replies.is_err());
        assert!(closed.calls.is_empty());

        let empty = diff.send(&server.uncompressed(&[]));
        assert!(empty.assert_same().replies.is_err());

        let not_zgfx = diff.send(&NOT_ZGFX);
        let not_zgfx = not_zgfx.assert_same();
        assert_eq!(
            not_zgfx.replies.as_ref().err(),
            closed.replies.as_ref().err(),
            "the closed channel's error, not the decompressor's"
        );
    }

    // During a protocol reset upstream closes the channel when a message
    // fails; the tap's inner client must close as well.
    #[test]
    fn a_failure_during_a_protocol_reset_closes_the_channel_through_the_tap() {
        let reset_capable = CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::SMALL_CACHE,
        };
        let (mut diff, mut server) = opened(Decoder::None, &reset_capable);
        let (direct, tapped) = diff.pipelines();
        let advertise = direct.request_protocol_reset();
        assert!(advertise.is_some(), "V10.7 allows a protocol reset");
        assert_eq!(advertise, tapped.request_protocol_reset());

        let rejected = diff.send(&NOT_ZGFX);
        assert!(rejected.assert_same().replies.is_err());

        let confirm_after_failure = diff.send(&server.uncompressed(&[confirm(&reset_capable)]));
        let closed = confirm_after_failure.assert_same();
        assert!(
            closed.replies.is_err(),
            "the failed reset closed the channel"
        );
    }
}

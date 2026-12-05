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
//! H.264 decoder and decodes every AVC420 update itself, in arrival order
//! (task 2.4); everything else goes to the upstream client, re-wrapped as
//! uncompressed ZGFX segments. For now every picture takes the CPU mode
//! ([`cpu`]): it is converted with upstream's own function and written into
//! the upstream surface as uncompressed updates, so the upstream compositor,
//! its cache and its surface copies hold the true pixels, as without the tap.

use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_core::{
    DecodeResult, Encode as _, ReadCursor, WriteBuf, decode_cursor, encode_buf, impl_as_any,
};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_egfx::CHANNEL_NAME;
use ironrdp_egfx::client::{BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{Avc420BitmapStream, Codec1Type, GfxPdu, WireToSurface1Pdu};
use ironrdp_graphics::zgfx;
use ironrdp_pdu::{PduError, PduErrorKind, PduResult, decode_err, encode_err};

use crate::rdp::h264::picture::PictureDecoder;

mod cpu;

/// Capacity of the decompressed-message buffer kept between messages; the
/// upstream client keeps the same.
const KEPT_MESSAGE_CAPACITY: usize = 16 * 1024;

/// The most bytes upstream's ZGFX decompressor accepts from one payload
/// (`MAX_DECOMPRESSED_TOTAL`, private in ironrdp-graphics 0.11; re-check on a
/// version change). The pictures the tap writes are sent in payloads within
/// it.
const PAYLOAD_LIMIT: usize = 256 * 1024 * 1024;

/// What the upstream client's decoder answers when asked to decode: it must
/// never be, the tap decodes every H.264 update.
const NOT_FOR_DECODING: &str = "bug: the upstream graphics client was asked to decode H.264, \
     which the graphics tap decodes itself";

/// The connection's picture decoder, shared by the tap, which decodes with
/// it, and the stand-in the upstream client holds, which passes upstream's
/// readiness check and resets on to it. Empty without H.264, and once
/// upstream dropped a decoder that was not ready.
type SharedDecoder = Arc<Mutex<Option<Box<dyn PictureDecoder>>>>;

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
struct CapabilityOnlyDecoder {
    decoder: SharedDecoder,
}

impl H264Decoder for CapabilityOnlyDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg(NOT_FOR_DECODING))
    }

    fn decode_yuv420(&mut self, _data: &[u8]) -> DecoderResult<Yuv420Frame> {
        Err(DecoderError::msg(NOT_FOR_DECODING))
    }

    /// AVC444 is not the tap's yet (task 2.5): upstream hands its updates to
    /// the handler undecoded, which refuses them as not offered. The tap is
    /// installed only with AVC420 in force, whose capability sets promise no
    /// AVC444, so the sets advertised do not depend on this answer.
    fn supports_yuv420(&self) -> bool {
        false
    }

    /// Upstream drops a decoder that is not ready and then skips every AVC420
    /// update; the real decoder is dropped with it, and the tap hands those
    /// updates to upstream.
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
        if let Some(decoder) = lock(&self.decoder).as_mut() {
            decoder.reset();
        }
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

/// What the tap does with one AVC420 update.
enum Handling {
    /// Upstream gets the PDU as it came: it ignores it during a protocol
    /// reset, refuses it for an unknown surface or a reversed rectangle, and
    /// skips it without a decoder.
    Upstream,
    /// Decoded and written into the upstream surface as uncompressed updates.
    Written,
    /// Not decodable: dropped and counted, as upstream drops it.
    Dropped,
}

/// The graphics channel's processor, in front of the upstream client.
///
/// Transparency: for every payload the tap returns what the upstream client
/// alone returns, with the same handler calls (the codec as
/// [`UpdateCodec`] reports it) and the same calls of the H.264 decoder,
/// including the failures. Upstream's decompressor only ever sees
/// uncompressed segments, whose bytes it writes to its history; it never
/// reads that history, because only compressed segments refer to it.
///
/// Forwarding: the PDUs of a message go to upstream as runs of consecutive
/// PDUs, one re-wrapped payload per run, so that upstream decodes a run
/// before it handles any PDU of it and returns its replies in order. A
/// message without AVC420 updates is one run. An AVC420 update ends a run:
/// the PDUs before it reach upstream first, so that it meets the surfaces
/// and the decoder as upstream alone would; its pictures follow as a run of
/// their own. When a run fails, the message fails and the replies of its
/// earlier runs are dropped, as upstream drops every reply of a payload in
/// which a PDU fails.
pub struct GfxTap {
    inner: GraphicsPipelineClient,
    decoder: SharedDecoder,
    codec: UpdateCodec,
    decompressor: zgfx::Decompressor,
    /// The decompressed message; its allocation is reused across messages.
    message: Vec<u8>,
    /// The uncompressed updates of a picture; reused.
    pictures: WriteBuf,
    /// The pixels of one update; reused.
    pixels: Vec<u8>,
    /// AVC420 updates the tap dropped because they did not decode.
    dropped: u64,
}

impl GfxTap {
    /// A tap that owns `decoder`, the connection's H.264 decoder if it has
    /// one, in front of an upstream client whose handler `handler` makes. The
    /// handler gets the [`UpdateCodec`] to report codecs with.
    pub fn new(
        handler: impl FnOnce(UpdateCodec) -> Box<dyn GraphicsPipelineHandler>,
        decoder: Option<Box<dyn PictureDecoder>>,
    ) -> Self {
        let codec = UpdateCodec::default();
        let shared: SharedDecoder = Arc::new(Mutex::new(None));
        let stand_in = decoder.map(|decoder| {
            *lock(&shared) = Some(decoder);
            Box::new(CapabilityOnlyDecoder {
                decoder: Arc::clone(&shared),
            }) as Box<dyn H264Decoder>
        });
        Self {
            inner: GraphicsPipelineClient::new(handler(codec.clone()), stand_in),
            decoder: shared,
            codec,
            decompressor: zgfx::Decompressor::new(),
            message: Vec::new(),
            pictures: WriteBuf::new(),
            pixels: Vec::new(),
            dropped: 0,
        }
    }

    /// The upstream client, for `composite_graphics_pipeline`.
    pub fn pipeline_mut(&mut self) -> &mut GraphicsPipelineClient {
        &mut self.inner
    }

    /// The lifetime number of updates dropped after a decoding failure, as
    /// upstream's `dropped_updates` counts them without the tap.
    pub fn dropped_updates(&self) -> u64 {
        self.inner.dropped_updates().saturating_add(self.dropped)
    }

    /// Hands `run` of the decompressed message to upstream as one payload and
    /// returns upstream's replies.
    fn forward(&mut self, channel_id: u32, run: Range<usize>) -> PduResult<Vec<DvcMessage>> {
        let payload = zgfx::wrap_uncompressed(&self.message[run]);
        self.inner.process(channel_id, &payload)
    }

    /// Hands the PDUs of the decompressed message, walked as `walk`, to
    /// upstream, and decodes its AVC420 updates in their place.
    fn forward_pdus(&mut self, channel_id: u32, walk: Walk) -> PduResult<Vec<DvcMessage>> {
        if walk.updates.is_empty() {
            // One run. A message without PDUs is forwarded as well, so that
            // upstream answers it as it would (with an error on a closed
            // channel).
            return self.forward(channel_id, 0..walk.end);
        }
        let mut replies = Vec::new();
        let mut run_start = 0;
        let mut forwarded = false;
        for update in walk.updates {
            // Upstream's state where upstream alone meets the update; the
            // first forward also finds a closed channel before any decoding.
            if run_start < update.span.start || !forwarded {
                replies.extend(self.forward(channel_id, run_start..update.span.start)?);
                forwarded = true;
            }
            run_start = update.span.start;
            match self.take_avc420(channel_id, &update.pdu, &mut replies)? {
                Handling::Upstream => {}
                Handling::Written | Handling::Dropped => run_start = update.span.end,
            }
        }
        if run_start < walk.end {
            replies.extend(self.forward(channel_id, run_start..walk.end)?);
        }
        Ok(replies)
    }

    /// Takes over the AVC420 update `pdu` where upstream alone would decode
    /// it, which upstream's state shows: the surface exists, the destination
    /// is ordered, no protocol reset is pending and a decoder is there. The
    /// pictures' replies (none) join `replies`.
    fn take_avc420(
        &mut self,
        channel_id: u32,
        pdu: &WireToSurface1Pdu,
        replies: &mut Vec<DvcMessage>,
    ) -> PduResult<Handling> {
        let resetting = !self.inner.is_active() && self.inner.negotiated_capabilities().is_some();
        let destination = &pdu.destination_rectangle;
        let ordered =
            destination.left <= destination.right && destination.top <= destination.bottom;
        let surface = match self.inner.get_surface(pdu.surface_id) {
            Some(surface) if ordered && !resetting => (surface.width, surface.height),
            _ => return Ok(Handling::Upstream),
        };
        let frame = {
            let mut decoder = lock(&self.decoder);
            let Some(decoder) = decoder.as_mut() else {
                return Ok(Handling::Upstream);
            };
            avc420_picture(decoder.as_mut(), &pdu.bitmap_data)
        };
        let (frame, regions) = match frame {
            Ok(decoded) => decoded,
            Err(why) => {
                self.drop_update(pdu, &why);
                return Ok(Handling::Dropped);
            }
        };
        let picture = (frame.width(), frame.height());
        match cpu::pieces(destination, &regions, surface, picture) {
            Ok(pieces) => {
                replies.extend(self.write(channel_id, pdu.surface_id, &pieces, &frame)?);
                Ok(Handling::Written)
            }
            Err(why) => {
                self.drop_update(pdu, &why);
                Ok(Handling::Dropped)
            }
        }
    }

    /// Writes `pieces` of `frame` into surface `surface_id` of the upstream
    /// client as uncompressed updates, in payloads upstream's decompressor
    /// accepts; a piece too large for one is written in bands of rows.
    fn write(
        &mut self,
        channel_id: u32,
        surface_id: u16,
        pieces: &[cpu::Piece],
        frame: &DecodedFrame,
    ) -> PduResult<Vec<DvcMessage>> {
        let mut replies = Vec::new();
        self.pictures.clear();
        for piece in pieces {
            for band in piece.bands(piece.rows_within(PAYLOAD_LIMIT)) {
                let pixels = std::mem::take(&mut self.pixels);
                let update = cpu::uncompressed_update(surface_id, &band, frame, pixels);
                if self.pictures.filled_len() > 0
                    && self.pictures.filled_len().saturating_add(update.size()) > PAYLOAD_LIMIT
                {
                    replies.extend(self.write_pictures(channel_id)?);
                }
                // An update within the limit encodes; the error is not
                // reachable from the wire.
                encode_buf(&update, &mut self.pictures).map_err(|error| encode_err!(error))?;
                self.pixels = cpu::into_pixels(update);
            }
        }
        if self.pictures.filled_len() > 0 {
            replies.extend(self.write_pictures(channel_id)?);
        }
        Ok(replies)
    }

    /// Hands the pictures written so far to upstream as one payload, and has
    /// the handler report them as AVC420.
    fn write_pictures(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        let payload = zgfx::wrap_uncompressed(self.pictures.filled());
        self.pictures.clear();
        self.codec.writing(Codec1Type::Avc420);
        let replies = self.inner.process(channel_id, &payload);
        self.codec.written();
        replies
    }

    /// Counts an update the tap could not decode, and logs it as upstream
    /// logs its own drops: the first, then every 64th.
    fn drop_update(&mut self, pdu: &WireToSurface1Pdu, why: &cpu::Dropped) {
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
        match self.inner.process(channel_id, &[]) {
            Err(rejected) if !matches!(rejected.kind(), PduErrorKind::Decode) => rejected,
            _ => error,
        }
    }
}

/// Decodes the AVC420 bitmap stream `bitmap` with `decoder` and converts the
/// picture with upstream's function; the picture and the stream's region
/// rectangles.
fn avc420_picture(
    decoder: &mut dyn PictureDecoder,
    bitmap: &[u8],
) -> Result<(DecodedFrame, Vec<ironrdp_pdu::geometry::ExclusiveRectangle>), cpu::Dropped> {
    let stream = decode_cursor::<Avc420BitmapStream<'_>>(&mut ReadCursor::new(bitmap))
        .map_err(cpu::Dropped::Stream)?;
    let picture = decoder.decode(stream.data).map_err(cpu::Dropped::Decoder)?;
    let frame = cpu::upstream_frame(picture).map_err(cpu::Dropped::Decoder)?;
    Ok((frame.to_rgba(), stream.rectangles))
}

impl fmt::Debug for GfxTap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GfxTap")
            .field("message_len", &self.message.len())
            .field("dropped", &self.dropped)
            .finish_non_exhaustive()
    }
}

/// An AVC420 update of a message and where it lies in the message.
struct Avc420Update {
    span: Range<usize>,
    pdu: WireToSurface1Pdu,
}

/// The PDUs of a decompressed message as upstream's `GfxPdu` decoder
/// delimits them (it reads each body to its end and does not skip by the
/// header's length field): where the last ends, and the AVC420 updates.
struct Walk {
    end: usize,
    updates: Vec<Avc420Update>,
}

/// Walks a decompressed message. It fails where upstream fails to decode the
/// message. Upstream decodes every PDU of a payload before it handles any,
/// so the walk covers the whole message before anything is forwarded or
/// decoded; a message split into several runs is then still accepted or
/// rejected as a whole.
fn walk(message: &[u8]) -> DecodeResult<Walk> {
    let mut cursor = ReadCursor::new(message);
    let mut updates = Vec::new();
    while !cursor.is_empty() {
        let start = cursor.pos();
        if let GfxPdu::WireToSurface1(pdu) = decode_cursor::<GfxPdu>(&mut cursor)?
            && pdu.codec_id == Codec1Type::Avc420
        {
            updates.push(Avc420Update {
                span: start..cursor.pos(),
                pdu,
            });
        }
    }
    Ok(Walk {
        end: cursor.pos(),
        updates,
    })
}

impl_as_any!(GfxTap);

impl DvcProcessor for GfxTap {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.inner.start(channel_id)
    }

    fn close(&mut self, channel_id: u32) {
        self.inner.close(channel_id);
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.message.clear();
        self.message.shrink_to(KEPT_MESSAGE_CAPACITY);
        if let Err(error) = self.decompressor.decompress(payload, &mut self.message) {
            return Err(self.reject_undecompressed(channel_id, decode_err!(error)));
        }
        match walk(&self.message) {
            Ok(walk) => self.forward_pdus(channel_id, walk),
            // Upstream decodes the same bytes with the same decoder, fails
            // on the same PDU and takes its own failure path.
            Err(_) => self.forward(channel_id, 0..self.message.len()),
        }
    }
}

impl DvcClientProcessor for GfxTap {}

#[cfg(test)]
mod avc420_tests;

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
        let mut diff = Differential::new(decoder);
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

        let tap = super::GfxTap::new(|_| Box::new(Silent), None);
        assert_eq!(tap.channel_name(), ironrdp_egfx::CHANNEL_NAME);
    }

    // The walk delimits each PDU where upstream's decoder does, finds the
    // AVC420 updates and only those, and fails where upstream fails.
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
        let mut pdus = uncompressed_frame(1);
        pdus.extend(frame_pdus(2, avc420(2)));
        pdus.push(GfxPdu::WireToSurface1(wire_pdu(
            Codec1Type::Avc444,
            vec![0; 16],
        )));
        pdus.push(GfxPdu::WireToSurface1(avc420(3)));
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
        let found: Vec<_> = walk
            .updates
            .iter()
            .map(|update| (update.span.clone(), update.pdu.clone()))
            .collect();
        assert_eq!(
            found,
            [(spans[4].clone(), avc420(2)), (spans[7].clone(), avc420(3))]
        );
        let empty = super::walk(&[]).unwrap();
        assert_eq!((empty.end, empty.updates.len()), (0, 0));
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

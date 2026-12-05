//! The graphics tap (spec rdp-h264-zero-copy, design "GfxTap"): a channel
//! processor of 1-1's own under the graphics channel's name, in front of
//! upstream's `GraphicsPipelineClient`. This is the placement upstream
//! documents for an application that runs the pipeline itself
//! (`ironrdp_session::composite_graphics_pipeline`): the application then
//! composites the pipeline into its image, which is why the tap hands the
//! client out with [`GfxTap::pipeline_mut`].
//!
//! The tap decompresses each message with a ZGFX decompressor of its own,
//! walks its PDUs with upstream's `GfxPdu` decoder and hands them to the
//! upstream client again, re-wrapped as uncompressed ZGFX segments. At this
//! stage every PDU goes to upstream; the H.264 updates are taken out of the
//! stream in later stages.

use std::fmt;
use std::ops::Range;

use ironrdp_core::{DecodeResult, ReadCursor, decode_cursor, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor};
use ironrdp_egfx::CHANNEL_NAME;
use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_egfx::pdu::GfxPdu;
use ironrdp_graphics::zgfx;
use ironrdp_pdu::{PduError, PduErrorKind, PduResult, decode_err};

/// Capacity of the decompressed-message buffer kept between messages; the
/// upstream client keeps the same.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the session installs the tap (task 2.3)")
)]
const KEPT_MESSAGE_CAPACITY: usize = 16 * 1024;

/// The graphics channel's processor, in front of the upstream client.
///
/// Transparency: for every payload the tap returns what the upstream client
/// alone returns, with the same handler and decoder calls, including the
/// failures. Upstream's decompressor only ever sees uncompressed segments,
/// whose bytes it writes to its history as the tap's decompressor did; it
/// never reads that history, because only compressed segments refer to it.
///
/// Forwarding: the PDUs of a message go to upstream as runs of consecutive
/// PDUs, one re-wrapped payload per run, so that upstream decodes a run
/// before it handles any PDU of it and returns its replies in order.
/// [`zgfx::wrap_uncompressed`] splits a run longer than one segment into a
/// multipart payload. Every PDU is forwarded at this stage, so a message is a
/// single run.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the session installs the tap (task 2.3)")
)]
pub struct GfxTap {
    inner: GraphicsPipelineClient,
    decompressor: zgfx::Decompressor,
    /// The decompressed message; its allocation is reused across messages.
    message: Vec<u8>,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the session installs the tap (task 2.3)")
)]
impl GfxTap {
    /// A tap in front of `inner`, which keeps its handler and decoder.
    pub fn new(inner: GraphicsPipelineClient) -> Self {
        Self {
            inner,
            decompressor: zgfx::Decompressor::new(),
            message: Vec::new(),
        }
    }

    /// The upstream client, for `composite_graphics_pipeline`.
    pub fn pipeline_mut(&mut self) -> &mut GraphicsPipelineClient {
        &mut self.inner
    }

    /// Hands `run` of the decompressed message to upstream as one payload and
    /// returns upstream's replies.
    fn forward(&mut self, channel_id: u32, run: Range<usize>) -> PduResult<Vec<DvcMessage>> {
        let payload = zgfx::wrap_uncompressed(&self.message[run]);
        self.inner.process(channel_id, &payload)
    }

    /// Hands the PDUs at `spans`, all of the decompressed message, to
    /// upstream. Every PDU is forwarded at this stage, so they form one run:
    /// the whole message. A message without PDUs is forwarded as well, so
    /// that upstream answers it as it would (with an error on a closed
    /// channel).
    fn forward_pdus(
        &mut self,
        channel_id: u32,
        spans: &[Range<usize>],
    ) -> PduResult<Vec<DvcMessage>> {
        let end = spans.last().map_or(0, |span| span.end);
        self.forward(channel_id, 0..end)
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

impl fmt::Debug for GfxTap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GfxTap")
            .field("message_len", &self.message.len())
            .finish_non_exhaustive()
    }
}

/// The byte range of each PDU of a decompressed message, in order, as
/// upstream's `GfxPdu` decoder delimits them (it reads each body to its end
/// and does not skip by the header's length field).
///
/// It fails where upstream fails to decode the message. Upstream decodes
/// every PDU of a payload before it handles any, so the walk covers the whole
/// message before anything is forwarded; a message split into several runs
/// is then still accepted or rejected as a whole.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the session installs the tap (task 2.3)")
)]
fn pdu_spans(message: &[u8]) -> DecodeResult<Vec<Range<usize>>> {
    let mut cursor = ReadCursor::new(message);
    let mut spans = Vec::new();
    while !cursor.is_empty() {
        let start = cursor.pos();
        decode_cursor::<GfxPdu>(&mut cursor)?;
        spans.push(start..cursor.pos());
    }
    Ok(spans)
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
        match pdu_spans(&self.message) {
            Ok(spans) => self.forward_pdus(channel_id, &spans),
            // Upstream decodes the same bytes with the same decoder, fails
            // on the same PDU and takes its own failure path.
            Err(_) => self.forward(channel_id, 0..self.message.len()),
        }
    }
}

impl DvcClientProcessor for GfxTap {}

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

    use crate::rdp::egfx::differential::{
        Call, Decoder, DecoderCall, Differential, Outcome, ServerStream,
    };
    use crate::rdp::egfx::tests::{
        H, W, clearcodec_payload, create_surface_pdu, expected_rgba, frame_pdus, full_rect,
        map_surface_pdu, planar_payload, reset_pdu, rgba_to_bgra, uncompressed_payload, wire_pdu,
    };

    /// A second, larger surface whose full update needs a multipart message.
    const LARGE: (u16, u16) = (256, 128);

    fn confirm(set: &CapabilitySet) -> GfxPdu {
        GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu(RawCapabilitySet::from(set)))
    }

    fn without_avc() -> CapabilitySet {
        CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::AVC_DISABLED | CapabilitiesV107Flags::SMALL_CACHE,
        }
    }

    fn with_avc420() -> CapabilitySet {
        CapabilitySet::V8_1 {
            flags: CapabilitiesV81Flags::AVC420_ENABLED | CapabilitiesV81Flags::SMALL_CACHE,
        }
    }

    fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
        ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        }
    }

    /// `commands` between a StartFrame and an EndFrame of `frame_id`.
    fn framed(frame_id: u32, commands: Vec<GfxPdu>) -> Vec<GfxPdu> {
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
    fn acknowledged(outcome: &Outcome) -> Vec<u32> {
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
    fn opened(decoder: Decoder, confirmed: &CapabilitySet) -> (Differential, ServerStream) {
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

    fn uncompressed_frame(frame_id: u32) -> Vec<GfxPdu> {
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
        use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};

        struct Silent;
        impl GraphicsPipelineHandler for Silent {}

        let tap = super::GfxTap::new(GraphicsPipelineClient::new(Box::new(Silent), None));
        assert_eq!(tap.channel_name(), ironrdp_egfx::CHANNEL_NAME);
    }

    // The walk finds each PDU where upstream's decoder finds it, and fails
    // where it fails.
    #[test]
    fn the_walk_delimits_the_pdus_as_upstream_decodes_them() {
        let pdus = uncompressed_frame(1);
        let message = ServerStream::message(&pdus);
        let mut expected = Vec::new();
        let mut start = 0;
        for pdu in &pdus {
            let end = start + ServerStream::message(std::slice::from_ref(pdu)).len();
            expected.push(start..end);
            start = end;
        }
        assert_eq!(super::pdu_spans(&message).unwrap(), expected);
        assert!(super::pdu_spans(&[]).unwrap().is_empty());
        assert!(super::pdu_spans(&message[..message.len() - 1]).is_err());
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

    // An AVC420 update is decoded by the inner client's decoder: the same
    // decoder calls, pictures and acknowledgements.
    #[test]
    fn avc420_updates_reach_the_inner_decoder_as_they_reach_upstream_alone() {
        let decoder = Decoder::Recording {
            width: W,
            height: H,
        };
        let mut diff = Differential::new(decoder);
        let started = diff.start();
        assert_eq!(
            started.assert_same().decoder_calls,
            [DecoderCall::WaitUntilReady]
        );
        let mut server = ServerStream::new();
        diff.send(&server.uncompressed(&[confirm(&with_avc420())]))
            .assert_same();
        diff.send(&server.compressed(&[
            reset_pdu(W, H),
            create_surface_pdu(W, H),
            map_surface_pdu(),
        ]))
        .assert_same();

        for frame_id in 1..=3_u8 {
            let access_unit = [0, 0, 0, 1, 0x65, frame_id];
            let regions = if frame_id == 2 {
                vec![Avc420Region::new(8, 8, 40, 30, 22, 100)]
            } else {
                vec![Avc420Region::full_frame(W, H, 22)]
            };
            let stream = encode_avc420_bitmap_stream(&regions, &access_unit);
            let frame = frame_pdus(u32::from(frame_id), wire_pdu(Codec1Type::Avc420, stream));
            let outcome = diff.send(&server.compressed(&frame));
            let outcome = outcome.assert_same();
            assert_eq!(acknowledged(outcome), [u32::from(frame_id)]);
            assert_eq!(
                outcome.decoder_calls,
                [DecoderCall::Decode(access_unit.to_vec())]
            );
        }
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

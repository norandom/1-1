//! AVC420 through the tap (spec rdp-h264-zero-copy, task 2.4): the tap owns
//! the connection's decoder and writes each picture into the upstream
//! surface in the CPU mode. Every step must give what upstream alone gives
//! with an identically behaving decoder: replies, the composited image and
//! regions, the handler's calls (the codec as the handler reports it), the
//! decoder's calls and the count of dropped updates.

use ironrdp_core::decode;
use ironrdp_egfx::decode::H264Decoder as _;
use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc420Region, Avc444BitmapStream, CacheToSurfacePdu, CapabilitiesV8Flags,
    CapabilitiesV107Flags, CapabilitySet, Codec1Type, Color, CreateSurfacePdu, DeleteSurfacePdu,
    Encoding, EndFramePdu, GfxPdu, PixelFormat, Point, QuantQuality, SolidFillPdu,
    SurfaceToCachePdu, SurfaceToSurfacePdu, WireToSurface1Pdu, encode_avc420_bitmap_stream,
};
use ironrdp_pdu::encode_vec;
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::tests::{
    LARGE, acknowledged, confirm, framed, opened, rect, uncompressed_frame, with_avc420,
};
use crate::rdp::codec_policy::CodecPolicy;
use crate::rdp::egfx::differential::{
    Call, Decoder, DecoderCall, Differential, FAILING, Fake, Outcome, Readiness, ServerStream,
};
use crate::rdp::egfx::tests::{
    H, W, clearcodec_payload, create_surface_pdu, expected_rgba, full_rect, map_surface_pdu,
    planar_payload, reset_pdu, rgba_to_bgra, solid_rgba, uncompressed_payload, wire_pdu,
};
use crate::store::connections::GraphicsChoice;

/// An access unit; the fake decoder's picture depends on its bytes.
pub(super) fn unit(n: u8) -> Vec<u8> {
    vec![0, 0, 0, 1, 0x65, n]
}

/// An access unit the fake decoder fails on.
pub(super) fn failing_unit() -> Vec<u8> {
    vec![FAILING, 0, 0, 1, 0x65]
}

pub(super) fn region(left: u16, top: u16, right: u16, bottom: u16) -> Avc420Region {
    Avc420Region::new(left, top, right, bottom, 22, 100)
}

/// An AVC420 update of `surface_id` to `destination`, with `regions`.
pub(super) fn avc420_to(
    surface_id: u16,
    destination: ExclusiveRectangle,
    regions: &[Avc420Region],
    unit: &[u8],
) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: destination,
        bitmap_data: encode_avc420_bitmap_stream(regions, unit),
    })
}

/// An AVC420 update of the whole of surface 1, with `regions`.
pub(super) fn avc420(regions: &[Avc420Region], unit: &[u8]) -> GfxPdu {
    avc420_to(1, full_rect(W, H), regions, unit)
}

/// The bitmap callbacks of an outcome: destination and reported codec.
pub(super) fn bitmaps(outcome: &Outcome) -> Vec<(ExclusiveRectangle, Codec1Type)> {
    outcome
        .calls
        .iter()
        .filter_map(|call| match call {
            Call::BitmapUpdated {
                destination, codec, ..
            } => Some((destination.clone(), *codec)),
            _ => None,
        })
        .collect()
}

/// The capability sets an outcome advertises.
pub(super) fn advertised(outcome: &Outcome) -> Vec<CapabilitySet> {
    let replies = outcome.replies.as_ref().expect("the channel starts");
    replies
        .iter()
        .flat_map(|reply| match decode::<GfxPdu>(reply) {
            Ok(GfxPdu::CapabilitiesAdvertise(advertise)) => advertise
                .0
                .iter()
                .filter_map(|raw| raw.parsed().expect("a known set"))
                .collect::<Vec<_>>(),
            other => panic!("not an advertisement: {other:?}"),
        })
        .collect()
}

pub(super) fn image(outcome: &Outcome) -> &[u8] {
    &outcome.composited.image.0
}

fn opened_avc420(fake: Fake) -> (Differential, ServerStream) {
    opened(Decoder::Same(fake), &with_avc420())
}

// The stand-in the upstream client holds refuses to decode, naming the bug,
// answers the capability filter as the decoders the tap owns (all of them
// return planes, task 2.5), and passes readiness and resets on to the tap's
// decoder.
#[test]
fn the_upstream_clients_decoder_never_decodes() {
    let shared: super::SharedDecoder = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut stand_in = super::CapabilityOnlyDecoder {
        decoder: shared,
        released: super::SharedReleases::default(),
    };
    for error in [
        stand_in
            .decode(&unit(1))
            .err()
            .map(|error| error.to_string()),
        stand_in
            .decode_yuv420(&unit(1))
            .err()
            .map(|error| error.to_string()),
    ] {
        let error = error.expect("an error, not a picture");
        assert!(error.contains("bug"), "{error}");
        assert!(error.contains("graphics tap"), "{error}");
    }
    assert!(
        stand_in.supports_yuv420(),
        "AVC444 is advertised as with the real decoder"
    );
    assert!(!stand_in.wait_until_ready(), "no decoder, not ready");
}

// The channel advertises the same sets through the tap as upstream alone,
// with a decoder that is ready and with one that is not, and calls the real
// decoder's `wait_until_ready` once, when the channel opens.
#[test]
fn the_advertised_sets_are_upstreams_with_a_ready_and_a_not_ready_decoder() {
    for (readiness, sets) in [
        (
            Readiness::Ready,
            CodecPolicy::new(GraphicsChoice::Avc420).egfx_caps(),
        ),
        (
            Readiness::NotReady,
            vec![CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            }],
        ),
    ] {
        let mut diff = Differential::new(Decoder::Same(Fake {
            readiness,
            ..Fake::planes(W, H)
        }));
        let started = diff.start();
        let started = started.assert_same();
        assert_eq!(advertised(started), sets, "{readiness:?}");
        assert_eq!(started.decoder_calls, [DecoderCall::WaitUntilReady]);
    }
}

// A decoder that is not ready is dropped, as upstream drops it: AVC420
// updates are skipped without a decoder call, also when the server sends
// them although no AVC set was advertised.
#[test]
fn avc420_after_a_decoder_that_was_not_ready_is_skipped_as_upstream_skips_it() {
    let (mut diff, mut server) = opened_avc420(Fake {
        readiness: Readiness::NotReady,
        ..Fake::planes(W, H)
    });
    let base = diff.send(&server.uncompressed(&uncompressed_frame(1)));
    let base = image(base.assert_same()).to_vec();
    let skipped = diff.send(&server.compressed(&framed(2, vec![avc420(&[], &unit(1))])));
    let skipped = skipped.assert_same();
    assert_eq!(acknowledged(skipped), [2]);
    assert!(skipped.decoder_calls.is_empty());
    assert!(bitmaps(skipped).is_empty());
    assert_eq!(image(skipped), base);
    // A malformed stream is still counted, by upstream's own check.
    let malformed = GfxPdu::WireToSurface1(wire_pdu(Codec1Type::Avc420, vec![9, 0, 0]));
    let counted = diff.send(&server.uncompressed(&framed(3, vec![malformed])));
    assert_eq!(counted.assert_same().dropped, 1);
}

// One, several and no region rectangles: the same pixels, callbacks (AVC420
// as the handler reports it) and decoder calls as upstream alone.
#[test]
fn avc420_pictures_paint_as_upstream_alone_paints_them() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));

    let whole =
        diff.send(&server.compressed(&framed(1, vec![avc420(&[region(0, 0, W, H)], &unit(1))])));
    let whole = whole.assert_same();
    assert_eq!(acknowledged(whole), [1]);
    assert_eq!(whole.decoder_calls, [DecoderCall::DecodeYuv420(unit(1))]);
    assert_eq!(bitmaps(whole), [(full_rect(W, H), Codec1Type::Avc420)]);
    assert_eq!(whole.dropped, 0);
    let first = image(whole).to_vec();
    assert!(
        first.iter().any(|byte| *byte != 0),
        "the picture is painted"
    );

    let several = [
        region(0, 0, 16, 16),
        region(8, 8, 40, 30),
        region(50, 2, 64, 9),
    ];
    let step = diff.send(&server.compressed(&framed(2, vec![avc420(&several, &unit(2))])));
    let step = step.assert_same();
    assert_eq!(
        bitmaps(step),
        [
            (rect(0, 0, 16, 16), Codec1Type::Avc420),
            (rect(8, 8, 40, 30), Codec1Type::Avc420),
            (rect(50, 2, 64, 9), Codec1Type::Avc420),
        ]
    );
    assert_ne!(image(step), first, "the regions changed");

    // Without region rectangles: the destination, from the picture's origin.
    let none = avc420_to(1, rect(10, 20, 40, 44), &[], &unit(3));
    let step = diff.send(&server.compressed(&framed(3, vec![none])));
    let step = step.assert_same();
    assert_eq!(bitmaps(step), [(rect(10, 20, 40, 44), Codec1Type::Avc420)]);
    assert_eq!(step.dropped, 0);
}

// Rectangles at the surface's edge, partly or wholly outside it, empty or
// reversed are clipped and skipped as upstream clips and skips them; a
// destination larger than the surface is painted as upstream paints it.
#[test]
fn rectangles_at_and_beyond_the_surface_edge_are_clipped_as_upstream_clips_them() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W + 16, H + 16));
    let regions = [
        region(0, 0, 1, 1),
        region(W - 1, H - 1, W, H),
        region(48, 40, W + 10, H + 10),
        region(W, 0, W + 8, 8),
        region(10, 10, 10, 20),
        region(30, 30, 20, 40),
    ];
    let step = diff.send(&server.compressed(&framed(1, vec![avc420(&regions, &unit(1))])));
    let step = step.assert_same();
    assert_eq!(
        bitmaps(step),
        [
            (rect(0, 0, 1, 1), Codec1Type::Avc420),
            (rect(W - 1, H - 1, W, H), Codec1Type::Avc420),
            (rect(48, 40, W, H), Codec1Type::Avc420),
        ]
    );
    // Upstream only warns about a destination beyond the surface; without
    // region rectangles it paints it whole, clipped by the compositor.
    let beyond = avc420_to(1, rect(32, 32, W + 16, H + 16), &[], &unit(2));
    let step = diff.send(&server.compressed(&framed(2, vec![beyond])));
    let step = step.assert_same();
    assert_eq!(
        bitmaps(step),
        [(rect(32, 32, W + 16, H + 16), Codec1Type::Avc420)]
    );
    // A destination without area paints nothing but is still an update.
    let empty = avc420_to(1, rect(5, 5, 5, 9), &[], &unit(3));
    let step = diff.send(&server.compressed(&framed(3, vec![empty])));
    assert_eq!(
        bitmaps(step.assert_same()),
        [(rect(5, 5, 5, 9), Codec1Type::Avc420)]
    );
}

/// Opens the channel with surface 1 of `surface` size mapped at the origin.
fn opened_with_surface(fake: Fake, surface: (u16, u16)) -> (Differential, ServerStream) {
    let mut diff = Differential::new(Decoder::Same(fake));
    let mut server = ServerStream::new();
    diff.start().assert_same();
    diff.send(&server.uncompressed(&[confirm(&with_avc420())]))
        .assert_same();
    let (width, height) = surface;
    diff.send(&server.uncompressed(&[
        reset_pdu(width, height),
        create_surface_pdu(width, height),
        map_surface_pdu(),
    ]))
    .assert_same();
    (diff, server)
}

// Pictures larger than their destination (whole macroblocks, as 1088 rows
// for 1080), odd sizes, and a picture smaller than the destination, which
// upstream drops and counts.
#[test]
fn larger_odd_and_too_small_pictures_are_cropped_or_dropped_as_upstream_does() {
    for (picture, surface) in [
        ((64, 80), (64, 72)),
        ((48, 32), (37, 21)),
        ((33, 17), (33, 17)),
    ] {
        let (mut diff, mut server) =
            opened_with_surface(Fake::planes(picture.0, picture.1), surface);
        let (width, height) = surface;
        let whole = avc420_to(1, full_rect(width, height), &[], &unit(1));
        let regions = [
            region(0, 0, width, height),
            region(3, 1, width + 9, height + 9),
        ];
        let regioned = avc420_to(1, full_rect(width, height), &regions, &unit(2));
        for (frame_id, update) in [(1, whole), (2, regioned)] {
            let step = diff.send(&server.compressed(&framed(frame_id, vec![update])));
            let step = step.assert_same();
            assert_eq!(acknowledged(step), [frame_id], "{picture:?} {surface:?}");
            assert_eq!(step.dropped, 0);
            assert!(!bitmaps(step).is_empty());
        }
    }

    let (mut diff, mut server) = opened_with_surface(Fake::planes(40, 30), (64, 48));
    let too_large = avc420_to(1, full_rect(64, 48), &[region(0, 0, 8, 8)], &unit(1));
    let step = diff.send(&server.compressed(&framed(1, vec![too_large])));
    let step = step.assert_same();
    assert_eq!(step.dropped, 1, "dropped and counted");
    assert_eq!(step.decoder_calls, [DecoderCall::DecodeYuv420(unit(1))]);
    assert!(bitmaps(step).is_empty());
    assert_eq!(acknowledged(step), [1], "the frame goes on");
}

pub(super) fn clearcodec(destination: ExclusiveRectangle, value: [u8; 3]) -> GfxPdu {
    let (width, height) = (
        destination.right - destination.left,
        destination.bottom - destination.top,
    );
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::ClearCodec,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: destination,
        bitmap_data: clearcodec_payload(
            &rgba_to_bgra(&solid_rgba(width, height, value)),
            width,
            height,
        ),
    })
}

pub(super) fn planar(destination: ExclusiveRectangle, value: [u8; 3]) -> GfxPdu {
    let (width, height) = (
        destination.right - destination.left,
        destination.bottom - destination.top,
    );
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Planar,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: destination,
        bitmap_data: planar_payload(&solid_rgba(width, height, value), width, height, true),
    })
}

pub(super) fn uncompressed(destination: ExclusiveRectangle, value: [u8; 3]) -> GfxPdu {
    let (width, height) = (
        destination.right - destination.left,
        destination.bottom - destination.top,
    );
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: destination,
        bitmap_data: uncompressed_payload(&solid_rgba(width, height, value)),
    })
}

pub(super) fn solid_fill(rectangles: Vec<ExclusiveRectangle>) -> GfxPdu {
    GfxPdu::SolidFill(SolidFillPdu {
        surface_id: 1,
        fill_pixel: Color {
            b: 30,
            g: 160,
            r: 220,
            xa: 255,
        },
        rectangles,
    })
}

// AVC420 between other codecs in one frame, each drawing over the other:
// every update lands in order, so the last writer wins as without the tap.
#[test]
fn avc420_between_other_codecs_overlapping_the_same_area_paints_in_order() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    let commands = vec![
        clearcodec(rect(0, 0, 32, 32), [200, 10, 10]),
        avc420(&[region(16, 16, 48, 48)], &unit(1)),
        planar(rect(24, 24, 40, 40), [10, 200, 10]),
        avc420(&[region(0, 0, 20, 20), region(36, 36, 64, 64)], &unit(2)),
        uncompressed(rect(8, 8, 24, 24), [10, 10, 200]),
        solid_fill(vec![rect(40, 40, 56, 56)]),
        avc420(&[region(30, 0, 64, 30)], &unit(3)),
    ];
    let step = diff.send(&server.compressed(&framed(1, commands)));
    let step = step.assert_same();
    assert_eq!(acknowledged(step), [1]);
    assert_eq!(
        step.decoder_calls,
        [
            DecoderCall::DecodeYuv420(unit(1)),
            DecoderCall::DecodeYuv420(unit(2)),
            DecoderCall::DecodeYuv420(unit(3)),
        ]
    );
    assert_eq!(
        bitmaps(step)
            .iter()
            .map(|(_, codec)| *codec)
            .collect::<Vec<_>>(),
        [
            Codec1Type::ClearCodec,
            Codec1Type::Avc420,
            Codec1Type::Planar,
            Codec1Type::Avc420,
            Codec1Type::Avc420,
            Codec1Type::Uncompressed,
            Codec1Type::Avc420,
        ]
    );
}

// Several AVC420 updates in one message, a message that starts with one,
// two in a row, and updates across messages: decoded once each, in order.
#[test]
fn several_avc420_updates_in_one_message_and_across_messages_decode_in_order() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    let mut message = framed(
        1,
        vec![
            avc420(&[region(0, 0, 32, 32)], &unit(1)),
            avc420(&[region(32, 32, 64, 64)], &unit(2)),
        ],
    );
    message.extend(framed(2, vec![avc420(&[], &unit(3))]));
    let step = diff.send(&server.compressed(&message));
    let step = step.assert_same();
    assert_eq!(acknowledged(step), [1, 2]);
    assert_eq!(step.decoder_calls.len(), 3);

    // A message whose first PDU is an AVC420 update, then the frame's end.
    let start = framed(3, Vec::new());
    diff.send(&server.uncompressed(&start[..1])).assert_same();
    let first = diff.send(&server.uncompressed(&[
        avc420(&[region(4, 4, 12, 12)], &unit(4)),
        avc420(&[region(12, 12, 20, 20)], &unit(5)),
        start[1].clone(),
    ]));
    let first = first.assert_same();
    assert_eq!(acknowledged(first), [3]);
    assert_eq!(
        first.decoder_calls,
        [
            DecoderCall::DecodeYuv420(unit(4)),
            DecoderCall::DecodeYuv420(unit(5))
        ]
    );

    for frame_id in 4..=6_u8 {
        let step = diff.send(&server.compressed(&framed(
            u32::from(frame_id),
            vec![avc420(&[region(0, 0, W, H)], &unit(frame_id))],
        )));
        assert_eq!(acknowledged(step.assert_same()), [u32::from(frame_id)]);
    }
}

// A surface copy, a second surface's copy and a cache store and restore
// whose source an AVC420 picture filled read the picture's pixels, in the
// same message and in a later one.
#[test]
fn copies_and_the_cache_read_what_avc420_painted() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    let second = GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id: 2,
        width: 32,
        height: 32,
        pixel_format: PixelFormat::XRgb,
    });
    diff.send(&server.uncompressed(&[second])).assert_same();
    let reads = |source: ExclusiveRectangle| {
        vec![
            GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                source_surface_id: 1,
                destination_surface_id: 1,
                source_rectangle: source.clone(),
                destination_points: vec![Point { x: 40, y: 40 }, Point { x: 0, y: 48 }],
            }),
            GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                source_surface_id: 1,
                destination_surface_id: 2,
                source_rectangle: source.clone(),
                destination_points: vec![Point { x: 1, y: 1 }],
            }),
            // Back from the unmapped surface, so that the image shows it.
            GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                source_surface_id: 2,
                destination_surface_id: 1,
                source_rectangle: rect(0, 0, 18, 18),
                destination_points: vec![Point { x: 20, y: 44 }],
            }),
            GfxPdu::SurfaceToCache(SurfaceToCachePdu {
                surface_id: 1,
                cache_key: 0x0102_0304_0506_0708,
                cache_slot: 2,
                source_rectangle: source,
            }),
            GfxPdu::CacheToSurface(CacheToSurfacePdu {
                cache_slot: 2,
                surface_id: 1,
                destination_points: vec![Point { x: 48, y: 0 }],
            }),
        ]
    };
    let mut commands = vec![avc420(&[region(0, 0, 16, 16)], &unit(1))];
    commands.extend(reads(rect(0, 0, 16, 16)));
    let same = diff.send(&server.compressed(&framed(1, commands)));
    let same = same.assert_same();
    assert_eq!(acknowledged(same), [1]);

    let painted = diff.send(&server.compressed(&framed(
        2,
        vec![avc420(&[region(16, 16, 32, 32)], &unit(2))],
    )));
    painted.assert_same();
    let later = diff.send(&server.compressed(&framed(3, reads(rect(16, 16, 32, 32)))));
    let later = later.assert_same();
    assert_eq!(acknowledged(later), [3]);
    assert!(
        later.decoder_calls.is_empty(),
        "the copies read, nothing decodes"
    );
}

// An update the decoder fails on, and one whose stream does not parse, are
// dropped and counted as upstream counts them; the rest of the message
// goes on, including later AVC420 updates.
#[test]
fn a_decode_failure_mid_message_drops_that_update_and_the_message_goes_on() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    let malformed = GfxPdu::WireToSurface1(wire_pdu(Codec1Type::Avc420, vec![9, 0, 0]));
    let commands = vec![
        avc420(&[region(0, 0, 32, 32)], &unit(1)),
        avc420(&[region(0, 0, W, H)], &failing_unit()),
        clearcodec(rect(32, 32, 48, 48), [1, 2, 3]),
        malformed,
        avc420(&[region(32, 0, 64, 32)], &unit(2)),
    ];
    let step = diff.send(&server.compressed(&framed(1, commands)));
    let step = step.assert_same();
    assert_eq!(acknowledged(step), [1]);
    assert_eq!(step.dropped, 2);
    assert_eq!(
        step.decoder_calls,
        [
            DecoderCall::DecodeYuv420(unit(1)),
            DecoderCall::DecodeYuv420(failing_unit()),
            DecoderCall::DecodeYuv420(unit(2)),
        ]
    );
    assert_eq!(
        bitmaps(step)
            .iter()
            .map(|(_, codec)| *codec)
            .collect::<Vec<_>>(),
        [
            Codec1Type::Avc420,
            Codec1Type::ClearCodec,
            Codec1Type::Avc420
        ]
    );
    let next = diff.send(&server.compressed(&framed(2, vec![avc420(&[], &unit(3))])));
    assert_eq!(next.assert_same().dropped, 2, "a lifetime count");
}

// A graphics reset between H.264 updates resets the decoder where upstream
// resets it: in the same message and between messages.
#[test]
fn a_graphics_reset_resets_the_decoder_where_upstream_resets_it() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    let mut message = framed(1, vec![avc420(&[], &unit(1))]);
    message.extend([reset_pdu(W, H), create_surface_pdu(W, H), map_surface_pdu()]);
    message.extend(framed(2, vec![avc420(&[], &unit(2))]));
    let step = diff.send(&server.compressed(&message));
    let step = step.assert_same();
    assert_eq!(
        step.decoder_calls,
        [
            DecoderCall::DecodeYuv420(unit(1)),
            DecoderCall::Reset,
            DecoderCall::DecodeYuv420(unit(2)),
        ]
    );
    let reset = diff.send(&server.uncompressed(&[reset_pdu(W, H)]));
    assert_eq!(reset.assert_same().decoder_calls, [DecoderCall::Reset]);
    // The reset deleted the surface: an update to it fails the message, as
    // upstream fails it, before any decoding.
    let unknown = diff.send(&server.compressed(&framed(3, vec![avc420(&[], &unit(3))])));
    let unknown = unknown.assert_same();
    assert!(unknown.replies.is_err());
    assert!(unknown.decoder_calls.is_empty());
}

// A protocol reset the application asks for resets the decoder as upstream
// does; AVC420 arriving before the server confirms it is ignored, as
// upstream ignores it, and decodes again afterwards.
#[test]
fn a_protocol_reset_resets_the_decoder_and_ignores_h264_until_confirmed() {
    let reset_capable = CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE,
    };
    let (mut diff, mut server) = opened(Decoder::Same(Fake::planes(W, H)), &reset_capable);
    let (direct, tapped) = diff.pipelines();
    let advertise = direct.request_protocol_reset();
    assert!(advertise.is_some(), "V10.7 allows a protocol reset");
    assert_eq!(advertise, tapped.request_protocol_reset());

    let ignored = diff.send(&server.compressed(&framed(1, vec![avc420(&[], &unit(1))])));
    let ignored = ignored.assert_same();
    assert_eq!(ignored.decoder_calls, [DecoderCall::Reset]);
    assert!(bitmaps(ignored).is_empty());

    let confirmed = diff.send(&server.uncompressed(&[confirm(&reset_capable)]));
    confirmed.assert_same();
    let setup = diff.send(&server.uncompressed(&[
        reset_pdu(W, H),
        create_surface_pdu(W, H),
        map_surface_pdu(),
    ]));
    assert_eq!(setup.assert_same().decoder_calls, [DecoderCall::Reset]);
    let decoded = diff.send(&server.compressed(&framed(2, vec![avc420(&[], &unit(2))])));
    let decoded = decoded.assert_same();
    assert_eq!(decoded.decoder_calls, [DecoderCall::DecodeYuv420(unit(2))]);
}

// Before the server confirms the capabilities upstream already handles
// surface commands, AVC420 included; so does the tap.
#[test]
fn avc420_before_the_capability_confirm_is_handled_as_upstream_handles_it() {
    let mut diff = Differential::new(Decoder::Same(Fake::planes(W, H)));
    let mut server = ServerStream::new();
    diff.start().assert_same();
    let mut message = vec![reset_pdu(W, H), create_surface_pdu(W, H), map_surface_pdu()];
    message.extend(framed(1, vec![avc420(&[], &unit(1))]));
    let step = diff.send(&server.compressed(&message));
    let step = step.assert_same();
    assert_eq!(
        step.decoder_calls,
        [DecoderCall::Reset, DecoderCall::DecodeYuv420(unit(1))],
        "the graphics reset, then the picture"
    );
    assert_eq!(bitmaps(step), [(full_rect(W, H), Codec1Type::Avc420)]);
}

// A message with an undecodable PDU after an AVC420 update is rejected
// whole: nothing of it is handled and nothing decoded.
#[test]
fn a_message_with_an_undecodable_pdu_after_an_avc420_update_is_rejected_whole() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    let mut message = ServerStream::message(&framed(1, vec![avc420(&[], &unit(1))]));
    let end = ServerStream::message(&[GfxPdu::EndFrame(EndFramePdu { frame_id: 2 })]);
    message.extend_from_slice(&end[..end.len() - 1]);
    let rejected = diff.send(&server.uncompressed_bytes(&message));
    let rejected = rejected.assert_same();
    assert!(rejected.replies.is_err());
    assert!(rejected.calls.is_empty(), "{:?}", rejected.calls);
    assert!(rejected.decoder_calls.is_empty());
}

// A PDU that fails after an AVC420 update stops the message where upstream
// stops it: the PDUs before it, the picture included, are handled, and the
// replies of the whole message are dropped. An AVC420 update to an unknown
// surface or with a reversed destination fails before any decoding.
#[test]
fn a_failure_after_an_avc420_update_drops_the_replies_of_the_whole_message() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    let mut to_unknown_surface = wire_pdu(
        Codec1Type::Uncompressed,
        uncompressed_payload(&expected_rgba(W, H)),
    );
    to_unknown_surface.surface_id = 9;
    let mut message = framed(1, vec![avc420(&[], &unit(1))]);
    message.extend(framed(2, vec![GfxPdu::WireToSurface1(to_unknown_surface)]));
    let rejected = diff.send(&server.compressed(&message));
    let rejected = rejected.assert_same();
    assert!(rejected.replies.is_err());
    assert!(rejected.calls.contains(&Call::FrameComplete(1)));
    assert_eq!(rejected.decoder_calls, [DecoderCall::DecodeYuv420(unit(1))]);
    assert_eq!(bitmaps(rejected), [(full_rect(W, H), Codec1Type::Avc420)]);

    for update in [
        avc420_to(9, full_rect(W, H), &[], &unit(2)),
        avc420_to(1, rect(20, 0, 10, 8), &[], &unit(3)),
        avc420_to(1, rect(0, 20, 8, 10), &[], &unit(4)),
    ] {
        let mut message = framed(3, vec![avc420(&[], &unit(5))]);
        message.extend(framed(4, vec![update]));
        let rejected = diff.send(&server.compressed(&message));
        let rejected = rejected.assert_same();
        assert!(rejected.replies.is_err());
        assert_eq!(rejected.decoder_calls, [DecoderCall::DecodeYuv420(unit(5))]);
    }
}

// After the channel closes, a message that starts with an AVC420 update is
// rejected before the tap decodes anything.
#[test]
fn a_closed_channel_rejects_avc420_before_decoding() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    assert_eq!(diff.close().assert_same().calls, [Call::Close]);
    let rejected = diff.send(&server.uncompressed(&[avc420(&[], &unit(1))]));
    let rejected = rejected.assert_same();
    assert!(rejected.replies.is_err());
    assert!(rejected.decoder_calls.is_empty());
}

// Task 2.5: with only the AVC420 sets advertised, an AVC444 update the
// server sends anyway is decoded and painted through the tap as upstream
// alone decodes and paints it with a decoder that has planes, and reported
// with its own codec; 1-1's handler then refuses it as not offered
// (`session::tap_differential`).
#[test]
fn an_avc444_update_with_avc420_advertised_is_painted_as_upstream_alone_paints_it() {
    let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
    let access_unit = unit(1);
    let main_view = Avc444BitmapStream {
        encoding: Encoding::LUMA,
        stream1: Avc420BitmapStream {
            rectangles: vec![full_rect(W, H)],
            quant_qual_vals: vec![QuantQuality {
                quantization_parameter: 22,
                progressive: false,
                quality: 100,
            }],
            data: &access_unit,
        },
        stream2: None,
    };
    for codec in [Codec1Type::Avc444, Codec1Type::Avc444v2] {
        let update = wire_pdu(codec, encode_vec(&main_view).unwrap());
        let step = diff.send(&server.compressed(&framed(1, vec![GfxPdu::WireToSurface1(update)])));
        let step = step.assert_same();
        assert_eq!(step.decoder_calls, [DecoderCall::DecodeYuv420(unit(1))]);
        assert_eq!(bitmaps(step), [(full_rect(W, H), codec)]);
        assert!(
            !step
                .calls
                .iter()
                .any(|call| matches!(call, Call::Unhandled(_)))
        );
        assert_eq!(step.dropped, 0);
    }
}

// A ZGFX-compressed message and multipart messages carrying AVC420: the
// pictures of a large surface need a multipart payload to upstream too.
#[test]
fn compressed_and_multipart_messages_with_avc420_paint_as_upstream_alone() {
    let (width, height) = LARGE;
    let (mut diff, mut server) = opened_with_surface(Fake::planes(width, height), (width, height));
    let mut big_region = Vec::new();
    for _ in 0..2 {
        big_region.push(region(0, 0, width, height));
    }
    let mut commands = vec![avc420(&[], &unit(1))];
    commands.push(clearcodec(rect(0, 0, 16, 16), [4, 5, 6]));
    commands.push(avc420_to(
        1,
        full_rect(width, height),
        &big_region,
        &unit(2),
    ));
    let message = framed(1, commands);

    let compressed = server.compressed(&message);
    assert_eq!(compressed[0], 0xE0, "a compressed single segment");
    assert_eq!(acknowledged(diff.send(&compressed).assert_same()), [1]);

    let mut padded = framed(
        2,
        vec![avc420_to(1, full_rect(width, height), &[], &unit(3))],
    );
    padded.push(GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: full_rect(width, height),
        bitmap_data: uncompressed_payload(&expected_rgba(width, height)),
    }));
    padded.extend(framed(3, vec![avc420(&[region(8, 8, 64, 64)], &unit(4))]));
    let multipart = server.uncompressed(&padded);
    assert_eq!(multipart[0], 0xE1, "an uncompressed multipart message");
    let step = diff.send(&multipart);
    assert_eq!(acknowledged(step.assert_same()), [2, 3]);

    let compressed = server.compressed(&padded);
    assert_eq!(compressed[0], 0xE1, "a compressed multipart message");
    assert_eq!(acknowledged(diff.send(&compressed).assert_same()), [2, 3]);
}

// A crafted update with many whole-surface regions paints what upstream
// alone paints, and the tap hands its pictures to upstream as it goes: no
// payload holds more than `FLUSH_AT` bytes or one piece, so the tap never
// collects all the pieces of an update at once.
#[test]
fn many_whole_surface_regions_are_written_in_payloads_of_bounded_size() {
    let (width, height) = LARGE;
    let (mut diff, mut server) = opened_with_surface(Fake::planes(width, height), (width, height));
    let regions: Vec<_> = (0..40).map(|_| region(0, 0, width, height)).collect();
    let update = avc420_to(1, full_rect(width, height), &regions, &unit(1));
    let step = diff.send(&server.compressed(&framed(1, vec![update])));
    let step = step.assert_same();
    assert_eq!(bitmaps(step).len(), 40);
    let piece = super::cpu::UPDATE_OVERHEAD + usize::from(width) * usize::from(height) * 4;
    let payloads = diff.picture_payloads();
    assert_eq!(payloads.iter().sum::<usize>(), 40 * piece, "{payloads:?}");
    assert!(payloads.len() > 1, "{payloads:?}");
    assert!(
        payloads
            .iter()
            .all(|size| *size <= super::FLUSH_AT.max(piece)),
        "{payloads:?}"
    );
}

// An AVC420 update to a surface that a DeleteSurface or a ResetGraphics
// earlier in the same message removed fails the message as upstream fails
// it, before any decoding; the PDUs before it are handled.
#[test]
fn avc420_to_a_surface_removed_earlier_in_the_same_message_fails_as_upstream_fails() {
    for removal in [
        GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 }),
        reset_pdu(W, H),
    ] {
        let (mut diff, mut server) = opened_avc420(Fake::planes(W, H));
        let mut message = framed(1, vec![avc420(&[], &unit(1))]);
        message.push(removal.clone());
        message.extend(framed(2, vec![avc420(&[], &unit(2))]));
        let rejected = diff.send(&server.compressed(&message));
        let rejected = rejected.assert_same();
        assert!(rejected.replies.is_err(), "{removal:?}");
        assert!(rejected.calls.contains(&Call::FrameComplete(1)));
        let expected = match removal {
            GfxPdu::ResetGraphics(_) => {
                vec![DecoderCall::DecodeYuv420(unit(1)), DecoderCall::Reset]
            }
            _ => vec![DecoderCall::DecodeYuv420(unit(1))],
        };
        assert_eq!(rejected.decoder_calls, expected, "{removal:?}");
    }
}

/// Requirement 1.1 with the real decoder: every access unit of the spike's
/// recorded streams goes through upstream alone and through the tap as an
/// AVC420 update, with a whole-surface region, without regions, and with
/// partial regions in turn, and the images are compared after each.
/// Ignored: needs Cisco's `.bz2` for this target at `ONE_ONE_OPENH264_BZ2`
/// and raw Annex B streams without B-frames, a file at
/// `ONE_ONE_H264_STREAM` or every `.264` file in `ONE_ONE_H264_STREAMS`.
#[test]
#[ignore = "needs Cisco's library and recorded H.264 streams on disk"]
fn recorded_streams_paint_as_upstream_alone_with_ciscos_decoder() {
    use crate::rdp::h264::cisco::CiscoOpenH264;
    use crate::rdp::h264::connection::tests::access_units;
    use crate::rdp::h264::connection::{cisco_decoder, load_openh264};

    let compressed =
        std::fs::read(std::env::var("ONE_ONE_OPENH264_BZ2").expect("ONE_ONE_OPENH264_BZ2"))
            .expect("readable library");
    let data = tempfile::tempdir().unwrap();
    let cisco = CiscoOpenH264::for_app(data.path());
    cisco.install(&compressed).expect("the pinned release");
    let decoder = || {
        cisco_decoder(cisco.status(), load_openh264)
            .expect("Cisco's library loads")
            .decoder
    };
    let mut streams = Vec::new();
    if let Ok(file) = std::env::var("ONE_ONE_H264_STREAM") {
        streams.push(std::path::PathBuf::from(file));
    }
    if let Ok(directory) = std::env::var("ONE_ONE_H264_STREAMS") {
        let mut found: Vec<_> = std::fs::read_dir(&directory)
            .expect("stream directory")
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "264"))
            .collect();
        found.sort();
        streams.extend(found);
    }
    assert!(!streams.is_empty(), "no stream given");

    for path in streams {
        let stream = std::fs::read(&path).unwrap();
        let units = access_units(&stream);
        let mut probe = decoder();
        let first = probe.decode_yuv420(units[0]).expect("the first picture");
        let (width, height) = (first.width(), first.height());
        let mut diff = Differential::with_decoders(
            decoder(),
            crate::rdp::egfx::differential::picture_decoder(decoder()),
            GraphicsChoice::Avc420,
        );
        let mut server = ServerStream::new();
        diff.start().assert_same();
        diff.send(&server.uncompressed(&[confirm(&with_avc420())]))
            .assert_same();
        diff.send(&server.uncompressed(&[
            reset_pdu(width, height),
            create_surface_pdu(width, height),
            map_surface_pdu(),
        ]))
        .assert_same();
        let (half_width, half_height) = (width / 2, height / 2);
        for (index, unit) in units.iter().enumerate() {
            let regions = match index % 3 {
                0 => vec![region(0, 0, width, height)],
                1 => Vec::new(),
                _ => vec![
                    region(0, 0, half_width, half_height),
                    region(half_width / 2, half_height, width, height),
                ],
            };
            let frame_id = u32::try_from(index).unwrap();
            let update = avc420_to(1, full_rect(width, height), &regions, unit);
            let step = diff.send(&server.compressed(&framed(frame_id, vec![update])));
            let step = step.assert_same();
            assert_eq!(acknowledged(step), [frame_id], "{path:?} #{index}");
            assert_eq!(step.dropped, 0, "{path:?} #{index}");
        }
        eprintln!(
            "{path:?}: {} access units, {width}x{height}, same images",
            units.len()
        );
    }
}

/// Timing for the measurement plan (task 3.9): the time upstream alone and
/// the tap take for full-HD AVC420 updates (a 1920x1088 picture for a
/// 1920x1080 surface), the decoder's own time included on both sides, so the
/// difference is the CPU mode's cost. Ignored: run with `--ignored` in a
/// release build.
#[test]
#[ignore = "timing; run with --ignored in release"]
fn the_cpu_mode_costs_this_much_more_per_full_hd_update() {
    let (width, height) = (1920, 1080);
    let (mut diff, mut server) = opened_with_surface(Fake::planes(width, 1088), (width, height));
    let cases: [(&str, Vec<Avc420Region>); 2] = [
        ("whole surface", vec![region(0, 0, width, height)]),
        ("a 400x40 line", vec![region(100, 500, 500, 540)]),
    ];
    for (name, regions) in cases {
        let (mut direct, mut tap) = (Vec::new(), Vec::new());
        for frame_id in 0..30_u8 {
            let update = avc420_to(1, full_rect(width, height), &regions, &unit(frame_id));
            let message = server.uncompressed(&framed(u32::from(frame_id), vec![update]));
            let (step, direct_time, tap_time) = diff.send_timed(&message);
            step.assert_same();
            direct.push(direct_time.as_secs_f64() * 1000.0);
            tap.push(tap_time.as_secs_f64() * 1000.0);
        }
        let median = |mut times: Vec<f64>| {
            times.sort_by(f64::total_cmp);
            times[times.len() / 2]
        };
        let (direct, tap) = (median(direct), median(tap));
        eprintln!(
            "{name}: upstream alone {direct:.2} ms, tap {tap:.2} ms, +{:.2} ms per update",
            tap - direct
        );
    }
}

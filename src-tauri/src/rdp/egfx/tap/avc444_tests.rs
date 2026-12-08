//! AVC444 and AVC444v2 through the tap (spec rdp-h264-zero-copy, task 2.5):
//! the tap decodes both views with the connection's one decoder in
//! upstream's order, combines them in a 4:4:4 picture per surface that lives
//! as long as upstream's own, and writes upstream's rectangles into the
//! upstream surface in the CPU mode. Every step must give what upstream alone
//! gives with an identically behaving decoder: replies, the composited image
//! and regions, the handler's calls (the codec as the handler reports it),
//! the decoder's calls and the count of dropped updates.
//!
//! The fake decoder's planes depend on the access unit and on the number of
//! pictures before it, and its chroma varies from sample to sample, so a
//! view applied as the other one, the wrong layout (checked by
//! `the_fake_decoder_tells_the_views_and_the_layouts_apart`), or a picture
//! combined with another surface's or an older one changes the image. The
//! reverse chroma filter is upstream's own `to_rgba`, which the tap calls.

use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc444BitmapStream, CacheToSurfacePdu, CapabilitiesV107Flags,
    CapabilitySet, Codec1Type, CreateSurfacePdu, DeleteSurfacePdu, Encoding, GfxPdu,
    MapSurfaceToOutputPdu, PixelFormat, Point, QuantQuality, SurfaceToCachePdu,
    SurfaceToSurfacePdu, WireToSurface1Pdu,
};
use ironrdp_pdu::encode_vec;
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::avc420_tests::{
    advertised, avc420, bitmaps, clearcodec, failing_unit, image, planar, region, solid_fill,
    uncompressed, unit,
};
use super::tests::{LARGE, acknowledged, confirm, framed, opened_with, rect};
use crate::rdp::codec_policy::CodecPolicy;
use crate::rdp::egfx::differential::{
    Call, Decoder, DecoderCall, Differential, Fake, Outcome, Readiness, ServerStream,
};
use crate::rdp::egfx::tests::{
    H, W, create_surface_pdu, expected_rgba, full_rect, map_surface_pdu, reset_pdu,
    uncompressed_payload, wire_pdu,
};
use crate::store::connections::GraphicsChoice;

/// Both AVC444 codecs: the auxiliary view's layout differs.
const CODECS: [Codec1Type; 2] = [Codec1Type::Avc444, Codec1Type::Avc444v2];

/// A sub-stream of an AVC444 bitmap stream: its rectangles and access unit.
pub(super) fn view<'a>(
    rectangles: &[ExclusiveRectangle],
    unit: &'a [u8],
) -> Avc420BitmapStream<'a> {
    Avc420BitmapStream {
        rectangles: rectangles.to_vec(),
        quant_qual_vals: rectangles
            .iter()
            .map(|_| QuantQuality {
                quantization_parameter: 22,
                progressive: false,
                quality: 100,
            })
            .collect(),
        data: unit,
    }
}

/// The bitmap of an update carrying both views.
pub(super) fn both(
    main: &[ExclusiveRectangle],
    main_unit: &[u8],
    auxiliary: &[ExclusiveRectangle],
    auxiliary_unit: &[u8],
) -> Vec<u8> {
    encode_vec(&Avc444BitmapStream {
        encoding: Encoding::LUMA_AND_CHROMA,
        stream1: view(main, main_unit),
        stream2: Some(view(auxiliary, auxiliary_unit)),
    })
    .unwrap()
}

/// The bitmap of a luma-only update: the main view.
pub(super) fn luma(rectangles: &[ExclusiveRectangle], unit: &[u8]) -> Vec<u8> {
    encode_vec(&Avc444BitmapStream {
        encoding: Encoding::LUMA,
        stream1: view(rectangles, unit),
        stream2: None,
    })
    .unwrap()
}

/// The bitmap of a chroma-only update: the auxiliary view.
pub(super) fn chroma(rectangles: &[ExclusiveRectangle], unit: &[u8]) -> Vec<u8> {
    encode_vec(&Avc444BitmapStream {
        encoding: Encoding::CHROMA,
        stream1: view(rectangles, unit),
        stream2: None,
    })
    .unwrap()
}

/// A `codec` update of surface `surface_id` with `bitmap`; its destination
/// is the bounding box the server would send.
pub(super) fn avc444_to(surface_id: u16, codec: Codec1Type, bitmap: Vec<u8>) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: codec,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: full_rect(W, H),
        bitmap_data: bitmap,
    })
}

/// A `codec` update of surface 1 with `bitmap`.
pub(super) fn avc444(codec: Codec1Type, bitmap: Vec<u8>) -> GfxPdu {
    avc444_to(1, codec, bitmap)
}

fn decoded(units: &[Vec<u8>]) -> Vec<DecoderCall> {
    units
        .iter()
        .map(|unit| DecoderCall::DecodeYuv420(unit.clone()))
        .collect()
}

/// A capability set that offers AVC444 and allows a protocol reset.
pub(super) fn with_avc444() -> CapabilitySet {
    CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE,
    }
}

/// Both sides advertise 1-1's sets for a host set to AVC444.
fn differential(fake: Fake) -> Differential {
    Differential::advertising(Decoder::Same(fake), GraphicsChoice::Avc444)
}

/// Opens the channel with AVC444 confirmed and surface 1 (`W` x `H`) mapped.
fn opened_avc444(fake: Fake) -> (Differential, ServerStream) {
    opened_with(differential(fake), &with_avc444())
}

/// Opens the channel with surface 1 of `surface` size mapped at the origin.
fn opened_avc444_with_surface(fake: Fake, surface: (u16, u16)) -> (Differential, ServerStream) {
    let mut diff = differential(fake);
    let mut server = ServerStream::new();
    diff.start().assert_same();
    diff.send(&server.uncompressed(&[confirm(&with_avc444())]))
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

fn create_surface(surface_id: u16, width: u16, height: u16) -> GfxPdu {
    GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id,
        width,
        height,
        pixel_format: PixelFormat::XRgb,
    })
}

fn map_surface(surface_id: u16, x: u32, y: u32) -> GfxPdu {
    GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
        surface_id,
        output_origin_x: x,
        output_origin_y: y,
    })
}

fn delete_surface(surface_id: u16) -> GfxPdu {
    GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id })
}

/// The bitmap callbacks' codecs of an outcome.
fn codecs(outcome: &Outcome) -> Vec<Codec1Type> {
    bitmaps(outcome).iter().map(|(_, codec)| *codec).collect()
}

// The channel advertises the same sets through the tap as upstream alone for
// a host set to AVC444, with a decoder that is ready and with one that is
// not, and calls the real decoder's `wait_until_ready` once.
#[test]
fn the_advertised_avc444_sets_are_upstreams_with_a_ready_and_a_not_ready_decoder() {
    for readiness in [Readiness::Ready, Readiness::NotReady] {
        let mut diff = differential(Fake {
            readiness,
            ..Fake::planes(W, H)
        });
        let started = diff.start();
        let started = started.assert_same();
        assert_eq!(started.decoder_calls, [DecoderCall::WaitUntilReady]);
        let sets = advertised(started);
        let avc444 = CodecPolicy::new(GraphicsChoice::Avc444).egfx_caps();
        match readiness {
            Readiness::Ready => assert_eq!(sets, avc444),
            Readiness::NotReady => assert_ne!(sets, avc444, "the H.264 sets are dropped"),
        }
    }
}

// A decoder that is not ready is dropped, as upstream drops it: AVC444
// updates reach the handler undecoded on both sides.
#[test]
fn avc444_after_a_decoder_that_was_not_ready_reaches_the_handler_undecoded() {
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake {
            readiness: Readiness::NotReady,
            ..Fake::planes(W, H)
        });
        let update = avc444(codec, luma(&[full_rect(W, H)], &unit(1)));
        let step = diff.send(&server.compressed(&framed(1, vec![update.clone()])));
        let step = step.assert_same();
        assert!(step.decoder_calls.is_empty());
        assert!(step.calls.contains(&Call::Unhandled(update)), "{codec:?}");
        assert_eq!(step.dropped, 0);
    }
}

// A combined update: both views decoded once each, main first, and the
// rectangle painted once, reported with the update's codec.
#[test]
fn a_combined_update_paints_as_upstream_alone_paints_it() {
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let whole = [full_rect(W, H)];
        let update = avc444(codec, both(&whole, &unit(1), &whole, &unit(2)));
        let step = diff.send(&server.compressed(&framed(1, vec![update])));
        let step = step.assert_same();
        assert_eq!(acknowledged(step), [1]);
        assert_eq!(step.decoder_calls, decoded(&[unit(1), unit(2)]));
        assert_eq!(bitmaps(step), [(full_rect(W, H), codec)], "deduplicated");
        assert_eq!(step.dropped, 0);
        assert!(image(step).iter().any(|byte| *byte != 0), "painted");
    }
}

// The fake decoder makes the views, the layout and the combination visible:
// through upstream alone (and the tap, which must agree), the same access
// units give different images as V1 and V2, as a combined and a luma-only
// update, and with the units of the views swapped.
#[test]
fn the_fake_decoder_tells_the_views_and_the_layouts_apart() {
    let whole = [full_rect(W, H)];
    let paint = |codec: Codec1Type, bitmap: Vec<u8>| {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let step = diff.send(&server.compressed(&framed(1, vec![avc444(codec, bitmap)])));
        image(step.assert_same()).to_vec()
    };
    let v1 = paint(Codec1Type::Avc444, both(&whole, &unit(1), &whole, &unit(2)));
    let v2 = paint(
        Codec1Type::Avc444v2,
        both(&whole, &unit(1), &whole, &unit(2)),
    );
    let main_only = paint(Codec1Type::Avc444, luma(&whole, &unit(1)));
    let swapped = paint(Codec1Type::Avc444, both(&whole, &unit(2), &whole, &unit(1)));
    assert_ne!(v1, v2, "the layout shows");
    assert_ne!(v1, main_only, "the auxiliary view shows");
    assert_ne!(v1, swapped, "the order of the views shows");
}

// Luma-only then chroma-only, in two messages and in one; chroma-only on a
// fresh surface before any luma; and several updates building on each other.
#[test]
fn luma_only_and_chroma_only_updates_combine_as_upstream_combines_them() {
    let whole = [full_rect(W, H)];
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let first =
            diff.send(&server.compressed(&framed(1, vec![avc444(codec, luma(&whole, &unit(1)))])));
        let first = first.assert_same();
        assert_eq!(first.decoder_calls, decoded(&[unit(1)]));
        let luma_image = image(first).to_vec();
        let second = diff
            .send(&server.compressed(&framed(2, vec![avc444(codec, chroma(&whole, &unit(2)))])));
        let second = second.assert_same();
        assert_eq!(second.decoder_calls, decoded(&[unit(2)]));
        assert_eq!(bitmaps(second), [(full_rect(W, H), codec)]);
        assert_ne!(
            image(second),
            luma_image,
            "the chroma completes the picture"
        );

        // Both in one message, then partial updates on top.
        let message = framed(
            3,
            vec![
                avc444(codec, luma(&[rect(0, 0, 40, 40)], &unit(3))),
                avc444(codec, chroma(&[rect(8, 8, 48, 48)], &unit(4))),
                avc444(codec, luma(&[rect(20, 30, 64, 64)], &unit(5))),
            ],
        );
        let step = diff.send(&server.compressed(&message));
        let step = step.assert_same();
        assert_eq!(step.decoder_calls, decoded(&[unit(3), unit(4), unit(5)]));
        assert_eq!(codecs(step), [codec, codec, codec]);
        for frame_id in 4..=6_u8 {
            let rects = [rect(u16::from(frame_id) * 3, 1, 50, 61)];
            let update = match frame_id % 3 {
                0 => both(&rects, &unit(frame_id), &whole, &unit(frame_id + 10)),
                1 => luma(&rects, &unit(frame_id)),
                _ => chroma(&rects, &unit(frame_id)),
            };
            let step = diff.send(
                &server.compressed(&framed(u32::from(frame_id), vec![avc444(codec, update)])),
            );
            assert_eq!(acknowledged(step.assert_same()), [u32::from(frame_id)]);
        }

        // Chroma-only first, on a fresh connection: it combines with the
        // black picture upstream starts from.
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let first = diff.send(&server.compressed(&framed(
            1,
            vec![avc444(codec, chroma(&[rect(4, 4, 36, 30)], &unit(1)))],
        )));
        assert_eq!(bitmaps(first.assert_same()), [(rect(4, 4, 36, 30), codec)]);
        let then =
            diff.send(&server.compressed(&framed(2, vec![avc444(codec, luma(&whole, &unit(2)))])));
        then.assert_same();
    }
}

// Rectangles that differ between the views, overlap, repeat within a view
// and across the views: each painted once, main view's first, in order.
#[test]
fn the_rectangles_of_both_views_are_painted_once_each_in_upstreams_order() {
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let main = [rect(0, 0, 32, 32), rect(16, 16, 48, 48), rect(0, 0, 32, 32)];
        let auxiliary = [rect(8, 8, 40, 40), rect(16, 16, 48, 48), rect(1, 3, 63, 5)];
        let update = avc444(codec, both(&main, &unit(1), &auxiliary, &unit(2)));
        let step = diff.send(&server.compressed(&framed(1, vec![update])));
        let step = step.assert_same();
        assert_eq!(
            bitmaps(step),
            [
                (rect(0, 0, 32, 32), codec),
                (rect(16, 16, 48, 48), codec),
                (rect(8, 8, 40, 40), codec),
                (rect(1, 3, 63, 5), codec),
            ]
        );
        // A later update whose views share no rectangle.
        let update = avc444(
            codec,
            both(
                &[rect(40, 0, 64, 20)],
                &unit(3),
                &[rect(0, 40, 30, 64)],
                &unit(4),
            ),
        );
        let step = diff.send(&server.compressed(&framed(2, vec![update])));
        assert_eq!(
            bitmaps(step.assert_same()),
            [(rect(40, 0, 64, 20), codec), (rect(0, 40, 30, 64), codec)]
        );
    }
}

// Rectangles at the surface's edge, partly or wholly outside it, empty or
// reversed are clipped and skipped as upstream clips and skips them, with
// pictures larger than the surface.
#[test]
fn rectangles_at_and_beyond_the_surface_edge_are_clipped_as_upstream_clips_them() {
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W + 16, H + 16));
        let rects = [
            rect(0, 0, 1, 1),
            rect(W - 1, H - 1, W, H),
            rect(47, 39, W + 10, H + 10),
            rect(W, 0, W + 8, 8),
            rect(10, 10, 10, 20),
            rect(30, 30, 20, 40),
            rect(3, 5, 17, 29),
        ];
        let update = avc444(codec, both(&rects, &unit(1), &rects[2..], &unit(2)));
        let step = diff.send(&server.compressed(&framed(1, vec![update])));
        let step = step.assert_same();
        assert_eq!(
            bitmaps(step),
            [
                (rect(0, 0, 1, 1), codec),
                (rect(W - 1, H - 1, W, H), codec),
                (rect(47, 39, W, H), codec),
                (rect(3, 5, 17, 29), codec),
            ]
        );
        let edge = avc444(codec, chroma(&[rect(W - 3, 0, W + 3, H + 1)], &unit(3)));
        let step = diff.send(&server.compressed(&framed(2, vec![edge])));
        assert_eq!(bitmaps(step.assert_same()), [(rect(W - 3, 0, W, H), codec)]);
    }
}

// Odd surface sizes, pictures padded to whole macroblocks, and pictures
// smaller than the surface (upstream combines what the views hold).
#[test]
fn odd_sizes_and_pictures_larger_or_smaller_than_the_surface_paint_as_upstream() {
    for codec in CODECS {
        for (picture, surface) in [
            ((64, 80), (64, 72)),
            ((48, 32), (37, 21)),
            ((33, 17), (33, 17)),
            ((16, 16), (40, 30)),
        ] {
            let (mut diff, mut server) =
                opened_avc444_with_surface(Fake::planes(picture.0, picture.1), surface);
            let (width, height) = surface;
            let whole = [full_rect(width, height)];
            let partial = [rect(1, 3, width - 2, height - 1)];
            let updates = [
                both(&whole, &unit(1), &partial, &unit(2)),
                luma(&partial, &unit(3)),
                chroma(&whole, &unit(4)),
            ];
            for (frame_id, update) in (1..).zip(updates) {
                let step =
                    diff.send(&server.compressed(&framed(frame_id, vec![avc444(codec, update)])));
                let step = step.assert_same();
                assert_eq!(acknowledged(step), [frame_id], "{picture:?} {surface:?}");
                assert_eq!(step.dropped, 0);
                assert!(!bitmaps(step).is_empty());
            }
        }
    }
}

// Two surfaces keep their own pictures: a chroma-only update of one
// combines with that surface's luma, not the other's.
#[test]
fn two_surfaces_combine_their_own_views() {
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let setup =
            diff.send(&server.uncompressed(&[create_surface(2, 32, 32), map_surface(2, 24, 24)]));
        setup.assert_same();
        let whole = [full_rect(W, H)];
        let small = [full_rect(32, 32)];
        let message = framed(
            1,
            vec![
                avc444(codec, luma(&whole, &unit(1))),
                avc444_to(2, codec, luma(&small, &unit(2))),
            ],
        );
        diff.send(&server.compressed(&message)).assert_same();
        let message = framed(
            2,
            vec![
                avc444_to(2, codec, chroma(&small, &unit(3))),
                avc444(codec, chroma(&whole, &unit(4))),
            ],
        );
        let step = diff.send(&server.compressed(&message));
        let step = step.assert_same();
        assert_eq!(
            bitmaps(step),
            [(full_rect(32, 32), codec), (full_rect(W, H), codec)]
        );
    }
}

// A surface deleted and created again, or created again under its id,
// starts from a black picture, in the same message as the update and in an
// earlier one; a creation without area changes nothing, as upstream ignores
// it.
#[test]
fn a_recreated_surface_starts_from_a_black_picture() {
    let whole = [full_rect(W, H)];
    for codec in CODECS {
        for recreation in [
            vec![
                delete_surface(1),
                create_surface_pdu(W, H),
                map_surface_pdu(),
            ],
            vec![create_surface_pdu(W, H), map_surface_pdu()],
            vec![create_surface(1, 0, H)],
        ] {
            for same_message in [false, true] {
                let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
                let painted = diff.send(
                    &server.compressed(&framed(1, vec![avc444(codec, luma(&whole, &unit(1)))])),
                );
                painted.assert_same();
                let chroma_update = avc444(codec, chroma(&[rect(8, 8, 56, 40)], &unit(2)));
                let step = if same_message {
                    let mut message = recreation.clone();
                    message.extend(framed(2, vec![chroma_update]));
                    diff.send(&server.compressed(&message))
                } else {
                    diff.send(&server.uncompressed(&recreation)).assert_same();
                    diff.send(&server.compressed(&framed(2, vec![chroma_update])))
                };
                let step = step.assert_same();
                assert_eq!(step.dropped, 0, "{recreation:?}");
                assert_eq!(
                    bitmaps(step),
                    [(rect(8, 8, 56, 40), codec)],
                    "{recreation:?}"
                );
            }
        }
    }
}

// A graphics reset drops every surface's picture, in the same message and in
// an earlier one; so does a reset upstream rejects (an output too large),
// whose message fails.
#[test]
fn a_graphics_reset_drops_every_picture() {
    let whole = [full_rect(W, H)];
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let mut message = vec![create_surface(2, 32, 32)];
        message.extend(framed(
            1,
            vec![
                avc444(codec, luma(&whole, &unit(1))),
                avc444_to(2, codec, luma(&[full_rect(32, 32)], &unit(2))),
            ],
        ));
        message.extend([
            reset_pdu(W, H),
            create_surface_pdu(W, H),
            map_surface_pdu(),
            create_surface(2, 32, 32),
        ]);
        message.extend(framed(
            2,
            vec![
                avc444(codec, chroma(&whole, &unit(3))),
                avc444_to(2, codec, chroma(&[full_rect(32, 32)], &unit(4))),
            ],
        ));
        let step = diff.send(&server.compressed(&message));
        let step = step.assert_same();
        assert_eq!(
            step.decoder_calls,
            [
                DecoderCall::DecodeYuv420(unit(1)),
                DecoderCall::DecodeYuv420(unit(2)),
                DecoderCall::Reset,
                DecoderCall::DecodeYuv420(unit(3)),
                DecoderCall::DecodeYuv420(unit(4)),
            ]
        );

        let painted =
            diff.send(&server.compressed(&framed(3, vec![avc444(codec, luma(&whole, &unit(5)))])));
        painted.assert_same();
        let rejected = diff.send(&server.uncompressed(&[reset_pdu(40_000, 10)]));
        assert!(rejected.assert_same().replies.is_err(), "too large");
        let setup = diff.send(&server.uncompressed(&[
            reset_pdu(W, H),
            create_surface_pdu(W, H),
            map_surface_pdu(),
        ]));
        setup.assert_same();
        let step = diff
            .send(&server.compressed(&framed(4, vec![avc444(codec, chroma(&whole, &unit(6)))])));
        assert_eq!(step.assert_same().dropped, 0);
    }
}

// A protocol reset the application asks for drops every picture as
// upstream's does; AVC444 before the server confirms it is ignored on both
// sides, and pictures start black afterwards.
#[test]
fn a_protocol_reset_drops_every_picture_and_ignores_avc444_until_confirmed() {
    let whole = [full_rect(W, H)];
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        diff.send(&server.compressed(&framed(1, vec![avc444(codec, luma(&whole, &unit(1)))])))
            .assert_same();
        let (direct, tapped) = diff.pipelines();
        let advertise = direct.request_protocol_reset();
        assert!(advertise.is_some(), "V10.7 allows a protocol reset");
        assert_eq!(advertise, tapped.request_protocol_reset());

        let ignored = diff
            .send(&server.compressed(&framed(2, vec![avc444(codec, chroma(&whole, &unit(2)))])));
        let ignored = ignored.assert_same();
        assert_eq!(ignored.decoder_calls, [DecoderCall::Reset]);
        assert!(bitmaps(ignored).is_empty());

        diff.send(&server.uncompressed(&[confirm(&with_avc444())]))
            .assert_same();
        diff.send(&server.uncompressed(&[
            reset_pdu(W, H),
            create_surface_pdu(W, H),
            map_surface_pdu(),
        ]))
        .assert_same();
        let step = diff
            .send(&server.compressed(&framed(3, vec![avc444(codec, chroma(&whole, &unit(3)))])));
        let step = step.assert_same();
        assert_eq!(step.decoder_calls, decoded(&[unit(3)]));
        assert_eq!(bitmaps(step), [(full_rect(W, H), codec)]);
    }
}

// A view the decoder fails on drops the update and counts it, as upstream
// does: a failing main view is decoded alone (the auxiliary view is not),
// a failing auxiliary view after the main view; the picture is not changed,
// and the rest of the message goes on. A stream that does not parse is
// dropped without a decoder call. The first update of a surface failing
// leaves no picture behind.
#[test]
fn a_failing_view_drops_the_update_and_the_message_goes_on() {
    let whole = [full_rect(W, H)];
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let malformed = GfxPdu::WireToSurface1(wire_pdu(codec, vec![9, 0, 0]));
        let commands = vec![
            avc444(codec, both(&whole, &unit(1), &whole, &failing_unit())),
            avc444(codec, chroma(&[rect(0, 0, 32, 32)], &unit(2))),
            avc444(codec, both(&whole, &failing_unit(), &whole, &unit(3))),
            clearcodec(rect(32, 32, 48, 48), [1, 2, 3]),
            malformed,
            avc444(codec, luma(&whole, &failing_unit())),
            avc444(codec, chroma(&whole, &failing_unit())),
            avc444(codec, luma(&[rect(32, 0, 64, 32)], &unit(4))),
        ];
        let step = diff.send(&server.compressed(&framed(1, commands)));
        let step = step.assert_same();
        assert_eq!(acknowledged(step), [1]);
        assert_eq!(step.dropped, 5);
        assert_eq!(
            step.decoder_calls,
            decoded(&[
                unit(1),
                failing_unit(),
                unit(2),
                failing_unit(),
                failing_unit(),
                failing_unit(),
                unit(4),
            ])
        );
        assert_eq!(codecs(step), [codec, Codec1Type::ClearCodec, codec]);
        let next =
            diff.send(&server.compressed(&framed(2, vec![avc444(codec, luma(&whole, &unit(5)))])));
        assert_eq!(next.assert_same().dropped, 5, "a lifetime count");
    }
}

// AVC444 between other codecs in one frame, each drawing over the other:
// every update lands in order, so the last writer wins as without the tap.
#[test]
fn avc444_between_other_codecs_overlapping_the_same_area_paints_in_order() {
    let whole = [full_rect(W, H)];
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let commands = vec![
            clearcodec(rect(0, 0, 32, 32), [200, 10, 10]),
            avc444(
                codec,
                both(&[rect(16, 16, 48, 48)], &unit(1), &whole, &unit(2)),
            ),
            planar(rect(24, 24, 40, 40), [10, 200, 10]),
            avc444(
                codec,
                luma(&[rect(0, 0, 20, 20), rect(36, 36, 64, 64)], &unit(3)),
            ),
            uncompressed(rect(8, 8, 24, 24), [10, 10, 200]),
            solid_fill(vec![rect(40, 40, 56, 56)]),
            avc444(codec, chroma(&[rect(30, 0, 64, 30)], &unit(4))),
        ];
        let step = diff.send(&server.compressed(&framed(1, commands)));
        let step = step.assert_same();
        assert_eq!(acknowledged(step), [1]);
        assert_eq!(
            codecs(step),
            [
                Codec1Type::ClearCodec,
                codec,
                codec,
                Codec1Type::Planar,
                codec,
                codec,
                Codec1Type::Uncompressed,
                codec,
            ]
        );
    }
}

// A surface copy, a second surface's copy and a cache store and restore
// whose source an AVC444 picture filled read the picture's pixels, in the
// same message and in a later one.
#[test]
fn copies_and_the_cache_read_what_avc444_painted() {
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        diff.send(&server.uncompressed(&[create_surface(2, 32, 32)]))
            .assert_same();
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
        let mut commands = vec![avc444(
            codec,
            both(
                &[rect(0, 0, 16, 16)],
                &unit(1),
                &[rect(0, 0, 16, 16)],
                &unit(2),
            ),
        )];
        commands.extend(reads(rect(0, 0, 16, 16)));
        let same = diff.send(&server.compressed(&framed(1, commands)));
        assert_eq!(acknowledged(same.assert_same()), [1]);

        diff.send(&server.compressed(&framed(
            2,
            vec![avc444(codec, chroma(&[rect(16, 16, 32, 32)], &unit(3)))],
        )))
        .assert_same();
        let later = diff.send(&server.compressed(&framed(3, reads(rect(16, 16, 32, 32)))));
        let later = later.assert_same();
        assert_eq!(acknowledged(later), [3]);
        assert!(
            later.decoder_calls.is_empty(),
            "the copies read, nothing decodes"
        );
    }
}

// AVC420 and both AVC444 codecs on one connection go through the one
// decoder, in the order upstream alone calls it.
#[test]
fn avc420_and_avc444_updates_share_the_decoder_in_upstreams_order() {
    let whole = [full_rect(W, H)];
    let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
    let commands = vec![
        avc420(&[region(0, 0, 32, 32)], &unit(1)),
        avc444(Codec1Type::Avc444, both(&whole, &unit(2), &whole, &unit(3))),
        avc420(&[], &unit(4)),
        avc444(
            Codec1Type::Avc444v2,
            chroma(&[rect(8, 8, 40, 40)], &unit(5)),
        ),
        avc444(Codec1Type::Avc444, luma(&[rect(0, 0, 16, 64)], &unit(6))),
    ];
    let step = diff.send(&server.compressed(&framed(1, commands)));
    let step = step.assert_same();
    assert_eq!(
        step.decoder_calls,
        decoded(&[unit(1), unit(2), unit(3), unit(4), unit(5), unit(6)])
    );
    assert_eq!(
        codecs(step),
        [
            Codec1Type::Avc420,
            Codec1Type::Avc444,
            Codec1Type::Avc420,
            Codec1Type::Avc444v2,
            Codec1Type::Avc444,
        ]
    );
}

// A PDU that fails after an AVC444 update stops the message where upstream
// stops it, and the replies of the whole message are dropped; an AVC444
// update to an unknown surface or with a reversed destination fails before
// any decoding.
#[test]
fn a_failure_after_an_avc444_update_drops_the_replies_of_the_whole_message() {
    let whole = [full_rect(W, H)];
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let reversed = |destination: ExclusiveRectangle| {
            GfxPdu::WireToSurface1(WireToSurface1Pdu {
                surface_id: 1,
                codec_id: codec,
                pixel_format: PixelFormat::XRgb,
                destination_rectangle: destination,
                bitmap_data: luma(&whole, &unit(9)),
            })
        };
        for update in [
            avc444_to(9, codec, luma(&whole, &unit(2))),
            reversed(rect(20, 0, 10, 8)),
            reversed(rect(0, 20, 8, 10)),
        ] {
            let mut message = framed(1, vec![avc444(codec, luma(&whole, &unit(1)))]);
            message.extend(framed(2, vec![update]));
            let rejected = diff.send(&server.compressed(&message));
            let rejected = rejected.assert_same();
            assert!(rejected.replies.is_err());
            assert!(rejected.calls.contains(&Call::FrameComplete(1)));
            assert_eq!(rejected.decoder_calls, decoded(&[unit(1)]));
        }
    }
}

// Before the server confirms the capabilities upstream already handles
// AVC444; so does the tap. After the channel closes, a message with AVC444 is
// rejected before the tap decodes anything.
#[test]
fn avc444_before_the_confirm_and_after_the_close_is_handled_as_upstream_handles_it() {
    for codec in CODECS {
        let mut diff = differential(Fake::planes(W, H));
        let mut server = ServerStream::new();
        diff.start().assert_same();
        let mut message = vec![reset_pdu(W, H), create_surface_pdu(W, H), map_surface_pdu()];
        message.extend(framed(
            1,
            vec![avc444(codec, luma(&[full_rect(W, H)], &unit(1)))],
        ));
        let step = diff.send(&server.compressed(&message));
        let step = step.assert_same();
        assert_eq!(
            step.decoder_calls,
            [DecoderCall::Reset, DecoderCall::DecodeYuv420(unit(1))]
        );
        assert_eq!(bitmaps(step), [(full_rect(W, H), codec)]);

        assert_eq!(diff.close().assert_same().calls, [Call::Close]);
        let rejected =
            diff.send(&server.uncompressed(&[avc444(codec, chroma(&[full_rect(W, H)], &unit(2)))]));
        let rejected = rejected.assert_same();
        assert!(rejected.replies.is_err());
        assert!(rejected.decoder_calls.is_empty());
    }
}

// A surface the compositor holds no canvas for (an edge beyond its limit)
// and a surface whose picture would exceed the compositor's budget: both
// views decode, then the update is dropped and counted, as upstream drops
// it, and nothing is painted.
#[test]
fn a_picture_the_compositor_cannot_hold_is_dropped_after_both_views_decode() {
    let surfaces = [(2, 16_400, 8), (3, 7_000, 7_000)];
    for codec in CODECS {
        let (mut diff, mut server) = opened_avc444(Fake::planes(W, H));
        let setup: Vec<_> = surfaces
            .iter()
            .map(|(id, width, height)| create_surface(*id, *width, *height))
            .collect();
        diff.send(&server.uncompressed(&setup)).assert_same();
        for (index, (id, width, height)) in (0_u8..).zip(surfaces) {
            let rects = [full_rect(width, height)];
            let update = avc444_to(
                id,
                codec,
                both(&rects, &unit(2 * index), &rects, &unit(2 * index + 1)),
            );
            let step = diff.send(&server.compressed(&framed(u32::from(index), vec![update])));
            let step = step.assert_same();
            assert_eq!(step.dropped, u64::from(index) + 1, "surface {id}");
            assert_eq!(
                step.decoder_calls,
                decoded(&[unit(2 * index), unit(2 * index + 1)])
            );
            assert!(bitmaps(step).is_empty());
        }
    }
}

/// Timing for the measurement plan (task 3.9): the time upstream alone and
/// the tap take for full-HD AVC444 updates (1920x1088 views for a 1920x1080
/// surface), the decoder's own time included on both sides, so the
/// difference is the CPU mode's cost. Ignored: run with `--ignored` in a
/// release build.
#[test]
#[ignore = "timing; run with --ignored in release"]
fn the_cpu_mode_costs_this_much_more_per_full_hd_avc444_update() {
    let (width, height) = (1920, 1080);
    let (mut diff, mut server) =
        opened_avc444_with_surface(Fake::planes(width, 1088), (width, height));
    /// The bitmap of the update of each frame.
    type Bitmap<'a> = &'a dyn Fn(u8) -> Vec<u8>;
    let whole = [full_rect(width, height)];
    let line = [rect(100, 500, 500, 540)];
    let cases: [(&str, Bitmap<'_>); 3] = [
        ("combined, whole surface", &|n| {
            both(&whole, &unit(n), &whole, &unit(n.wrapping_add(100)))
        }),
        ("luma-only, whole surface", &|n| luma(&whole, &unit(n))),
        ("combined, a 400x40 line", &|n| {
            both(&line, &unit(n), &line, &unit(n.wrapping_add(100)))
        }),
    ];
    for (name, bitmap) in cases {
        let (mut direct, mut tap) = (Vec::new(), Vec::new());
        for frame_id in 0..30_u8 {
            let update = avc444(Codec1Type::Avc444, bitmap(frame_id));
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

// A ZGFX-compressed message and multipart messages carrying AVC444 for a
// surface whose pictures need several payloads to upstream.
#[test]
fn compressed_and_multipart_messages_with_avc444_paint_as_upstream_alone() {
    let (width, height) = LARGE;
    for codec in CODECS {
        let (mut diff, mut server) =
            opened_avc444_with_surface(Fake::planes(width, height), (width, height));
        let whole = [full_rect(width, height)];
        let many: Vec<_> = (0..12).map(|row| rect(0, row, width, height)).collect();
        let message = framed(
            1,
            vec![
                avc444(codec, both(&whole, &unit(1), &many, &unit(2))),
                clearcodec(rect(0, 0, 16, 16), [4, 5, 6]),
                avc444(codec, chroma(&whole, &unit(3))),
            ],
        );
        let compressed = server.compressed(&message);
        assert_eq!(compressed[0], 0xE0, "a compressed single segment");
        let step = diff.send(&compressed);
        let step = step.assert_same();
        assert_eq!(acknowledged(step), [1]);
        assert_eq!(bitmaps(step).len(), 14);
        let payloads = diff.picture_payloads();
        assert!(payloads.len() > 1, "{payloads:?}");

        let mut padded = framed(2, vec![avc444(codec, luma(&whole, &unit(4)))]);
        padded.push(GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id: 1,
            codec_id: Codec1Type::Uncompressed,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle: full_rect(width, height),
            bitmap_data: uncompressed_payload(&expected_rgba(width, height)),
        }));
        padded.extend(framed(
            3,
            vec![avc444(codec, chroma(&[rect(8, 8, 64, 64)], &unit(5)))],
        ));
        let multipart = server.uncompressed(&padded);
        assert_eq!(multipart[0], 0xE1, "an uncompressed multipart message");
        assert_eq!(acknowledged(diff.send(&multipart).assert_same()), [2, 3]);

        let compressed = server.compressed(&padded);
        assert_eq!(compressed[0], 0xE1, "a compressed multipart message");
        assert_eq!(acknowledged(diff.send(&compressed).assert_same()), [2, 3]);
    }
}

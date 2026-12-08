//! AVC420 on the GPU through the tap (spec rdp-h264-zero-copy, task 3.7):
//! the three-way differential ([`ThreeWay`]) over streams with overlapping
//! codecs, surface copies and cache commands on H.264 areas, surfaces that
//! go, move or become ineligible while holding pixels, failures, the queue's
//! bound and the read-back limit. Each step checks that the tap on the CPU
//! is upstream alone, that the GPU tap answers and decodes as upstream
//! alone, and that its session shows upstream alone's image; leaving the GPU
//! then gives its surfaces upstream's pixels.
//!
//! The render side is the CPU model; the streams marked so also run on the
//! render thread's real passes where a GPU can build them.

use std::time::{Duration, Instant};

use ironrdp_egfx::pdu::{
    CacheToSurfacePdu, CapabilitiesV107Flags, CapabilitySet, Codec1Type, CreateSurfacePdu,
    DeleteSurfacePdu, GfxPdu, MapSurfaceToOutputPdu, MapSurfaceToScaledOutputPdu,
    MapSurfaceToWindowPdu, PixelFormat, Point, StartFramePdu, SurfaceToCachePdu,
    SurfaceToSurfacePdu, Timestamp, WireToSurface1Pdu,
};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::Unpaid;
use super::avc420_tests::{
    avc420, avc420_to, clearcodec, failing_unit, planar, region, solid_fill, uncompressed, unit,
};
use super::avc444_tests::{avc444, luma};
use super::tests::{confirm, framed, rect, with_avc420};
use crate::rdp::egfx::differential::three_way::{Render, ThreeWay};
use crate::rdp::egfx::differential::{Call, Fake, Outcome, ServerStream};
use crate::rdp::egfx::held::{MAX_READ_BACKS, SurfaceId};
use crate::rdp::egfx::tests::{
    H, W, create_surface_pdu, full_rect, map_surface_pdu, reset_pdu, wire_pdu,
};
use crate::rdp::h264::picture::ReadBackFailure;
use crate::renderer::picture::PicturePath;
use crate::renderer::shared_frame::MAX_QUEUED_PICTURES;

/// Opens the channel on the three sides, with AVC420 confirmed and surface
/// 1 (`W` x `H`) mapped at the origin of a `W` x `H` output; `None` for a
/// render side this machine cannot run.
fn opened(fake: Fake, render: Render) -> Option<(ThreeWay, ServerStream)> {
    opened_confirming(fake, render, &with_avc420())
}

/// [`opened`], the server confirming `confirmed`.
fn opened_confirming(
    fake: Fake,
    render: Render,
    confirmed: &CapabilitySet,
) -> Option<(ThreeWay, ServerStream)> {
    let mut three = ThreeWay::new(fake, render)?;
    let mut server = ServerStream::new();
    three.start();
    three.send(&server.uncompressed(&[confirm(confirmed)]));
    three.send(&server.uncompressed(&[
        reset_pdu(W, H),
        create_surface_pdu(W, H),
        map_surface_pdu(),
    ]));
    Some((three, server))
}

/// The AVC420 updates the GPU tap converted on the CPU in a step: the
/// bitmaps its upstream client reported as AVC420 (one per rectangle).
fn on_cpu(outcome: &Outcome) -> usize {
    outcome
        .calls
        .iter()
        .filter(|call| {
            matches!(
                call,
                Call::BitmapUpdated {
                    codec: Codec1Type::Avc420,
                    ..
                }
            )
        })
        .count()
}

pub(super) fn create(surface_id: u16, width: u16, height: u16) -> GfxPdu {
    GfxPdu::CreateSurface(CreateSurfacePdu {
        surface_id,
        width,
        height,
        pixel_format: PixelFormat::XRgb,
    })
}

pub(super) fn map(surface_id: u16, x: u32, y: u32) -> GfxPdu {
    GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
        surface_id,
        output_origin_x: x,
        output_origin_y: y,
    })
}

pub(super) fn copy(
    source: u16,
    destination: u16,
    from: ExclusiveRectangle,
    to: &[(u16, u16)],
) -> GfxPdu {
    GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
        source_surface_id: source,
        destination_surface_id: destination,
        source_rectangle: from,
        destination_points: to.iter().map(|&(x, y)| Point { x, y }).collect(),
    })
}

pub(super) fn store(surface_id: u16, slot: u16, from: ExclusiveRectangle) -> GfxPdu {
    GfxPdu::SurfaceToCache(SurfaceToCachePdu {
        surface_id,
        cache_key: 0x0A0B_0C0D_0E0F_1011 ^ u64::from(slot),
        cache_slot: slot,
        source_rectangle: from,
    })
}

pub(super) fn paste(slot: u16, surface_id: u16, to: &[(u16, u16)]) -> GfxPdu {
    GfxPdu::CacheToSurface(CacheToSurfacePdu {
        cache_slot: slot,
        surface_id,
        destination_points: to.iter().map(|&(x, y)| Point { x, y }).collect(),
    })
}

/// An uncompressed update of `surface_id` filling `destination` with `value`.
pub(super) fn uncompressed_to(
    surface_id: u16,
    destination: ExclusiveRectangle,
    value: [u8; 3],
) -> GfxPdu {
    let GfxPdu::WireToSurface1(update) = uncompressed(destination, value) else {
        unreachable!("an uncompressed update");
    };
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        ..update
    })
}

/// A frame that shows surface 1 again where it is: its whole content
/// reaches the image.
pub(super) fn refresh(frame_id: u32) -> Vec<GfxPdu> {
    framed(frame_id, vec![map_surface_pdu()])
}

/// Runs `stream` on the CPU model and on the real render thread where a
/// GPU can build it.
pub(super) fn on_every_render_side(stream: fn(Render)) {
    stream(Render::Model);
    stream(Render::Gpu);
}

// AVC420 alone: a whole picture, several regions, none (the destination
// from the picture's origin), regions at and past the surface's edge. Every
// picture goes to the GPU, nothing is read back, and the session shows
// upstream's image after every frame; leaving the GPU gives the surface
// upstream's pixels.
#[test]
fn avc420_alone_goes_to_the_gpu_and_shows_what_upstream_alone_shows() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let frames = [
            vec![avc420(&[region(0, 0, W, H)], &unit(1))],
            vec![avc420(
                &[
                    region(8, 8, 24, 20),
                    region(30, 2, 64, 10),
                    region(0, 40, 10, 64),
                ],
                &unit(2),
            )],
            vec![avc420(&[], &unit(3))],
            vec![avc420(
                &[
                    region(50, 50, 80, 90),
                    region(60, 0, 64, 4),
                    region(10, 10, 10, 30),
                ],
                &unit(4),
            )],
        ];
        for (n, commands) in frames.into_iter().enumerate() {
            let step = three.send(&server.uncompressed(&framed(n as u32 + 1, commands)));
            assert_eq!(
                on_cpu(&step.gpu),
                0,
                "frame {n}: every picture went to the GPU"
            );
            assert!(on_cpu(&step.direct) > 0, "frame {n}");
        }
        assert_eq!(three.policy().h264_counts().read_backs(), 0);
        let observation = three.policy().observation();
        assert_eq!(observation.picture_path, Some(PicturePath::GpuConversion));
        assert_eq!(observation.codecs, ["avc420"]);
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(9)));
        assert!(three.unpaid().is_empty());
    });
}

// Pictures larger than the surface, odd sizes and pictures smaller than the
// region rectangles: the held pixels are those the picture covers.
#[test]
fn odd_and_padded_pictures_hold_only_what_they_cover() {
    for (fake, render) in [
        (Fake::planes(70, 66), Render::Model),
        (Fake::planes(33, 17), Render::Model),
        (Fake::planes(33, 17), Render::Gpu),
    ] {
        let Some((mut three, mut server)) = opened(fake, render) else {
            continue;
        };
        // A destination the picture covers, with region rectangles that
        // reach past the picture (and the surface): clipped to both.
        let destination = rect(0, 0, fake.width.min(W), fake.height.min(H));
        let step = three.send(&server.uncompressed(&framed(
            1,
            vec![
                clearcodec(full_rect(W, H), [40, 50, 60]),
                avc420_to(
                    1,
                    destination,
                    &[region(0, 0, W, H), region(20, 5, 40, 60)],
                    &unit(1),
                ),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
        // A whole destination larger than a small picture is dropped by
        // all three.
        let step = three.send(&server.uncompressed(&framed(2, vec![avc420(&[], &unit(2))])));
        assert_eq!(step.direct.dropped, u64::from(fake.width < W));
        // Read where the picture did not reach.
        three.send(&server.uncompressed(&framed(3, vec![copy(1, 1, rect(0, 0, W, H), &[(0, 0)])])));
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(4)));
    }
}

// AVC420 between other codecs in one frame, over the same and adjacent
// areas, before and after; another codec overdrawing part of a held area in
// a later frame; then AVC420 again with a writer inside it.
#[test]
fn other_codecs_over_and_under_held_pixels_show_in_order() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let step = three.send(&server.uncompressed(&framed(
            1,
            vec![
                clearcodec(rect(0, 0, 32, 32), [200, 10, 10]),
                avc420(&[region(16, 16, 48, 48)], &unit(1)),
                planar(rect(40, 40, 56, 56), [10, 200, 10]),
                uncompressed(rect(48, 16, 64, 32), [1, 2, 3]),
                solid_fill(vec![rect(20, 20, 24, 24), rect(60, 60, 64, 64)]),
                avc420(&[region(0, 48, 64, 64)], &unit(2)),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 0, "both pictures on the GPU");
        three.send(&server.uncompressed(&framed(
            2,
            vec![clearcodec(rect(24, 24, 40, 40), [5, 5, 200])],
        )));
        let step = three.send(&server.uncompressed(&framed(
            3,
            vec![
                avc420(&[region(30, 30, 50, 50)], &unit(3)),
                uncompressed(rect(32, 32, 36, 36), [9, 9, 9]),
                planar(rect(0, 56, 8, 64), [7, 77, 177]),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
        assert_eq!(three.policy().h264_counts().read_backs(), 0, "nothing read");
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(4)));
    });
}

// Readers of held pixels: a copy within the surface from a held area,
// overlapping itself, a copy onto a held area, a cache store from a held
// area pasted elsewhere, and a paste onto a held area. Pixels whose picture
// is in the store are read back (and counted); pixels whose picture has not
// reached it yet (the same frame) are converted on the CPU instead.
#[test]
fn readers_of_held_pixels_get_them_first() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        three.send(
            &server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])),
        );
        // The picture is in the store: read back.
        three.send(&server.uncompressed(&framed(
            2,
            vec![copy(1, 1, rect(8, 8, 24, 24), &[(40, 40)])],
        )));
        assert_eq!(three.policy().h264_counts().read_backs(), 1);
        // The same frame: converted on the CPU, nothing read back. The copy
        // overlaps its own source.
        three.send(&server.uncompressed(&framed(
            3,
            vec![
                avc420(&[region(0, 0, 64, 64)], &unit(2)),
                copy(1, 1, rect(0, 0, 20, 20), &[(5, 5)]),
            ],
        )));
        assert_eq!(three.policy().h264_counts().read_backs(), 1);
        three.send(
            &server.uncompressed(&framed(4, vec![avc420(&[region(0, 0, 64, 32)], &unit(3))])),
        );
        // A cache store from held pixels, pasted elsewhere and onto held
        // pixels; a copy from outside onto held pixels.
        three.send(&server.uncompressed(&framed(
            5,
            vec![
                store(1, 2, rect(10, 10, 26, 26)),
                paste(2, 1, &[(40, 40), (0, 48)]),
            ],
        )));
        assert_eq!(three.policy().h264_counts().read_backs(), 2);
        three.send(&server.uncompressed(&framed(
            6,
            vec![
                avc420(&[region(32, 32, 64, 64)], &unit(4)),
                paste(2, 1, &[(36, 36)]),
                copy(1, 1, rect(0, 40, 8, 48), &[(50, 50)]),
            ],
        )));
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(7)));
    });
}

// Two surfaces, one mapped at a non-zero origin of a larger output; copies
// between them read and write held pixels of either; an update to one
// leaves the other's held pixels alone.
#[test]
fn two_surfaces_one_off_the_origin() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(96, 64), render) else {
            return;
        };
        three.send(&server.uncompressed(&[
            reset_pdu(96, 128),
            create_surface_pdu(W, H),
            map_surface_pdu(),
            create(2, 96, 64),
            map(2, 0, 64),
        ]));
        // The first frame after the reset presents the whole output, which
        // gives the store the output's size; the GPU takes over after it.
        three.send(&server.uncompressed(&framed(
            1,
            vec![
                uncompressed(rect(0, 0, 8, 8), [3, 3, 3]),
                avc420_to(2, rect(0, 0, 96, 64), &[region(0, 0, 96, 64)], &unit(1)),
            ],
        )));
        let step = three.send(&server.uncompressed(&framed(
            2,
            vec![
                avc420_to(2, rect(0, 0, 96, 64), &[region(10, 10, 90, 50)], &unit(2)),
                avc420(&[region(0, 0, 40, 40)], &unit(3)),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 0, "both on the GPU");
        three.send(&server.uncompressed(&framed(
            3,
            vec![
                copy(2, 1, rect(20, 20, 52, 52), &[(30, 30)]),
                copy(1, 2, rect(0, 0, 16, 16), &[(80, 40)]),
                uncompressed_to(2, rect(0, 0, 4, 4), [8, 8, 8]),
            ],
        )));
        three.leave_gpu();
        three.assert_surfaces_equal(
            &server.uncompressed(&framed(4, vec![map_surface_pdu(), map(2, 0, 64)])),
        );
    });
}

// A surface that holds pixels is mapped to a window, scaled, moved and
// deleted: each time the output keeps its last pixels where upstream keeps
// them (orphans), and its later updates take the CPU mode where it is not
// eligible. Updates of another surface over the old area show over them.
#[test]
fn a_surface_that_moves_or_goes_keeps_its_last_pixels_in_the_output() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(128, 128), render) else {
            return;
        };
        three.send(&server.uncompressed(&[
            reset_pdu(128, 128),
            create_surface_pdu(W, H),
            map_surface_pdu(),
            create(2, 32, 32),
        ]));
        three.send(
            &server.uncompressed(&framed(1, vec![uncompressed(rect(0, 0, 4, 4), [1, 1, 1])])),
        );
        let held = |frame_id: u32, n: u8| {
            framed(frame_id, vec![avc420(&[region(0, 0, 48, 48)], &unit(n))])
        };
        // To a window, and back.
        three.send(&server.uncompressed(&held(2, 1)));
        let window = GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
            surface_id: 1,
            window_id: 7,
            mapped_width: u32::from(W),
            mapped_height: u32::from(H),
        });
        three.send(&server.uncompressed(&framed(3, vec![window])));
        let step = three.send(&server.uncompressed(&held(4, 2)));
        assert!(
            on_cpu(&step.gpu) > 0,
            "a surface in a window takes the CPU mode"
        );
        three.send(&server.uncompressed(&framed(5, vec![map(1, 0, 0)])));
        // Scaled over part of its old area.
        three.send(&server.uncompressed(&held(6, 3)));
        let scaled = GfxPdu::MapSurfaceToScaledOutput(MapSurfaceToScaledOutputPdu {
            surface_id: 1,
            output_origin_x: 16,
            output_origin_y: 16,
            target_width: 32,
            target_height: 32,
        });
        three.send(&server.uncompressed(&framed(7, vec![scaled])));
        let step = three.send(&server.uncompressed(&held(8, 4)));
        assert!(on_cpu(&step.gpu) > 0, "a scaled surface takes the CPU mode");
        // Moved, then another surface mapped over part of the old area.
        three.send(&server.uncompressed(&framed(9, vec![map(1, 0, 0)])));
        three.send(&server.uncompressed(&held(10, 5)));
        three.send(&server.uncompressed(&framed(11, vec![map(1, 64, 64)])));
        three.send(&server.uncompressed(&framed(
            12,
            vec![
                map(2, 8, 8),
                uncompressed_to(2, rect(0, 0, 32, 32), [90, 80, 70]),
            ],
        )));
        // Deleted while holding, after a frame that drew it; then something
        // else drawn far away, whose damage spans the old area.
        three.send(&server.uncompressed(&held(13, 6)));
        three.send(&server.uncompressed(&framed(
            14,
            vec![GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 })],
        )));
        three.send(&server.uncompressed(&framed(
            15,
            vec![
                map(2, 0, 96),
                uncompressed_to(2, rect(0, 0, 32, 32), [10, 20, 30]),
            ],
        )));
        three.send(&server.uncompressed(&framed(
            16,
            vec![uncompressed_to(2, rect(28, 28, 32, 32), [11, 21, 31])],
        )));
        // The pixels only the store has stay held there, and are reported
        // when the tap leaves the GPU: upstream's image never gets them.
        assert!(three.unpaid().is_empty(), "nothing lost so far");
        three.leave_gpu();
        let unpaid = three.unpaid();
        assert!(
            matches!(unpaid.as_slice(), [Unpaid::Output { rects }] if !rects.is_empty()),
            "{unpaid:?}"
        );
        three.send(&server.uncompressed(&framed(17, vec![map(2, 96, 96)])));
    });
}

// A surface deleted and created again while holding pixels, a picture of a
// surface deleted in the same frame (never shown), and a graphics reset
// while holding: the output shows what upstream's does.
#[test]
fn delete_recreate_and_reset_while_holding() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let on_gpu = |step: crate::rdp::egfx::differential::three_way::ThreeStep| {
            assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
        };
        on_gpu(three.send(
            &server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 48, 48)], &unit(1))])),
        ));
        on_gpu(three.send(&server.uncompressed(&framed(
            2,
            vec![
                GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 }),
                create_surface_pdu(W, H),
                map_surface_pdu(),
                avc420(&[region(16, 16, 64, 64)], &unit(2)),
            ],
        ))));
        on_gpu(three.send(&server.uncompressed(&framed(
            3,
            vec![
                avc420(&[region(0, 0, 32, 32)], &unit(3)),
                GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 }),
            ],
        ))));
        three.send(&server.uncompressed(&[create_surface_pdu(W, H), map_surface_pdu()]));
        three.send(&server.uncompressed(&framed(
            4,
            vec![uncompressed(rect(60, 60, 64, 64), [4, 4, 4])],
        )));
        on_gpu(three.send(
            &server.uncompressed(&framed(5, vec![avc420(&[region(0, 0, 64, 64)], &unit(4))])),
        ));
        let mut reset = vec![reset_pdu(W, H), create_surface_pdu(W, H), map_surface_pdu()];
        reset.extend(framed(6, vec![avc420(&[region(8, 8, 24, 24)], &unit(5))]));
        on_gpu(three.send(&server.uncompressed(&reset)));
        three.send(&server.uncompressed(&framed(
            7,
            vec![copy(1, 1, rect(0, 0, 32, 32), &[(32, 32)])],
        )));
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(8)));
    });
}

// A picture that fails to decode between two good ones in one frame is
// dropped by all three; a forwarded write over held pixels that upstream
// drops leaves them the newest, so they are paid back after it.
#[test]
fn decode_failures_and_dropped_writes_over_held_pixels() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let step = three.send(&server.uncompressed(&framed(
            1,
            vec![
                avc420(&[region(0, 0, 32, 32)], &unit(1)),
                avc420(&[region(0, 0, 64, 64)], &failing_unit()),
                avc420(&[region(32, 32, 64, 64)], &unit(2)),
            ],
        )));
        assert_eq!(step.direct.dropped, 1);
        let bad_clearcodec = GfxPdu::WireToSurface1(WireToSurface1Pdu {
            destination_rectangle: rect(8, 8, 24, 24),
            ..wire_pdu(Codec1Type::ClearCodec, vec![0xAB; 8])
        });
        let step = three.send(&server.uncompressed(&framed(2, vec![bad_clearcodec])));
        assert_eq!(step.direct.dropped, 2, "upstream drops the update");
        assert_eq!(
            three.policy().h264_counts().read_backs(),
            1,
            "paid back after it"
        );
        three.send(
            &server.uncompressed(&framed(3, vec![copy(1, 1, rect(8, 8, 24, 24), &[(40, 0)])])),
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(4)));
    });
}

// When the render side takes: after every PDU (a frame split over messages,
// a pay-back in the middle of a frame that already accepted pictures),
// after several frames in one message, and after several messages while it
// stalls.
#[test]
fn whenever_the_render_side_takes_it_shows_upstreams_image() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let start = |frame_id| {
            GfxPdu::StartFrame(StartFramePdu {
                timestamp: Timestamp {
                    milliseconds: 0,
                    seconds: 0,
                    minutes: 0,
                    hours: 0,
                },
                frame_id,
            })
        };
        let end = |frame_id| GfxPdu::EndFrame(ironrdp_egfx::pdu::EndFramePdu { frame_id });
        // One PDU per message; a reader in the middle of the frame.
        for pdus in [
            vec![start(1)],
            vec![avc420(&[region(0, 0, 40, 40)], &unit(1))],
            vec![copy(1, 1, rect(0, 0, 16, 16), &[(44, 44)])],
            vec![avc420(&[region(20, 20, 64, 64)], &unit(2))],
            vec![end(1)],
        ] {
            let step = three.send(&server.uncompressed(&pdus));
            assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
        }
        // Three frames in one message, the last one left open.
        let mut pdus = framed(2, vec![avc420(&[region(0, 0, 16, 64)], &unit(3))]);
        pdus.extend(framed(3, vec![clearcodec(rect(4, 4, 12, 60), [1, 9, 1])]));
        pdus.extend([start(4), avc420(&[region(32, 0, 64, 32)], &unit(4))]);
        let step = three.send(&server.uncompressed(&pdus));
        assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
        three.send(&server.uncompressed(&[end(4)]));
        // Several messages while the render side takes nothing (no reader:
        // a read-back would wait for it).
        if let Some(stalled) = three.stall_handle() {
            let held = stalled.lock().expect("the model");
            for frame_id in 5..9 {
                let step = three.send_after_loss(&server.uncompressed(&framed(
                    frame_id,
                    vec![avc420(&[region(0, 0, 64, 64)], &unit(frame_id as u8))],
                )));
                assert_eq!(on_cpu(&step.gpu), 0, "queued while stalled");
            }
            drop(held);
        }
        three.send(&server.uncompressed(&framed(
            9,
            vec![copy(1, 1, rect(0, 0, 32, 32), &[(32, 32)])],
        )));
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(10)));
    });
}

// More pictures in one frame than the store's queue takes: those that do
// not fit take the CPU mode. A render side that stalls fills the queue:
// every later picture takes the CPU mode until it takes again.
#[test]
fn pictures_beyond_the_queue_take_the_cpu_mode() {
    let Some((mut three, mut server)) = opened(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let many = |frame_id: u32, count: u8| {
        let updates = (0..count)
            .map(|n| {
                let left = u16::from(n % 8) * 8;
                let top = u16::from(n / 8) * 8;
                avc420(&[region(left, top, left + 8, top + 8)], &unit(n))
            })
            .collect();
        framed(frame_id, updates)
    };
    let step = three.send(&server.uncompressed(&many(1, 20)));
    assert_eq!(on_cpu(&step.gpu), 20 - MAX_QUEUED_PICTURES);
    let stalled = three.stall_handle().expect("the model");
    let held = stalled.lock().expect("the model");
    let first = three.send_after_loss(&server.uncompressed(&many(2, 8)));
    let second = three.send_after_loss(&server.uncompressed(&many(3, 8)));
    let third = three.send_after_loss(&server.uncompressed(&many(4, 8)));
    drop(held);
    assert_eq!(on_cpu(&first.gpu), 0, "8 queued");
    assert_eq!(on_cpu(&second.gpu), 0, "16 queued");
    assert_eq!(on_cpu(&third.gpu), 8, "the stalled queue is full");
    // The render side takes again: the queue empties.
    three.shown();
    let after = three.send(&server.uncompressed(&many(5, 4)));
    assert_eq!(on_cpu(&after.gpu), 0, "room again");
    assert_eq!(three.refusals, 0, "nothing was refused");
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&refresh(6)));
}

// Every reader of pictures in the store costs a read-back; one more than the
// limit leaves the GPU for good, and the details say why. Later pictures
// take the CPU mode.
#[test]
fn read_backs_above_the_limit_leave_the_gpu() {
    let Some((mut three, mut server)) = opened(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let limit = u8::try_from(MAX_READ_BACKS).expect("a small limit");
    for n in 0..=limit {
        let frame_id = u32::from(n) * 2 + 1;
        three.send(&server.uncompressed(&framed(
            frame_id,
            vec![avc420(&[region(0, 0, 16, 16)], &unit(n))],
        )));
        three.send(&server.uncompressed(&framed(
            frame_id + 1,
            vec![copy(1, 1, rect(0, 0, 16, 16), &[(32, 32)])],
        )));
    }
    assert_eq!(
        three.policy().h264_counts().read_backs(),
        u64::from(MAX_READ_BACKS) + 1
    );
    let observation = three.policy().observation();
    assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
    assert_eq!(
        observation.picture_path_reason.as_deref(),
        Some("left the GPU: too many read-backs")
    );
    let step = three.send(&server.uncompressed(&framed(
        500,
        vec![avc420(&[region(0, 0, 16, 16)], &unit(1))],
    )));
    assert_eq!(on_cpu(&step.gpu), 1, "the CPU mode from now on");
    three.assert_surfaces_equal(&server.uncompressed(&refresh(501)));
}

// A read-back that fails leaves the GPU without a panic: the renderer gone
// (`NoRenderer`), or one that never answers (`TimedOut`, within the bound).
// The pixels not paid back are reported for task 3.8, the details give the
// reason, and the connection goes on in the CPU mode.
#[test]
fn a_failing_read_back_leaves_the_gpu_and_reports_what_was_not_paid_back() {
    for (render, failure) in [
        (Render::Model, ReadBackFailure::NoRenderer),
        (Render::Silent, ReadBackFailure::TimedOut),
    ] {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            continue;
        };
        three.send(
            &server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])),
        );
        if failure == ReadBackFailure::NoRenderer {
            three.end_renderer();
        }
        let started = Instant::now();
        three.send_after_loss(&server.uncompressed(&framed(
            2,
            vec![copy(1, 1, rect(8, 8, 24, 24), &[(40, 40)])],
        )));
        assert!(
            started.elapsed() < super::gpu::READ_BACK_WAIT + Duration::from_secs(2),
            "the session thread waits at most the bound"
        );
        let unpaid = three.unpaid();
        assert!(
            matches!(
                unpaid.as_slice(),
                [Unpaid::Surface { surface: SurfaceId(1), why, .. }] if *why == failure
            ),
            "{unpaid:?}"
        );
        let observation = three.policy().observation();
        assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
        assert!(
            observation
                .picture_path_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("left the GPU: a read-back failed")),
            "{observation:?}"
        );
        assert_eq!(three.policy().h264_counts().read_backs(), 0);
        let step = three.send_after_loss(&server.uncompressed(&framed(
            3,
            vec![avc420(&[region(32, 32, 64, 64)], &unit(2))],
        )));
        assert_eq!(
            on_cpu(&step.gpu),
            1,
            "the connection goes on in the CPU mode"
        );
    }
}

// The session drops its store (the canvas took over): the tap leaves the
// GPU at the next picture, converts it on the CPU, and reports the pixels
// only the store had.
#[test]
fn a_store_that_is_gone_leaves_the_gpu() {
    let Some((mut three, mut server)) = opened(Fake::planes(W, H), Render::Model) else {
        return;
    };
    three.send(&server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])));
    three.drop_store();
    let step = three.send_after_loss(&server.uncompressed(&framed(
        2,
        vec![avc420(&[region(32, 32, 64, 64)], &unit(2))],
    )));
    assert_eq!(on_cpu(&step.gpu), 1);
    assert!(matches!(
        three.unpaid().as_slice(),
        [Unpaid::Surface {
            why: ReadBackFailure::NoRenderer,
            ..
        }]
    ));
    assert_eq!(
        three.policy().observation().picture_path_reason.as_deref(),
        Some("left the GPU: the session's frame store is gone")
    );
}

// A push the store refuses (a broken contract: the tap asked room for every
// picture) leaves the GPU without a panic: the refused pictures' pixels are
// converted on the CPU into upstream's surface, and the frame after shows
// upstream's image again, from upstream's surface.
#[test]
fn a_refused_push_leaves_the_gpu_and_converts_the_pictures_on_the_cpu() {
    let Some((mut three, mut server)) = opened(Fake::planes(W, H), Render::Model) else {
        return;
    };
    three.send(&server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])));
    three.refuse_next_push();
    three.send_after_loss(&server.uncompressed(&framed(
        2,
        vec![
            clearcodec(rect(40, 40, 48, 48), [1, 2, 3]),
            avc420(&[region(16, 16, 64, 64)], &unit(2)),
        ],
    )));
    assert_eq!(three.refusals, 1);
    assert_eq!(
        three.policy().observation().picture_path_reason.as_deref(),
        Some("left the GPU: the frame store refused pictures")
    );
    assert!(three.unpaid().is_empty(), "every pixel was paid back");
    three.assert_surfaces_equal(&server.uncompressed(&refresh(3)));
    let step =
        three.send(&server.uncompressed(&framed(4, vec![avc420(&[region(0, 0, 8, 8)], &unit(3))])));
    assert_eq!(on_cpu(&step.gpu), 1, "the CPU mode from now on");
}
// AVC444 updates on a connection that sends AVC420 to the GPU go there too
// (task 4.2; until then they took the CPU mode), over held AVC420 pixels,
// and a copy reads both.
#[test]
fn avc444_on_a_connection_sending_avc420_to_the_gpu_goes_there_too() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        three.send(
            &server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 48, 48)], &unit(1))])),
        );
        let step = three.send(&server.uncompressed(&framed(
            2,
            vec![
                avc444(Codec1Type::Avc444, luma(&[rect(16, 16, 64, 40)], &unit(2))),
                avc420(&[region(40, 40, 64, 64)], &unit(3)),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 0, "AVC420 on the GPU");
        assert!(
            !step.gpu.calls.iter().any(|call| matches!(
                call,
                Call::BitmapUpdated {
                    codec: Codec1Type::Avc444,
                    ..
                }
            )),
            "AVC444 on the GPU"
        );
        three.send(
            &server.uncompressed(&framed(3, vec![copy(1, 1, rect(0, 0, 64, 64), &[(0, 0)])])),
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(4)));
    });
}

// A protocol reset the application asks for while pixels are held drops the
// surfaces; the output keeps their last pixels, as upstream's does, H.264
// is ignored until the confirmation, and the stream goes on after it.
#[test]
fn a_protocol_reset_while_holding() {
    let reset_capable = CapabilitySet::V10_7 {
        flags: CapabilitiesV107Flags::SMALL_CACHE,
    };
    let Some((mut three, mut server)) =
        opened_confirming(Fake::planes(W, H), Render::Model, &reset_capable)
    else {
        return;
    };
    let step = three
        .send(&server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 48, 48)], &unit(1))])));
    assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
    for pipeline in three.pipelines() {
        assert!(
            pipeline.request_protocol_reset().is_some(),
            "V10.7 allows a protocol reset"
        );
    }
    let step = three.send(&server.uncompressed(&framed(
        2,
        vec![avc420(&[region(16, 16, 64, 64)], &unit(2))],
    )));
    assert_eq!(on_cpu(&step.gpu), 0, "ignored by all three");
    assert!(
        step.direct.decoder_calls.iter().all(|call| !matches!(
            call,
            crate::rdp::egfx::differential::DecoderCall::DecodeYuv420(_)
        )),
        "nothing decoded while resetting"
    );
    three.send(&server.uncompressed(&[confirm(&reset_capable)]));
    three.send(&server.uncompressed(&[
        reset_pdu(W, H),
        create_surface_pdu(W, H),
        map_surface_pdu(),
    ]));
    let step = three
        .send(&server.uncompressed(&framed(3, vec![avc420(&[region(8, 8, 40, 40)], &unit(3))])));
    assert_eq!(on_cpu(&step.gpu), 0, "on the GPU again");
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&refresh(4)));
}

/// The median time upstream alone, the tap on the CPU and the tap on the GPU
/// take to process full-HD AVC420 updates (a 1920x1088 picture for a
/// 1920x1080 surface): the decoder's own time and its plane copy included on
/// every side; for the GPU tap, the queue check and the held region, without
/// the session's push (a section under the store's lock) and without the
/// render side. Ignored: run with `--ignored` in a release build.
#[test]
#[ignore = "timing; run with --ignored in release"]
fn the_gpu_mode_costs_this_much_per_full_hd_update() {
    let (width, height) = (1920, 1080);
    let mut three = ThreeWay::new(Fake::planes(width, 1088), Render::Silent).expect("the model");
    let mut server = ServerStream::new();
    three.start();
    three.send(&server.uncompressed(&[confirm(&with_avc420())]));
    three.send(&server.uncompressed(&[
        reset_pdu(width, height),
        create(1, width, height),
        map(1, 0, 0),
    ]));
    // The first present gives the store the output's size.
    three.send(&server.uncompressed(&framed(1, vec![uncompressed(rect(0, 0, 8, 8), [1, 2, 3])])));
    let cases: [(&str, Vec<ironrdp_egfx::pdu::Avc420Region>); 2] = [
        ("whole surface", vec![region(0, 0, width, height)]),
        ("a 400x40 line", vec![region(100, 500, 500, 540)]),
    ];
    for (name, regions) in cases {
        let mut times: [Vec<f64>; 3] = Default::default();
        for n in 0..30_u8 {
            let update = avc420_to(1, full_rect(width, height), &regions, &unit(n));
            let message = server.uncompressed(&framed(u32::from(n) + 2, vec![update]));
            let (step, taken) = three.send_timed(&message);
            assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
            for (side, time) in times.iter_mut().zip(taken) {
                side.push(time.as_secs_f64() * 1000.0);
            }
        }
        let [direct, cpu, gpu] = times.map(|mut side| {
            side.sort_by(f64::total_cmp);
            side[side.len() / 2]
        });
        eprintln!(
            "{name}: upstream alone {direct:.2} ms, tap on the CPU {cpu:.2} ms ({:+.2}), \
             tap on the GPU {gpu:.2} ms ({:+.2})",
            cpu - direct,
            gpu - direct
        );
    }
}

/// The three sides on an output of `output` size with `surfaces` (id,
/// width, height, origin) created and mapped, after a first frame that
/// presents the whole output, which gives the store the output's size.
fn opened_on(
    fake: Fake,
    render: Render,
    output: (u16, u16),
    surfaces: &[(u16, u16, u16, (u32, u32))],
) -> Option<(ThreeWay, ServerStream)> {
    let (mut three, mut server) = opened(fake, render)?;
    let mut setup = vec![reset_pdu(output.0, output.1)];
    for &(id, width, height, (x, y)) in surfaces {
        setup.push(create(id, width, height));
        setup.push(map(id, x, y));
    }
    three.send(&server.uncompressed(&setup));
    three.send(&server.uncompressed(&framed(
        900,
        vec![uncompressed(rect(0, 0, 1, 1), [9, 9, 9])],
    )));
    Some((three, server))
}

/// `count` distinct one-pixel region rectangles on a `width`-wide area,
/// starting at pixel `first` (row by row).
fn pixels_as_regions(first: u32, count: u32, width: u16) -> Vec<ironrdp_egfx::pdu::Avc420Region> {
    (first..first + count)
        .map(|n| {
            let x = u16::try_from(n % u32::from(width)).expect("a test surface");
            let y = u16::try_from(n / u32::from(width)).expect("a test surface");
            region(x, y, x + 1, y + 1)
        })
        .collect()
}

/// Region rectangles of `count` pixels from the `first` on, every second
/// pixel of every second row of a `width`-wide area: no two share an edge,
/// so they are held as that many rectangles (a held region merges those
/// that do, task 4.2 fix round).
fn spaced_pixels_as_regions(
    first: u32,
    count: u32,
    width: u16,
) -> Vec<ironrdp_egfx::pdu::Avc420Region> {
    let per_row = u32::from(width / 2);
    (first..first + count)
        .map(|n| {
            let x = u16::try_from(2 * (n % per_row)).expect("a test surface");
            let y = u16::try_from(2 * (n / per_row)).expect("a test surface");
            region(x, y, x + 1, y + 1)
        })
        .collect()
}

/// A solid fill of surface 1 with one rectangle per pixel of `count`
/// distinct pixels on a `width`-wide area.
fn fill_pixels(count: u32, width: u16) -> GfxPdu {
    solid_fill(
        (0..count)
            .map(|n| {
                let x = u16::try_from(n % u32::from(width)).expect("a test surface");
                let y = u16::try_from(n / u32::from(width)).expect("a test surface");
                rect(x, y, x + 1, y + 1)
            })
            .collect(),
    )
}

// Task 3.7 review, blocking finding: hostile rectangle counts cost the GPU
// tap what they cost the tap on the CPU. An AVC420 update with 20,000
// one-pixel region rectangles over held pixels takes the CPU mode, which is
// exact at any count, after the surface is paid back; a solid fill with as
// many rectangles over held pixels pays the surface back first; many small
// writers that cut a held region finely get it paid back at the cap. Every
// step shows upstream alone's image.
#[test]
fn hostile_rectangle_counts_take_the_cpu_mode_and_stay_upstreams() {
    let (width, height) = (256, 128);
    let Some((mut three, mut server)) = opened_on(
        Fake::planes(width, height),
        Render::Model,
        (width, height),
        &[(1, width, height, (0, 0))],
    ) else {
        return;
    };
    let whole = |frame_id: u32, n: u8| {
        framed(
            frame_id,
            vec![avc420_to(
                1,
                rect(0, 0, width, height),
                &[region(0, 0, width, height)],
                &unit(n),
            )],
        )
    };
    let step = three.send(&server.uncompressed(&whole(1, 1)));
    assert_eq!(on_cpu(&step.gpu), 0, "held on the GPU");

    let regions = pixels_as_regions(0, 20_000, 200);
    let hostile = framed(
        2,
        vec![avc420_to(1, rect(0, 0, width, height), &regions, &unit(2))],
    );
    let (step, [direct, cpu, gpu]) = three.send_timed(&server.uncompressed(&hostile));
    assert_eq!(
        on_cpu(&step.gpu),
        20_000,
        "the CPU mode, one bitmap per rectangle"
    );
    eprintln!("20,000 region rectangles: upstream {direct:?}, CPU tap {cpu:?}, GPU tap {gpu:?}");
    assert!(
        gpu < cpu * 2 + Duration::from_millis(500),
        "the GPU tap ({gpu:?}) costs about what the CPU tap does ({cpu:?})"
    );

    three.send(&server.uncompressed(&whole(3, 3)));
    let read_backs = three.policy().h264_counts().read_backs();
    let fill = framed(4, vec![fill_pixels(20_000, 200)]);
    let (_, [direct, cpu, gpu]) = three.send_timed(&server.uncompressed(&fill));
    eprintln!("a fill of 20,000 rectangles: upstream {direct:?}, CPU tap {cpu:?}, GPU tap {gpu:?}");
    assert!(
        gpu < cpu * 2 + Duration::from_millis(500),
        "{gpu:?} against {cpu:?}"
    );
    assert_eq!(
        three.policy().h264_counts().read_backs(),
        read_backs + 1,
        "paid back first"
    );

    // One writer per pixel, each alone: the region is paid back once it
    // passes its cap, and the writers after it cut nothing.
    three.send(&server.uncompressed(&whole(5, 5)));
    let read_backs = three.policy().h264_counts().read_backs();
    let writers: Vec<GfxPdu> = (0..600_u16)
        .map(|n| {
            solid_fill(vec![rect(
                2 * (n % 100),
                2 * (n / 100),
                2 * (n % 100) + 1,
                2 * (n / 100) + 1,
            )])
        })
        .collect();
    three.send(&server.uncompressed(&framed(6, writers)));
    assert_eq!(
        three.policy().h264_counts().read_backs(),
        read_backs + 1,
        "paid back at the cap, once"
    );
    let step = three.send(&server.uncompressed(&whole(7, 7)));
    assert_eq!(on_cpu(&step.gpu), 0, "the GPU again");
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&refresh(8)));
}

// The caps of held rectangles: a surface whose held region would pass
// `MAX_HELD_RECTS` is paid back and the update takes the CPU mode; the
// output passing `MAX_OUTPUT_HELD_RECTS` pays back every surface.
#[test]
fn held_regions_are_paid_back_at_their_caps() {
    use super::gpu::{MAX_HELD_RECTS, MAX_OUTPUT_HELD_RECTS, MAX_UPDATE_RECTS};
    let side = 128;
    let Some((mut three, mut server)) = opened_on(
        Fake::planes(side, side),
        Render::Model,
        (3 * side, side),
        &[
            (1, side, side, (0, 0)),
            (2, side, side, (u32::from(side), 0)),
            (3, side, side, (2 * u32::from(side), 0)),
        ],
    ) else {
        return;
    };
    let per_update = u32::try_from(MAX_UPDATE_RECTS).expect("small");
    let updates_to_fill = u32::try_from(MAX_HELD_RECTS).expect("small") / per_update;
    let fill = |surface: u16, frame_id: u32| {
        let updates = (0..updates_to_fill)
            .map(|n| {
                avc420_to(
                    surface,
                    rect(0, 0, side, side),
                    &spaced_pixels_as_regions(n * per_update, per_update, side),
                    &unit(u8::try_from(n).expect("small")),
                )
            })
            .collect();
        framed(frame_id, updates)
    };
    // Surface 1 at its cap, in one frame: one more rectangle takes the CPU.
    let step = three.send(&server.uncompressed(&fill(1, 1)));
    assert_eq!(on_cpu(&step.gpu), 0, "at the cap");
    let one_more = framed(
        2,
        vec![avc420_to(
            1,
            rect(0, 0, side, side),
            &spaced_pixels_as_regions(updates_to_fill * per_update, 1, side),
            &unit(99),
        )],
    );
    let read_backs = three.policy().h264_counts().read_backs();
    let step = three.send(&server.uncompressed(&one_more));
    assert_eq!(on_cpu(&step.gpu), 1, "past the surface's cap: the CPU mode");
    assert_eq!(
        three.policy().h264_counts().read_backs(),
        read_backs + 1,
        "surface 1 paid back"
    );
    // Surfaces 1 and 2 at their caps fill the output's; one rectangle more
    // on surface 3 pays both back.
    assert_eq!(
        MAX_OUTPUT_HELD_RECTS,
        2 * MAX_HELD_RECTS,
        "the test fills two surfaces"
    );
    three.send(&server.uncompressed(&fill(1, 3)));
    three.send(&server.uncompressed(&fill(2, 4)));
    let read_backs = three.policy().h264_counts().read_backs();
    let third = framed(
        5,
        vec![avc420_to(
            3,
            rect(0, 0, side, side),
            &[region(0, 0, 8, 8)],
            &unit(98),
        )],
    );
    let step = three.send(&server.uncompressed(&third));
    assert_eq!(on_cpu(&step.gpu), 1, "past the output's cap: the CPU mode");
    assert_eq!(
        three.policy().h264_counts().read_backs(),
        read_backs + 2,
        "surfaces 1 and 2 paid back"
    );
    let step = three.send(&server.uncompressed(&framed(
        6,
        vec![avc420_to(
            3,
            rect(0, 0, side, side),
            &[region(0, 0, 8, 8)],
            &unit(97),
        )],
    )));
    assert_eq!(on_cpu(&step.gpu), 0, "room again");
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&framed(
        7,
        vec![
            map(1, 0, 0),
            map(2, u32::from(side), 0),
            map(3, 2 * u32::from(side), 0),
        ],
    )));
}

// Orphans beyond the cap are given up and reported: surfaces deleted while
// holding many rectangles each.
#[test]
fn orphans_beyond_the_cap_are_given_up_and_reported() {
    use super::gpu::MAX_UPDATE_RECTS;
    let side = 128;
    let Some((mut three, mut server)) = opened_on(
        Fake::planes(side, side),
        Render::Model,
        (2 * side, side),
        &[
            (1, side, side, (0, 0)),
            (2, side, side, (u32::from(side), 0)),
        ],
    ) else {
        return;
    };
    let per_update = u32::try_from(MAX_UPDATE_RECTS).expect("small");
    let many = |surface: u16, frame_id: u32| {
        let updates = (0..3)
            .map(|n| {
                avc420_to(
                    surface,
                    rect(0, 0, side, side),
                    &spaced_pixels_as_regions(n * per_update, per_update, side),
                    &unit(u8::try_from(n).expect("small")),
                )
            })
            .collect();
        framed(frame_id, updates)
    };
    three.send(&server.uncompressed(&many(1, 1)));
    three.send(&server.uncompressed(&many(2, 2)));
    three.send(&server.uncompressed(&framed(
        3,
        vec![GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 })],
    )));
    assert!(three.unpaid().is_empty(), "192 orphans are within the cap");
    three.send_after_loss(&server.uncompressed(&framed(
        4,
        vec![GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 2 })],
    )));
    let unpaid = three.unpaid();
    assert!(
        matches!(unpaid.as_slice(), [Unpaid::Output { rects }] if rects.len() > 256),
        "{} entries",
        unpaid.len()
    );
}

// Task 3.7 review: a window mapping upstream refuses (an empty mapped area,
// one larger than the surface, a target too large) leaves the surface on the
// output, where later writes show and pictures go to the GPU again.
#[test]
fn a_window_mapping_upstream_refuses_leaves_the_surface_on_the_output() {
    use ironrdp_egfx::pdu::MapSurfaceToScaledWindowPdu;
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let refused = [
            GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
                surface_id: 1,
                window_id: 7,
                mapped_width: 0,
                mapped_height: u32::from(H),
            }),
            GfxPdu::MapSurfaceToWindow(MapSurfaceToWindowPdu {
                surface_id: 1,
                window_id: 7,
                mapped_width: u32::from(W) + 1,
                mapped_height: u32::from(H),
            }),
            GfxPdu::MapSurfaceToScaledWindow(MapSurfaceToScaledWindowPdu {
                surface_id: 1,
                window_id: 7,
                mapped_width: u32::from(W),
                mapped_height: u32::from(H),
                target_width: 40_000,
                target_height: 10,
            }),
        ];
        for (n, mapping) in refused.into_iter().enumerate() {
            let frame_id = 10 * u32::try_from(n).expect("small");
            let step = three.send(&server.uncompressed(&framed(
                frame_id + 1,
                vec![avc420(&[region(0, 0, 48, 48)], &unit(1))],
            )));
            assert_eq!(on_cpu(&step.gpu), 0);
            three.send(&server.uncompressed(&framed(frame_id + 2, vec![mapping])));
            three.send(&server.uncompressed(&framed(
                frame_id + 3,
                vec![clearcodec(rect(0, 0, 16, 16), [7, 8, 9])],
            )));
            let step = three.send(&server.uncompressed(&framed(
                frame_id + 4,
                vec![avc420(&[region(32, 32, 64, 64)], &unit(2))],
            )));
            assert_eq!(on_cpu(&step.gpu), 0, "still on the output: the GPU");
        }
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(99)));
    });
}

// Task 3.7 review: another surface mapped over held pixels shows over them,
// as upstream's does: they are paid back first.
#[test]
fn another_surface_mapped_over_held_pixels_shows_over_them() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) =
            opened_on(Fake::planes(W, H), render, (2 * W, H), &[(1, W, H, (0, 0))])
        else {
            return;
        };
        three.send(&server.uncompressed(&[create(2, 32, 32)]));
        three.send(&server.uncompressed(&framed(
            1,
            vec![
                uncompressed_to(2, rect(0, 0, 32, 32), [70, 80, 90]),
                avc420(&[region(0, 0, 64, 64)], &unit(1)),
            ],
        )));
        let read_backs = three.policy().h264_counts().read_backs();
        three.send(&server.uncompressed(&framed(2, vec![map(2, 16, 16)])));
        assert_eq!(
            three.policy().h264_counts().read_backs(),
            read_backs + 1,
            "surface 1 paid back"
        );
        // Task 4.2 fix round: only an update that paints under surface 2
        // takes the CPU mode; one beside it goes to the GPU.
        let step = three.send(&server.uncompressed(&framed(
            3,
            vec![avc420(&[region(16, 16, 24, 24)], &unit(2))],
        )));
        assert_eq!(on_cpu(&step.gpu), 1, "under surface 2: the CPU mode");
        let step = three
            .send(&server.uncompressed(&framed(4, vec![avc420(&[region(0, 0, 8, 8)], &unit(3))])));
        assert_eq!(on_cpu(&step.gpu), 0, "beside it: the GPU");
        three.send(&server.uncompressed(&framed(5, vec![map(2, 80, 16)])));
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(6)));
    });
}

// Found with task 4.2: a surface created and mapped over held pixels in one
// message, the creation and the mapping in one run. The mapping's pay-back
// is asked once the creation is followed, so the held pixels it covers are
// paid back first, as when the two come in separate messages.
#[test]
fn a_surface_created_and_mapped_over_held_pixels_in_one_message_shows_over_them() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) =
            opened_on(Fake::planes(W, H), render, (2 * W, H), &[(1, W, H, (0, 0))])
        else {
            return;
        };
        three.send(
            &server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 64, 64)], &unit(1))])),
        );
        let read_backs = three.policy().h264_counts().read_backs();
        three.send(&server.uncompressed(&framed(
            2,
            vec![
                create(2, 32, 32),
                uncompressed_to(2, rect(0, 0, 32, 32), [70, 80, 90]),
                map(2, 16, 16),
            ],
        )));
        assert_eq!(
            three.policy().h264_counts().read_backs(),
            read_backs + 1,
            "surface 1 paid back"
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(3)));
    });
}

// Task 3.7 review: two pictures over the same pixels, neither in the store
// yet, then a reader in the same frame: each pixel is paid back from the
// newer picture.
#[test]
fn a_reader_of_overlapping_pictures_not_in_the_store_gets_the_newer_one() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let step = three.send(&server.uncompressed(&framed(
            1,
            vec![
                avc420(&[region(0, 0, 32, 32)], &unit(1)),
                avc420(&[region(16, 16, 48, 48)], &unit(2)),
                copy(1, 1, rect(8, 8, 40, 40), &[(32, 32)]),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 0);
        assert_eq!(
            three.policy().h264_counts().read_backs(),
            0,
            "converted, not read"
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(2)));
    });
}

// Task 3.7 review: after a read-back times out, leaving the GPU reports the
// other surfaces' held pixels without asking the store again, so the
// session thread waits once.
#[test]
fn after_a_timed_out_read_back_the_store_is_not_asked_again() {
    let Some((mut three, mut server)) = opened_on(
        Fake::planes(W, H),
        Render::Silent,
        (2 * W, H),
        &[(1, W, H, (0, 0)), (2, W, H, (u32::from(W), 0))],
    ) else {
        return;
    };
    three.send(&server.uncompressed(&framed(
        1,
        vec![
            avc420(&[region(0, 0, 32, 32)], &unit(1)),
            avc420_to(2, full_rect(W, H), &[region(0, 0, 32, 32)], &unit(2)),
        ],
    )));
    let started = Instant::now();
    three.send_after_loss(&server.uncompressed(&framed(
        2,
        vec![copy(1, 1, rect(0, 0, 16, 16), &[(40, 40)])],
    )));
    let waited = started.elapsed();
    assert_eq!(three.read_backs_asked(), 1, "asked once");
    assert!(
        waited < 2 * super::gpu::READ_BACK_WAIT,
        "waited {waited:?}, once at most"
    );
    let unpaid = three.unpaid();
    let surfaces: Vec<_> = unpaid
        .iter()
        .map(|unpaid| match unpaid {
            Unpaid::Surface { surface, why, .. } => (surface.0, *why),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        surfaces,
        [
            (1, ReadBackFailure::TimedOut),
            (2, ReadBackFailure::TimedOut)
        ]
    );
}

/// The StartFrame of frame `frame_id`.
pub(super) fn start_frame(frame_id: u32) -> GfxPdu {
    GfxPdu::StartFrame(StartFramePdu {
        timestamp: Timestamp {
            milliseconds: 0,
            seconds: 0,
            minutes: 0,
            hours: 0,
        },
        frame_id,
    })
}

/// The EndFrame of frame `frame_id`.
pub(super) fn end_frame(frame_id: u32) -> GfxPdu {
    GfxPdu::EndFrame(ironrdp_egfx::pdu::EndFramePdu { frame_id })
}

// Task 3.8, from the 3.7 review: 256 thin stripes held, then one solid fill
// of 64 thin lines over them, which would cut them into about 16,600
// rectangles (514 ms on the GPU tap against 0.19 ms upstream alone, release
// build). The surface is paid back before the fill is forwarded, so the
// fill cuts nothing; the image stays upstream alone's. The pay-back writes
// at most one update per stripe, whole: a cut region would be paid back in
// some 16,600 pieces. The times are printed only.
#[test]
fn a_fill_that_would_fragment_held_pixels_pays_them_back_first() {
    use super::gpu::{MAX_HELD_RECTS, MAX_UPDATE_RECTS};
    let (width, height) = (512, 128);
    let Some((mut three, mut server)) = opened_on(
        Fake::planes(width, height),
        Render::Model,
        (width, height),
        &[(1, width, height, (0, 0))],
    ) else {
        return;
    };
    let per_update = u16::try_from(MAX_UPDATE_RECTS).expect("small");
    let stripes = u16::try_from(MAX_HELD_RECTS).expect("small") / per_update;
    let updates = (0..stripes)
        .map(|n| {
            let regions: Vec<_> = (0..per_update)
                .map(|k| {
                    let x = 2 * (n * per_update + k);
                    region(x, 0, x + 1, height)
                })
                .collect();
            avc420_to(
                1,
                rect(0, 0, width, height),
                &regions,
                &unit(u8::try_from(n).expect("small")),
            )
        })
        .collect();
    let step = three.send(&server.uncompressed(&framed(1, updates)));
    assert_eq!(
        on_cpu(&step.gpu),
        0,
        "{MAX_HELD_RECTS} stripes held on the GPU"
    );
    let read_backs = three.policy().h264_counts().read_backs();
    three.gpu_picture_payloads();
    let lines = (0..per_update)
        .map(|n| rect(0, 2 * n + 1, width, 2 * n + 2))
        .collect();
    let (_, [direct, cpu, gpu]) =
        three.send_timed(&server.uncompressed(&framed(2, vec![solid_fill(lines)])));
    eprintln!(
        "{MAX_HELD_RECTS} stripes and a fill of {MAX_UPDATE_RECTS} lines: upstream {direct:?}, \
         CPU tap {cpu:?}, GPU tap {gpu:?}"
    );
    assert_eq!(
        three.policy().h264_counts().read_backs(),
        read_backs + 1,
        "paid back once"
    );
    let paid_back: usize = three.gpu_picture_payloads().iter().sum();
    let whole_stripes = MAX_HELD_RECTS * (super::cpu::UPDATE_OVERHEAD + 4 * usize::from(height));
    assert!(
        (1..=whole_stripes).contains(&paid_back),
        "the pay-back wrote {paid_back} bytes; {MAX_HELD_RECTS} whole stripes are {whole_stripes}"
    );
    let step = three.send(&server.uncompressed(&framed(
        3,
        vec![avc420_to(
            1,
            rect(0, 0, width, height),
            &[region(0, 0, 64, 64)],
            &unit(9),
        )],
    )));
    assert_eq!(on_cpu(&step.gpu), 0, "the GPU again");
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&refresh(4)));
}

// Task 3.8 review: the same fragmentation for pixels only the store has.
// After the tap left the GPU and before the next frame's end, surface 2 is
// mapped over surface 1's 256 held stripes and surface 1 is deleted: the
// stripes are orphans, and reported. One solid fill of 64 thin lines on
// surface 2 would cut them, and the record of what was reported, into about
// 16,600 rectangles each (455.7 ms in release, cleaning up). They are given
// up within the fill's bounds instead, and reported. The times are printed
// only: `a_write_that_would_fragment_orphans_gives_them_up_within_its_bounds`
// bounds what is left to cut, without a clock.
#[test]
fn a_fill_that_would_fragment_orphans_gives_them_up_within_its_bounds() {
    use super::gpu::{MAX_HELD_RECTS, MAX_UPDATE_RECTS};
    let (width, height) = (512, 128);
    let Some((mut three, mut server)) = opened_on(
        Fake::planes(width, height),
        Render::Model,
        (width, height),
        &[(1, width, height, (0, 0))],
    ) else {
        return;
    };
    let per_update = u16::try_from(MAX_UPDATE_RECTS).expect("small");
    let stripes = u16::try_from(MAX_HELD_RECTS).expect("small") / per_update;
    let updates = (0..stripes)
        .map(|n| {
            let regions: Vec<_> = (0..per_update)
                .map(|k| {
                    let x = 2 * (n * per_update + k);
                    region(x, 0, x + 1, height)
                })
                .collect();
            avc420_to(
                1,
                rect(0, 0, width, height),
                &regions,
                &unit(u8::try_from(n).expect("small")),
            )
        })
        .collect();
    let step = three.send(&server.uncompressed(&framed(1, updates)));
    assert_eq!(
        on_cpu(&step.gpu),
        0,
        "{MAX_HELD_RECTS} stripes held on the GPU"
    );
    three.leave_gpu();
    assert!(three.unpaid().is_empty(), "paid back");
    three.send(&server.uncompressed(&[
        start_frame(2),
        create(2, width, height),
        map(2, 0, 0),
        GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 }),
    ]));
    let unpaid = three.unpaid();
    assert!(
        matches!(unpaid.as_slice(), [Unpaid::Output { .. }]),
        "the stripes are orphans, reported: {unpaid:?}"
    );
    let lines = (0..per_update)
        .map(|n| rect(0, 2 * n + 1, width, 2 * n + 2))
        .collect();
    let fill = GfxPdu::SolidFill(ironrdp_egfx::pdu::SolidFillPdu {
        surface_id: 2,
        fill_pixel: ironrdp_egfx::pdu::Color {
            b: 1,
            g: 2,
            r: 3,
            xa: 255,
        },
        rectangles: lines,
    });
    let (_, [direct, cpu, gpu]) = three.send_timed(&server.uncompressed(&[fill]));
    eprintln!(
        "{MAX_HELD_RECTS} orphaned stripes and a fill of {MAX_UPDATE_RECTS} lines: upstream \
         {direct:?}, CPU tap {cpu:?}, GPU tap {gpu:?}"
    );
    let unpaid = three.unpaid();
    assert!(
        matches!(unpaid.as_slice(), [Unpaid::Output { rects }] if !rects.is_empty()),
        "given up within the fill's bounds, reported: {unpaid:?}"
    );
}

// Task 3.8, from the 3.7 review: a host that loops creating a small surface
// anew somewhere else on the output, drawing a picture of 64 rectangles on
// the GPU and ending the frame, leaves orphans that pass their cap again and
// again; the reports that wait for the session stay capped, however long it
// does not take them.
#[test]
fn reports_of_a_looping_host_stay_capped() {
    use super::gpu::MAX_UNPAID;
    let Some((mut three, mut server)) = opened(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let side = 8;
    for n in 0..200_u16 {
        let (x, y) = (u32::from(n % 8 * side), u32::from(n / 8 % 8 * side));
        let mut pdus = vec![create(1, side, side), map(1, x, y)];
        pdus.extend(framed(
            u32::from(n) + 1,
            vec![avc420_to(
                1,
                rect(0, 0, side, side),
                &spaced_pixels_as_regions(0, u32::from(side * side / 4), side),
                &unit(u8::try_from(n % 256).expect("small")),
            )],
        ));
        let step = three.send_after_loss(&server.uncompressed(&pdus));
        assert_eq!(on_cpu(&step.gpu), 0, "cycle {n}: on the GPU");
    }
    let unpaid = three.unpaid();
    assert!(!unpaid.is_empty(), "orphans were given up");
    assert!(
        unpaid.len() <= MAX_UNPAID,
        "{} reports wait for the session",
        unpaid.len()
    );
}

// Task 3.8: after the tap left the GPU, a surface whose held pixels were
// paid back into it is deleted before a frame's end put them into upstream's
// image: they never get there, and are reported for the session to ask the
// host for the picture again (the store, while it shows, keeps them). Mapped
// again where it was instead, upstream shows the surface anew and nothing is
// reported (`avc420_alone_goes_to_the_gpu_and_shows_what_upstream_alone_shows`).
#[test]
fn after_leaving_the_gpu_pixels_a_deleted_surface_takes_along_are_reported() {
    let Some((mut three, mut server)) = opened(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let step = three
        .send(&server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])));
    assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
    three.leave_gpu();
    assert!(three.unpaid().is_empty(), "paid back");
    three.send(&server.uncompressed(&framed(
        2,
        vec![GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 })],
    )));
    let unpaid = three.unpaid();
    assert!(
        matches!(unpaid.as_slice(), [Unpaid::Output { rects }] if !rects.is_empty()),
        "{unpaid:?}"
    );
    assert_ne!(three.session_image(), three.upstream_image());
}

// Task 3.8: a switch to the canvas with nothing held pays nothing back and
// reports nothing; the canvas shows upstream alone's image, the details say
// conversion on the CPU and why, and later pictures take the CPU mode.
#[test]
fn a_switch_to_the_canvas_with_nothing_held_shows_upstreams_image() {
    let Some((mut three, mut server)) = opened(Fake::planes(W, H), Render::Model) else {
        return;
    };
    three.send(&server.uncompressed(&framed(1, vec![clearcodec(full_rect(W, H), [40, 50, 60])])));
    let shown = three.use_canvas();
    assert_eq!(shown, three.upstream_image());
    assert!(three.unpaid().is_empty());
    assert_eq!(three.read_backs_asked(), 0);
    let observation = three.policy().observation();
    assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
    assert_eq!(
        observation.picture_path_reason.as_deref(),
        Some("left the GPU: the canvas shows the session")
    );
    let step = three
        .send(&server.uncompressed(&framed(2, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])));
    assert_eq!(on_cpu(&step.gpu), 1, "the CPU mode from now on");
}

// Task 3.8: a switch to the canvas while pixels are held reads them back
// and paints them into the session's image at once, before any frame's end
// would: the canvas gets upstream alone's image without asking the host.
// The GPU was in use before; on the canvas, later frames show upstream's
// image.
#[test]
fn a_switch_to_the_canvas_paints_held_pixels_into_the_image_at_once() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        three.send(
            &server.uncompressed(&framed(1, vec![clearcodec(full_rect(W, H), [40, 50, 60])])),
        );
        let step = three.send(&server.uncompressed(&framed(
            2,
            vec![
                avc420(&[region(8, 8, 40, 40), region(30, 2, 64, 10)], &unit(1)),
                clearcodec(rect(20, 20, 28, 28), [7, 8, 9]),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
        assert_ne!(
            three.session_image(),
            three.upstream_image(),
            "the session's image lacks the held pixels"
        );
        let shown = three.use_canvas();
        assert_eq!(
            shown,
            three.upstream_image(),
            "the canvas gets upstream alone's image at once"
        );
        assert!(three.unpaid().is_empty());
        assert_eq!(three.read_backs_asked(), 1, "read back once");
        three.send(&server.uncompressed(&framed(
            3,
            vec![
                avc420(&[region(0, 0, 16, 16)], &unit(2)),
                copy(1, 1, rect(8, 8, 24, 24), &[(40, 40)]),
            ],
        )));
    });
}

// Task 3.8: a switch in the middle of a graphics frame, whose picture has
// not reached the store: it is converted on the CPU, the pixels the store
// has are read back, and both are painted at once; the image painted is
// what the frame shows once it ends, and the canvas then shows upstream
// alone's image.
#[test]
fn a_switch_to_the_canvas_in_an_unfinished_frame_paints_its_pictures() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let step = three.send(
            &server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 48, 48)], &unit(1))])),
        );
        assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
        let step = three.send(
            &server.uncompressed(&[start_frame(2), avc420(&[region(16, 16, 64, 64)], &unit(2))]),
        );
        assert_eq!(on_cpu(&step.gpu), 0, "on the GPU, not in the store yet");
        let shown = three.use_canvas();
        assert!(three.unpaid().is_empty());
        let step = three.send(&server.uncompressed(&[end_frame(2)]));
        assert_eq!(
            shown, step.direct.composited.image,
            "the switch painted what the frame shows once it ends"
        );
    });
}

// Task 3.8 re-review: what the tap paid back when it left the GPU (the
// session still on the native layer) is painted at a switch to the canvas
// only until a frame's end has put it into the session's image. After that
// end, newer pixels written there on the CPU stay: the canvas shows
// upstream alone's image, not the older pixels painted over them.
#[test]
fn a_switch_to_the_canvas_after_a_frames_end_paints_no_older_pixels() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(Fake::planes(W, H), render) else {
            return;
        };
        let step = three.send(
            &server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])),
        );
        assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
        three.leave_gpu();
        assert!(three.unpaid().is_empty(), "paid back");
        three.send(&server.uncompressed(&framed(2, Vec::new())));
        assert_eq!(
            three.session_image(),
            three.upstream_image(),
            "the frame's end put the pixels paid back into the image"
        );
        three.send(
            &server.uncompressed(&framed(3, vec![clearcodec(rect(0, 0, 32, 32), [7, 8, 9])])),
        );
        let shown = three.use_canvas();
        assert!(three.unpaid().is_empty());
        assert_eq!(
            shown,
            three.upstream_image(),
            "the newer pixels stay on the canvas"
        );
    });
}

// Task 3.8: pixels only the store has (a surface that held them was
// deleted) are reported at a switch to the canvas, for the session to ask
// the host for the picture again; so are held pixels when the renderer is
// gone (the layer failed), promptly and with the reason. Once the host drew
// them again, the canvas shows upstream alone's image.
#[test]
fn a_switch_to_the_canvas_reports_what_it_cannot_paint() {
    let Some((mut three, mut server)) = opened_on(
        Fake::planes(W, H),
        Render::Model,
        (2 * W, H),
        &[(1, W, H, (0, 0)), (2, W, H, (u32::from(W), 0))],
    ) else {
        return;
    };
    let step = three.send(&server.uncompressed(&framed(
        1,
        vec![avc420_to(
            2,
            full_rect(W, H),
            &[region(0, 0, 32, 32)],
            &unit(1),
        )],
    )));
    assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
    three.send(&server.uncompressed(&framed(
        2,
        vec![GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 2 })],
    )));
    assert!(three.unpaid().is_empty(), "the store shows them");
    let shown = three.use_canvas();
    let unpaid = three.unpaid();
    assert!(
        matches!(unpaid.as_slice(), [Unpaid::Output { rects }] if !rects.is_empty()),
        "{unpaid:?}"
    );
    assert_ne!(shown, three.upstream_image(), "the orphans are lost");
    three.send(&server.uncompressed(&framed(
        3,
        vec![
            create(2, W, H),
            map(2, u32::from(W), 0),
            uncompressed_to(2, full_rect(W, H), [1, 2, 3]),
        ],
    )));

    // The renderer gone: read-backs fail at once.
    let Some((mut three, mut server)) = opened(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let step = three
        .send(&server.uncompressed(&framed(1, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])));
    assert_eq!(on_cpu(&step.gpu), 0, "on the GPU");
    three.end_renderer();
    let shown = three.use_canvas();
    // Without a renderer the read-back fails at once, with `NoRenderer`: one
    // that waited for an answer would fail with `TimedOut`.
    let unpaid = three.unpaid();
    assert!(
        matches!(
            unpaid.as_slice(),
            [Unpaid::Surface {
                surface: SurfaceId(1),
                why: ReadBackFailure::NoRenderer,
                ..
            }]
        ),
        "{unpaid:?}"
    );
    assert_eq!(
        three.policy().observation().picture_path_reason.as_deref(),
        Some("left the GPU: the canvas shows the session")
    );
    assert_ne!(shown, three.upstream_image(), "the held pixels are lost");
    let step = three
        .send(&server.uncompressed(&framed(2, vec![avc420(&[region(0, 0, 32, 32)], &unit(1))])));
    assert_eq!(on_cpu(&step.gpu), 1, "drawn again on the CPU");
}

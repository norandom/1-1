//! AVC444 and AVC444v2 on the GPU through the tap (spec rdp-h264-zero-copy,
//! task 4.2): the three-way differential ([`ThreeWay`]) of upstream alone,
//! the tap on the CPU and the tap sending AVC444 updates to the session's
//! frame store, whose render side keeps a 4:4:4 picture per surface. After
//! every step the tap on the CPU is upstream alone, the GPU tap answers and
//! decodes as upstream alone, and its session shows upstream alone's image;
//! leaving the GPU then gives its surfaces upstream's pixels.
//!
//! The streams: both views, luma only and chroma only of both codecs, with
//! odd, empty, duplicate and edge rectangles; readers (surface copies, the
//! cache) of held pixels in later frames and in the same frame; other codecs
//! over and under them; surfaces created, deleted, re-created and reset;
//! the 4:4:4 picture handed from the CPU to the GPU and back mid-stream; a
//! hand-over whose read-back fails and the host's repaint after it; the
//! queue's bound; a refused push; the switch to the canvas; decoder surfaces
//! imported, drawn from their download, and one of each in an update.
//!
//! The render side is the CPU model, which applies AVC444 with upstream's
//! own `Yuv444Frame`; the streams marked so also run on the render thread's
//! real passes where a GPU can build them.

use ironrdp_egfx::pdu::{Codec1Type, GfxPdu};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::Unpaid;
use super::avc420_tests::{avc420, clearcodec, planar, region, solid_fill, uncompressed, unit};
use super::avc444_tests::{avc444, avc444_to, both, chroma, luma, with_avc444};
use super::gpu_streams::{
    copy, create, end_frame, map, on_every_render_side, paste, refresh, start_frame, store,
};
use super::tests::{confirm, framed, rect};
use crate::rdp::egfx::differential::three_way::{Render, SurfaceImports, ThreeStep, ThreeWay};
use crate::rdp::egfx::differential::{Call, Fake, Outcome, ServerStream};
use crate::rdp::egfx::held::SurfaceId;
use crate::rdp::egfx::tests::{H, W, create_surface_pdu, map_surface_pdu, reset_pdu};
use crate::rdp::h264::picture::ReadBackFailure;
use crate::renderer::picture::PicturePath;
use crate::renderer::shared_frame::MAX_QUEUED_PICTURES;

/// Both AVC444 codecs: the auxiliary view's layout differs.
pub(super) const CODECS: [Codec1Type; 2] = [Codec1Type::Avc444, Codec1Type::Avc444v2];

/// The channel open on the three sides of a host set to AVC444, AVC444
/// confirmed, surface 1 (`W` x `H`) mapped at the origin of a `W` x `H`
/// output; `None` for a render side this machine cannot run.
pub(super) fn opened(three: Option<ThreeWay>) -> Option<(ThreeWay, ServerStream)> {
    let mut three = three?;
    let mut server = ServerStream::new();
    three.start();
    three.send(&server.uncompressed(&[confirm(&with_avc444())]));
    three.send(&server.uncompressed(&[
        reset_pdu(W, H),
        create_surface_pdu(W, H),
        map_surface_pdu(),
    ]));
    Some((three, server))
}

/// [`opened`] with the fake's planes.
pub(super) fn opened_planes(fake: Fake, render: Render) -> Option<(ThreeWay, ServerStream)> {
    opened(ThreeWay::avc444(fake, render))
}

/// [`opened_planes`] on an output twice as wide, surface 1 at its origin,
/// after a first frame that presents the whole output, which gives the
/// store the output's size.
fn opened_wide(render: Render) -> Option<(ThreeWay, ServerStream)> {
    let (mut three, mut server) = opened_planes(Fake::planes(W, H), render)?;
    three.send(&server.uncompressed(&[reset_pdu(2 * W, H), create(1, W, H), map(1, 0, 0)]));
    three.send(&server.uncompressed(&framed(
        900,
        vec![uncompressed(rect(0, 0, 1, 1), [9, 9, 9])],
    )));
    Some((three, server))
}

/// The AVC444 updates the GPU tap converted on the CPU in a step: the
/// rectangles its upstream client reported as AVC444 or AVC444v2.
pub(super) fn on_cpu(outcome: &Outcome) -> usize {
    outcome
        .calls
        .iter()
        .filter(|call| {
            matches!(
                call,
                Call::BitmapUpdated {
                    codec: Codec1Type::Avc444 | Codec1Type::Avc444v2,
                    ..
                }
            )
        })
        .count()
}

/// Every AVC444 update of the step went to the GPU, and upstream alone
/// painted some.
#[track_caller]
pub(super) fn on_gpu(step: &ThreeStep, what: &str) {
    assert_eq!(on_cpu(&step.gpu), 0, "{what}: on the GPU");
    assert!(on_cpu(&step.direct) > 0, "{what}: upstream alone painted");
}

/// An update of `codec` to surface 1 with both views.
pub(super) fn both_views(
    codec: Codec1Type,
    main: &[ExclusiveRectangle],
    main_unit: u8,
    auxiliary: &[ExclusiveRectangle],
    auxiliary_unit: u8,
) -> GfxPdu {
    avc444(
        codec,
        both(main, &unit(main_unit), auxiliary, &unit(auxiliary_unit)),
    )
}

/// An update of `codec` to surface 1 with the main view alone.
pub(super) fn luma_only(codec: Codec1Type, rects: &[ExclusiveRectangle], n: u8) -> GfxPdu {
    avc444(codec, luma(rects, &unit(n)))
}

/// An update of `codec` to surface 1 with the auxiliary view alone.
pub(super) fn chroma_only(codec: Codec1Type, rects: &[ExclusiveRectangle], n: u8) -> GfxPdu {
    avc444(codec, chroma(rects, &unit(n)))
}

/// The whole of surface 1.
pub(super) fn whole() -> [ExclusiveRectangle; 1] {
    [rect(0, 0, W, H)]
}

/// An update whose views have more rectangles than the GPU takes
/// (`gpu::MAX_PICTURE_RECTS`), the same 64 again and again: it takes the
/// CPU mode.
pub(super) fn too_many_rects(codec: Codec1Type, n: u8) -> GfxPdu {
    let count = u16::try_from(super::gpu::MAX_PICTURE_RECTS + 1).expect("small");
    let rects: Vec<ExclusiveRectangle> = (0..count)
        .map(|i| {
            let (x, y) = ((i % 8) * 8, (i / 8 % 8) * 8);
            rect(x, y, x + 5, y + 3)
        })
        .collect();
    both_views(codec, &rects, n, &rects, n + 1)
}

// Both views, luma only and chroma only, of both codecs, over the whole
// surface and in parts: odd, empty and duplicate rectangles, ones past the
// surface's edge, overlapping ones of the two views. Every update goes to the
// GPU, nothing is read back, the details say conversion on the GPU, and the
// session shows upstream alone's image after every frame. Leaving the GPU
// takes the 4:4:4 picture back to the CPU, which gives the surface
// upstream's pixels and paints the next updates as upstream does.
#[test]
fn avc444_alone_goes_to_the_gpu_and_shows_what_upstream_alone_shows() {
    on_every_render_side(|render| {
        for codec in CODECS {
            let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), render) else {
                return;
            };
            let frames = [
                vec![both_views(codec, &whole(), 1, &whole(), 2)],
                vec![luma_only(
                    codec,
                    &[rect(3, 5, 37, 22), rect(40, 41, 61, 63)],
                    3,
                )],
                vec![chroma_only(
                    codec,
                    &[rect(1, 1, 30, 30), rect(9, 9, 9, 20)],
                    4,
                )],
                vec![both_views(
                    codec,
                    &[rect(0, 0, 17, 9), rect(0, 0, 17, 9), rect(50, 50, 80, 90)],
                    5,
                    &[rect(5, 3, 21, 33), rect(33, 7, 34, 8)],
                    6,
                )],
                vec![
                    luma_only(codec, &[rect(10, 10, 20, 20)], 7),
                    chroma_only(codec, &[rect(15, 15, 25, 25)], 8),
                ],
                vec![luma_only(codec, &[], 9)],
            ];
            for (n, commands) in frames.into_iter().enumerate() {
                let step = three.send(&server.uncompressed(&framed(n as u32 + 1, commands)));
                if n < 5 {
                    on_gpu(&step, &format!("{codec:?}, frame {n}"));
                }
            }
            assert_eq!(three.avc444_held(1), (true, false), "the GPU holds it");
            assert_eq!(three.policy().h264_counts().read_backs(), 0);
            let observation = three.policy().observation();
            assert_eq!(observation.picture_path, Some(PicturePath::GpuConversion));
            assert_eq!(
                observation.picture_path_reason.as_deref(),
                Some("chosen with ONE_ONE_H264_PICTURE")
            );
            assert_eq!(
                observation.codecs,
                [match codec {
                    Codec1Type::Avc444 => "avc444",
                    _ => "avc444v2",
                }]
            );
            three.leave_gpu();
            assert_eq!(three.avc444_held(1), (false, true), "back on the CPU");
            three.assert_surfaces_equal(&server.uncompressed(&refresh(9)));
            assert!(three.unpaid().is_empty());
            // The CPU mode goes on from the picture it took back.
            let step = three.send(&server.uncompressed(&framed(
                10,
                vec![
                    luma_only(codec, &[rect(4, 4, 44, 30)], 10),
                    chroma_only(codec, &[rect(20, 20, 64, 64)], 11),
                ],
            )));
            assert!(on_cpu(&step.gpu) > 0, "on the CPU");
        }
    });
}

// Readers of AVC444 pixels: a copy within the surface from a held area, a
// cache store and paste; in a later frame (read back from the store) and in
// the same frame as the update (its 4:4:4 picture replayed on the CPU from
// the store's, read back); other codecs over and under the AVC444 pixels and
// an AVC420 update on the same surface.
#[test]
fn readers_and_other_codecs_meet_avc444_pixels_as_upstream_has_them() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), render) else {
            return;
        };
        let codec = Codec1Type::Avc444v2;
        let step = three.send(&server.uncompressed(&framed(
            1,
            vec![
                clearcodec(rect(0, 0, 32, 32), [200, 10, 10]),
                both_views(codec, &[rect(8, 8, 48, 48)], 1, &[rect(8, 8, 48, 48)], 2),
                planar(rect(40, 40, 56, 56), [10, 200, 10]),
                uncompressed(rect(44, 8, 60, 20), [1, 2, 3]),
                solid_fill(vec![rect(20, 20, 24, 24)]),
            ],
        )));
        on_gpu(&step, "under and over");
        // A later frame reads what the store holds.
        three.send(&server.uncompressed(&framed(
            2,
            vec![
                copy(1, 1, rect(8, 8, 24, 24), &[(40, 0)]),
                store(1, 3, rect(10, 30, 30, 40)),
                paste(3, 1, &[(0, 50)]),
            ],
        )));
        assert!(three.read_backs_asked() > 0, "read back");
        // The same frame reads what it painted: replayed on the CPU.
        let step = three.send(&server.uncompressed(&framed(
            3,
            vec![
                luma_only(codec, &[rect(0, 0, 40, 40)], 3),
                copy(1, 1, rect(4, 4, 36, 20), &[(20, 40)]),
                chroma_only(codec, &[rect(16, 16, 64, 64)], 4),
                store(1, 5, rect(30, 30, 50, 50)),
                paste(5, 1, &[(2, 2)]),
            ],
        )));
        on_gpu(&step, "readers in the same frame");
        // AVC420 on the same surface between AVC444 updates.
        let step = three.send(&server.uncompressed(&framed(
            4,
            vec![
                avc420(&[region(0, 0, 32, 32)], &unit(5)),
                luma_only(codec, &[rect(16, 16, 48, 48)], 6),
                avc420(&[region(24, 24, 40, 40)], &unit(7)),
            ],
        )));
        on_gpu(&step, "with AVC420");
        three.send(
            &server.uncompressed(&framed(5, vec![copy(1, 1, rect(0, 0, 64, 64), &[(0, 0)])])),
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(6)));
    });
}

// Surfaces created, deleted and created again, a second surface, a graphics
// reset and a protocol reset between AVC444 updates: the 4:4:4 pictures end
// where upstream's end, on the GPU too, and start black again.
#[test]
fn surfaces_that_come_and_go_start_their_picture_anew_on_the_gpu() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened_wide(render) else {
            return;
        };
        let codec = Codec1Type::Avc444;
        on_gpu(
            &three.send(&server.uncompressed(&framed(
                1,
                vec![both_views(codec, &whole(), 1, &whole(), 2)],
            ))),
            "first",
        );
        let step = three.send(&server.uncompressed(&framed(
            2,
            vec![
                GfxPdu::DeleteSurface(ironrdp_egfx::pdu::DeleteSurfacePdu { surface_id: 1 }),
                create_surface_pdu(W, H),
                map_surface_pdu(),
                luma_only(codec, &[rect(16, 16, 64, 64)], 3),
            ],
        )));
        on_gpu(&step, "re-created: luma over a black picture");
        // A second surface, created and mapped over held pixels of the first
        // in one message, which pays them back; overlapping, both take the
        // CPU mode.
        let step = three.send(&server.uncompressed(&framed(
            3,
            vec![
                create(2, 24, 18),
                map(2, 30, 40),
                avc444_to(2, codec, chroma(&[rect(0, 0, 24, 18)], &unit(4))),
                avc444_to(
                    2,
                    codec,
                    both(&[rect(3, 3, 20, 15)], &unit(5), &[], &unit(6)),
                ),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 2, "overlapping: the CPU mode");
        assert_eq!(three.avc444_held(2), (false, true));
        // Moved off the first, it goes to the GPU from the CPU's picture;
        // then deleted in the frame of its update: never shown, picture gone.
        let step = three.send(&server.uncompressed(&framed(
            4,
            vec![
                map(2, 70, 0),
                avc444_to(2, codec, luma(&[rect(2, 2, 22, 16)], &unit(7))),
            ],
        )));
        assert_eq!(on_cpu(&step.gpu), 0, "off the first surface: the GPU");
        assert_eq!(three.avc444_held(2), (true, false));
        three.send(&server.uncompressed(&framed(
            5,
            vec![
                avc444_to(2, codec, luma(&[rect(0, 0, 24, 18)], &unit(8))),
                GfxPdu::DeleteSurface(ironrdp_egfx::pdu::DeleteSurfacePdu { surface_id: 2 }),
            ],
        )));
        assert_eq!(
            three.avc444_held(2),
            (false, false),
            "gone with its surface"
        );
        // A reset to the same output size: the store keeps its size, so the
        // first frame after it can take the GPU.
        let mut reset = vec![
            reset_pdu(2 * W, H),
            create_surface_pdu(W, H),
            map_surface_pdu(),
        ];
        reset.extend(framed(5, vec![luma_only(codec, &[rect(8, 8, 24, 24)], 8)]));
        on_gpu(&three.send(&server.uncompressed(&reset)), "after a reset");
        for pipeline in three.pipelines() {
            assert!(pipeline.request_protocol_reset().is_some());
        }
        three.send(&server.uncompressed(&framed(6, vec![luma_only(codec, &whole(), 9)])));
        three.send(&server.uncompressed(&[confirm(&with_avc444())]));
        three.send(&server.uncompressed(&[
            reset_pdu(2 * W, H),
            create_surface_pdu(W, H),
            map_surface_pdu(),
        ]));
        on_gpu(
            &three.send(&server.uncompressed(&framed(7, vec![chroma_only(codec, &whole(), 10)]))),
            "after a protocol reset",
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(8)));
    });
}

// The 4:4:4 picture goes from the CPU to the GPU and back mid-stream: a
// surface not on the output takes the CPU mode, and once mapped its picture
// is restored on the GPU; an update the GPU declines (too many rectangles)
// takes the picture back (read back, the GPU's updates of the frame
// replayed); the next one restores it again. In the same frame and across
// frames, for both codecs.
#[test]
fn the_four_four_four_picture_is_handed_over_both_ways_mid_stream() {
    on_every_render_side(|render| {
        for codec in CODECS {
            let Some((mut three, mut server)) = opened_wide(render) else {
                return;
            };
            // Surface 2, not mapped yet: the CPU mode.
            let step = three.send(&server.uncompressed(&framed(
                1,
                vec![
                    create(2, 40, 30),
                    avc444_to(
                        2,
                        codec,
                        both(
                            &[rect(0, 0, 40, 30)],
                            &unit(1),
                            &[rect(0, 0, 40, 30)],
                            &unit(2),
                        ),
                    ),
                    both_views(codec, &whole(), 30, &whole(), 31),
                ],
            )));
            assert_eq!(on_cpu(&step.gpu), 1, "{codec:?}: unmapped on the CPU");
            assert_eq!(three.avc444_held(2), (false, true));
            assert_eq!(three.avc444_held(1), (true, false));
            // Mapped beside surface 1: the GPU takes over, from the CPU's
            // picture.
            let step = three.send(&server.uncompressed(&framed(
                2,
                vec![
                    map(2, 70, 12),
                    avc444_to(2, codec, luma(&[rect(5, 5, 35, 25)], &unit(3))),
                ],
            )));
            assert_eq!(on_cpu(&step.gpu), 0, "{codec:?}: restored on the GPU");
            assert_eq!(three.avc444_held(2), (true, false));
            // Declined: back to the CPU; the read-back counts.
            let before = three.read_backs_asked();
            let step = three.send(&server.uncompressed(&framed(3, vec![too_many_rects(codec, 4)])));
            assert!(on_cpu(&step.gpu) > 0, "{codec:?}: declined");
            assert_eq!(three.avc444_held(1), (false, true), "surface 1 came back");
            assert!(three.read_backs_asked() > before, "read back");
            // On the GPU again, then declined in the same frame: the GPU's
            // update of the frame is replayed on the CPU.
            let step = three.send(&server.uncompressed(&framed(
                4,
                vec![
                    chroma_only(codec, &[rect(0, 0, 50, 50)], 6),
                    too_many_rects(codec, 7),
                    luma_only(codec, &[rect(30, 30, 64, 64)], 9),
                ],
            )));
            assert_eq!(
                three.avc444_held(1),
                (true, false),
                "{codec:?}: on the GPU again"
            );
            assert!(on_cpu(&step.gpu) > 0);
            on_gpu(
                &three.send(&server.uncompressed(&framed(
                    5,
                    vec![both_views(
                        codec,
                        &[rect(1, 1, 63, 63)],
                        10,
                        &[rect(2, 2, 62, 62)],
                        11,
                    )],
                ))),
                "after the hand-overs",
            );
            three.leave_gpu();
            three.assert_surfaces_equal(
                &server.uncompressed(&framed(6, vec![map(1, 0, 0), map(2, 70, 12)])),
            );
        }
    });
}

// More AVC444 pictures in one message than the store's queue takes: the
// first ones go to the GPU, the one past the bound takes the CPU mode and
// the 4:4:4 picture comes back without a read-back (the updates not in the
// store yet start it), and the next message goes to the GPU again.
#[test]
fn past_the_queues_bound_the_picture_comes_back_from_what_is_not_pushed() {
    let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let codec = Codec1Type::Avc444;
    let updates = MAX_QUEUED_PICTURES / 2 + 1;
    let mut pdus = Vec::new();
    for n in 0..updates {
        let n = u8::try_from(n).expect("a few");
        let side = u16::from(n);
        pdus.extend(framed(
            u32::from(n) + 1,
            vec![both_views(
                codec,
                &[rect(side, side, 40 + side, 40)],
                2 * n + 1,
                &whole(),
                2 * n + 2,
            )],
        ));
    }
    let step = three.send(&server.uncompressed(&pdus));
    assert_eq!(
        on_cpu(&step.gpu),
        2,
        "the update past the bound on the CPU, painting its two rectangles"
    );
    assert_eq!(
        three.read_backs_asked(),
        0,
        "replayed from what was not pushed"
    );
    assert_eq!(three.avc444_held(1), (false, true));
    on_gpu(
        &three.send(&server.uncompressed(&framed(40, vec![luma_only(codec, &whole(), 60)]))),
        "the next message",
    );
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&refresh(41)));
}

// A hand-over whose read-back fails (nothing renders any more): the
// surface is reported for the host to draw again, the connection leaves the
// GPU with the reason, and the CPU mode starts the surface's 4:4:4 picture
// anew. Whether a stale chroma survives the host's repaint: a chroma-only
// update over an area the main view has not rewritten since the loss lands
// on the new picture's subsampled chroma, where upstream alone has the old
// one, so the pictures differ; the main view (luma only or both views)
// writes every chroma sample of its blocks (upstream's `apply_main_view`
// takes the view's 4:2:0 chroma for each 2x2 block it touches), so after a
// repaint that carries the main view over an area nothing stale is left
// there, and the three sides are equal again.
#[test]
fn a_hand_over_that_cannot_read_back_is_repainted_by_the_host() {
    let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let codec = Codec1Type::Avc444v2;
    on_gpu(
        &three.send(&server.uncompressed(&framed(
            1,
            vec![both_views(codec, &whole(), 1, &whole(), 2)],
        ))),
        "first",
    );
    three.end_renderer();
    three.send_after_loss(&server.uncompressed(&framed(2, vec![too_many_rects(codec, 3)])));
    let unpaid = three.unpaid();
    assert!(
        unpaid.iter().any(|unpaid| matches!(
            unpaid,
            Unpaid::Surface { surface: SurfaceId(1), why: ReadBackFailure::NoRenderer, rects }
                if rects.len() == 1
        )),
        "{unpaid:?}"
    );
    let reason = three.policy().observation().picture_path_reason;
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("left the GPU: a read-back failed")),
        "{reason:?}"
    );
    assert_eq!(
        three.avc444_held(1),
        (false, true),
        "the CPU holds it, started anew"
    );
    let step = three
        .send_after_loss(&server.uncompressed(&framed(3, vec![chroma_only(codec, &whole(), 5)])));
    assert_ne!(
        step.gpu.composited.image, step.direct.composited.image,
        "the chroma refinement lands on the new picture's subsampled chroma"
    );
    let step = three
        .send_after_loss(&server.uncompressed(&framed(4, vec![luma_only(codec, &whole(), 6)])));
    assert_eq!(
        step.gpu.composited.image, step.direct.composited.image,
        "the main view rewrites every sample: nothing stale survives it"
    );
    let step = three.send_after_loss(&server.uncompressed(&framed(
        5,
        vec![both_views(codec, &whole(), 7, &whole(), 8)],
    )));
    assert_eq!(
        step.gpu.composited.image, step.direct.composited.image,
        "a repaint of both views rewrites the picture"
    );
}

// A push the store refuses (a broken contract) while AVC444 updates of a
// frame still in progress build on the refused ones: the tap leaves the GPU,
// the refused updates reach the store after all, before those that build on
// them, and nothing breaks; the surfaces are upstream's. Once with the
// refused push holding an update that keeps the picture, once with the one
// that makes it (without it the render side would meet an update keeping a
// picture it never got, and end the layer).
#[test]
fn a_refused_push_keeps_the_gpus_four_four_four_pictures_whole() {
    for makes_the_picture in [false, true] {
        let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), Render::Model) else {
            return;
        };
        let codec = Codec1Type::Avc444;
        let first = framed(1, vec![both_views(codec, &whole(), 1, &whole(), 2)]);
        let mut pdus = if makes_the_picture {
            three.refuse_next_push();
            first
        } else {
            three.send(&server.uncompressed(&first));
            three.refuse_next_push();
            Vec::new()
        };
        pdus.extend(framed(2, vec![luma_only(codec, &[rect(0, 0, 32, 32)], 3)]));
        pdus.push(start_frame(3));
        pdus.push(chroma_only(codec, &[rect(16, 16, 48, 48)], 4));
        three.send_after_loss(&server.uncompressed(&pdus));
        assert_eq!(three.refusals, 1, "{makes_the_picture}");
        // After leaving, an update of the same frame on the CPU over what
        // the refused updates paint.
        three.send_after_loss(&server.uncompressed(&[chroma_only(
            codec,
            &[rect(0, 0, 24, 24)],
            5,
        )]));
        // The frame's end brings what was paid back and written to the
        // store, and the refused updates, which reach it after all, show
        // nothing older over it: the session shows upstream alone's image
        // (task 4.2 fix round; this step compares what is shown).
        three.send(&server.uncompressed(&[end_frame(3)]));
        assert!(three.unpaid().is_empty(), "every pixel was paid back");
        three.assert_surfaces_equal(&server.uncompressed(&refresh(4)));
    }
}

// The switch to the canvas with AVC444 pixels held: after a finished frame
// the canvas gets upstream alone's image at once; in a frame still in
// progress, what that frame shows once it ends (its update, not in the store
// yet, replayed on the CPU). The CPU mode goes on from the picture taken
// back.
#[test]
fn a_switch_to_the_canvas_paints_avc444_pixels_at_once() {
    on_every_render_side(|render| {
        for unfinished in [false, true] {
            let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), render) else {
                return;
            };
            let codec = Codec1Type::Avc444v2;
            on_gpu(
                &three.send(&server.uncompressed(&framed(
                    1,
                    vec![
                        clearcodec(rect(0, 0, W, H), [40, 50, 60]),
                        both_views(codec, &[rect(4, 4, 50, 40)], 1, &whole(), 2),
                    ],
                ))),
                "first",
            );
            if unfinished {
                three.send(
                    &server.uncompressed(&[
                        start_frame(2),
                        luma_only(codec, &[rect(8, 8, 40, 40)], 3),
                    ]),
                );
            }
            let shown = three.use_canvas();
            assert!(three.unpaid().is_empty());
            if unfinished {
                let step = three.send(&server.uncompressed(&[end_frame(2)]));
                assert_eq!(
                    shown, step.direct.composited.image,
                    "the switch painted what the frame shows once it ends"
                );
            } else {
                assert_eq!(
                    shown,
                    three.upstream_image(),
                    "the canvas gets upstream alone's image at once"
                );
            }
            let step = three.send(&server.uncompressed(&framed(
                3,
                vec![chroma_only(codec, &[rect(0, 0, 20, 20)], 4)],
            )));
            assert!(on_cpu(&step.gpu) > 0, "the CPU mode on the canvas");
        }
    });
}

// Decoder surfaces (a hardware decoder's pictures): imported (no copy, the
// details say so), drawn from their downloads when the import fails (the
// decoder is then asked for planes, conversion on the GPU), and one view a
// surface and the other planes when the decoder's pool runs dry.
#[test]
fn decoder_surfaces_go_without_a_copy_until_an_import_fails() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(ThreeWay::avc444_with_surfaces(
            Fake::planes(W, H),
            render,
            SurfaceImports::Working,
        )) else {
            return;
        };
        let codec = Codec1Type::Avc444v2;
        for n in 0..3 {
            let step = three.send(&server.uncompressed(&framed(
                n + 1,
                vec![both_views(
                    codec,
                    &[rect(0, 0, 40 + n as u16, 50)],
                    2 * n as u8 + 1,
                    &whole(),
                    2 * n as u8 + 2,
                )],
            )));
            on_gpu(&step, "imported");
        }
        assert_eq!(
            three.policy().observation().picture_path,
            Some(PicturePath::NoCopy)
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(9)));
    });
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(ThreeWay::avc444_with_surfaces(
            Fake::planes(W, H),
            render,
            SurfaceImports::AsThePlatform,
        )) else {
            return;
        };
        let codec = Codec1Type::Avc444;
        for n in 0..3 {
            let step = three.send(&server.uncompressed(&framed(
                n + 1,
                vec![both_views(
                    codec,
                    &whole(),
                    2 * n as u8 + 1,
                    &[rect(4, 4, 60, 60)],
                    2 * n as u8 + 2,
                )],
            )));
            on_gpu(&step, "downloaded");
        }
        let observation = three.policy().observation();
        assert_eq!(observation.picture_path, Some(PicturePath::GpuConversion));
        assert!(
            observation
                .picture_path_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("the layer could not import")),
            "{observation:?}"
        );
        assert_eq!(
            three.handed_over().last(),
            Some(&crate::rdp::h264::picture::PictureOutput::Planes),
            "planes from then on, for both views"
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(9)));
    });
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(ThreeWay::avc444_with_a_dry_pool(
            Fake::planes(W, H),
            render,
            SurfaceImports::Working,
        )) else {
            return;
        };
        let codec = Codec1Type::Avc444;
        for n in 0..3 {
            let step = three.send(&server.uncompressed(&framed(
                n + 1,
                vec![both_views(
                    codec,
                    &whole(),
                    2 * n as u8 + 1,
                    &whole(),
                    2 * n as u8 + 2,
                )],
            )));
            on_gpu(&step, "one of each");
        }
        assert_eq!(
            three.policy().observation().picture_path,
            Some(PicturePath::NoCopy),
            "the path chosen stays"
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(9)));
    });
}

// The GPU's 4:4:4 pictures within their budget (`gpu::MAX_AVC444_BYTES`,
// made small here): a surface whose picture would pass it makes the
// connection leave the GPU, with the reason in the details, not an error;
// its update takes the CPU mode, the GPU's pictures come back to the CPU,
// and the surfaces are upstream's.
#[test]
fn past_the_budget_the_connection_leaves_the_gpu_with_the_reason() {
    let Some((mut three, mut server)) = opened_wide(Render::Model) else {
        return;
    };
    // Surface 1, 64 x 64: 16 KiB of texels, charged as a texture's least,
    // 64 KiB (task 4.2 fix round); surface 2, 24 x 18 padded to 32 x 32:
    // 4 KiB of texels, charged 64 KiB too, more than the budget allows.
    three.set_avc444_budget(super::gpu::MIN_AVC444_CHARGE + 2 * 1024);
    let codec = Codec1Type::Avc444;
    on_gpu(
        &three.send(&server.uncompressed(&framed(
            1,
            vec![both_views(codec, &whole(), 1, &whole(), 2)],
        ))),
        "within the budget",
    );
    let step = three.send(&server.uncompressed(&framed(
        2,
        vec![
            create(2, 24, 18),
            map(2, 80, 8),
            avc444_to(
                2,
                codec,
                both(
                    &[rect(0, 0, 24, 18)],
                    &unit(3),
                    &[rect(0, 0, 24, 18)],
                    &unit(4),
                ),
            ),
        ],
    )));
    assert!(on_cpu(&step.gpu) > 0, "past the budget: the CPU mode");
    let observation = three.policy().observation();
    assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
    assert_eq!(
        observation.picture_path_reason.as_deref(),
        Some("left the GPU: the AVC444 surfaces' pictures exceed their GPU memory budget")
    );
    assert_eq!(three.avc444_held(1), (false, true), "taken back");
    assert!(three.unpaid().is_empty());
    three
        .assert_surfaces_equal(&server.uncompressed(&framed(3, vec![map(1, 0, 0), map(2, 80, 8)])));
}

//! Unit tests of the tap's GPU mode (task 3.7): the rectangles of a picture
//! operation, the translation of read-back rectangles, the hand-over of
//! completed frames, the room in the store's queue, what a forwarded command
//! needs, and leaving the GPU once.

use std::sync::Arc;

use ironrdp_egfx::pdu::{
    CreateSurfacePdu, DeleteSurfacePdu, EndFramePdu, MapSurfaceToOutputPdu, ResetGraphicsPdu,
    SurfaceToSurfacePdu,
};

use super::*;
use crate::rdp::codec_policy::CodecPolicy;
use crate::rdp::h264::picture::PictureReason;
use crate::renderer::session_picture::testing::{i420, output_rect, surface_rect as srect};
use crate::renderer::shared_frame::MAX_QUEUED_PICTURES;
use crate::store::connections::GraphicsChoice;

fn wire(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

fn piece(destination: ExclusiveRectangle, source: Source) -> Piece {
    Piece {
        destination,
        source,
    }
}

// A picture operation draws exactly what upstream paints: region
// rectangles as clipped, or a whole update from the surface's corner,
// clipped to the surface. A picture placed off the corner is no operation.
#[test]
fn operation_rects_are_what_upstream_paints_from_the_surfaces_corner() {
    let regions = [
        piece(wire(0, 0, 16, 16), Source::SameAsDestination),
        piece(wire(60, 40, 64, 48), Source::SameAsDestination),
    ];
    assert_eq!(
        operation_rects(&regions, (64, 48)),
        Some(vec![srect(0, 0, 16, 16), srect(60, 40, 64, 48)])
    );
    let whole = [piece(
        wire(0, 0, 80, 60),
        Source::PictureOrigin { first_row: 0 },
    )];
    assert_eq!(
        operation_rects(&whole, (64, 48)),
        Some(vec![srect(0, 0, 64, 48)]),
        "clipped to the surface"
    );
    let off = [piece(
        wire(8, 4, 40, 36),
        Source::PictureOrigin { first_row: 0 },
    )];
    assert_eq!(operation_rects(&off, (64, 48)), None);
    let band = [piece(
        wire(0, 0, 8, 8),
        Source::PictureOrigin { first_row: 3 },
    )];
    assert_eq!(operation_rects(&band, (64, 48)), None);
    let outside = [piece(
        wire(70, 0, 80, 8),
        Source::PictureOrigin { first_row: 0 },
    )];
    assert_eq!(operation_rects(&outside, (64, 48)), None, "off the corner");
    let empty = [piece(
        wire(0, 0, 0, 0),
        Source::PictureOrigin { first_row: 0 },
    )];
    assert_eq!(operation_rects(&empty, (64, 48)), Some(Vec::new()));
}

// A read-back answers in output coordinates; the pixels go back to the
// surface at its origin.
#[test]
fn read_back_rectangles_go_back_to_the_surface() {
    let origin = OutputPoint { x: 100, y: 200 };
    assert_eq!(
        surface_rect(output_rect(110, 210, 120, 220), origin),
        Some(srect(10, 10, 20, 20))
    );
    assert_eq!(
        surface_rect(output_rect(100, 200, 100, 201), origin),
        Some(srect(0, 0, 0, 1))
    );
    assert_eq!(surface_rect(output_rect(99, 210, 120, 220), origin), None);
    assert_eq!(
        surface_rect(output_rect(100, 200, 100 + 70_000, 201), origin),
        None
    );
    assert_eq!(wire_rect(srect(1, 2, 3, 4)), wire(1, 2, 3, 4));
    assert_eq!(
        intersection(output_rect(0, 0, 10, 10), output_rect(5, 5, 20, 20)),
        Some(output_rect(5, 5, 10, 10))
    );
    assert_eq!(
        intersection(output_rect(0, 0, 10, 10), output_rect(10, 0, 20, 20)),
        None
    );
}

/// A GPU mode for a store of `W` x `H` on an output of the same size, with
/// surface 1 of that size mapped at the origin.
const W: u16 = 64;
const H: u16 = 48;

fn policy() -> Arc<CodecErrorPolicy> {
    Arc::new(
        CodecErrorPolicy::for_codecs(CodecPolicy::new(GraphicsChoice::Avc420)).with_picture(Some(
            PictureChoice {
                path: PicturePath::GpuConversion,
                reason: PictureReason::Requested,
            },
        )),
    )
}

fn mode(store: &Arc<SharedFrame>) -> GpuMode {
    let mut gpu = GpuMode::new(
        PictureSink::new(Arc::downgrade(store), policy()),
        PictureOutput::Planes,
    );
    gpu.output_reset(u32::from(W), u32::from(H));
    for pdu in [
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 1,
            width: W,
            height: H,
            pixel_format: PixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 1,
            output_origin_x: 0,
            output_origin_y: 0,
        }),
    ] {
        gpu.after_forward(&pdu);
    }
    gpu
}

fn picture(seed: u32) -> Picture {
    Picture::Planes(i420(u32::from(W), u32::from(H), seed))
}

fn region_pieces(rects: &[ExclusiveRectangle]) -> Vec<Piece> {
    rects
        .iter()
        .map(|rect| piece(rect.clone(), Source::SameAsDestination))
        .collect()
}

fn end_frame() -> GfxPdu {
    GfxPdu::EndFrame(EndFramePdu { frame_id: 1 })
}

fn held_rects(held: &OutputRegion) -> Vec<OutputRect> {
    let mut rects: Vec<_> = held.rects().collect();
    rects.sort_by_key(|rect| (rect.top(), rect.left()));
    rects
}

// Pictures reach the session at their frame's end, with the held region as
// of that end; a frame's pictures of a surface deleted before its end never
// do; a reset hands over an empty held region and drops what waited.
#[test]
fn completed_frames_are_handed_over_with_their_held_region() {
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let mut gpu = mode(&store);
    let first = region_pieces(&[wire(0, 0, 16, 16)]);
    assert!(matches!(
        gpu.offer(1, (W, H), &first, picture(1)),
        Offer::Taken
    ));
    assert!(gpu.take_pictures().is_none(), "the frame has not ended");
    gpu.after_forward(&end_frame());
    let taken = gpu.take_pictures().expect("a completed frame");
    assert_eq!(taken.ops.len(), 1);
    assert_eq!(
        crate::renderer::session_picture::testing::avc420(&taken.ops[0]).rects,
        [srect(0, 0, 16, 16)]
    );
    assert_eq!(held_rects(&taken.held), [output_rect(0, 0, 16, 16)]);
    assert!(gpu.take_pictures().is_none(), "taken once");

    // Two frames before the next take: their pictures in order, the held
    // region of the second end.
    let second = region_pieces(&[wire(32, 0, 48, 16)]);
    assert!(matches!(
        gpu.offer(1, (W, H), &second, picture(2)),
        Offer::Taken
    ));
    gpu.after_forward(&end_frame());
    let writer = GfxPdu::SolidFill(ironrdp_egfx::pdu::SolidFillPdu {
        surface_id: 1,
        fill_pixel: ironrdp_egfx::pdu::Color {
            b: 0,
            g: 0,
            r: 0,
            xa: 255,
        },
        rectangles: vec![wire(0, 0, 8, 16)],
    });
    gpu.after_forward(&writer);
    gpu.after_forward(&end_frame());
    let taken = gpu.take_pictures().expect("two completed frames");
    assert_eq!(taken.ops.len(), 1);
    assert_eq!(
        held_rects(&taken.held),
        [output_rect(8, 0, 16, 16), output_rect(32, 0, 48, 16)]
    );

    // A picture of a surface deleted before its frame ends.
    let third = region_pieces(&[wire(0, 32, 16, 48)]);
    assert!(matches!(
        gpu.offer(1, (W, H), &third, picture(3)),
        Offer::Taken
    ));
    gpu.after_forward(&GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 }));
    gpu.after_forward(&end_frame());
    let taken = gpu.take_pictures().expect("the frame ended");
    assert!(
        taken.ops.is_empty(),
        "never shown, as upstream never shows it"
    );
    // The deleted surface's committed pixels stay in the output.
    assert_eq!(
        held_rects(&taken.held),
        [output_rect(8, 0, 16, 16), output_rect(32, 0, 48, 16)]
    );
    assert!(!gpu.orphans().is_empty());

    gpu.after_forward(&GfxPdu::ResetGraphics(ResetGraphicsPdu {
        width: u32::from(W),
        height: u32::from(H),
        monitors: Vec::new(),
    }));
    let taken = gpu.take_pictures().expect("a reset");
    // No picture; the end of every 4:4:4 picture of AVC444 (task 4.2),
    // which a reset drops, those of a connection before this one too.
    assert!(
        matches!(
            taken.ops.as_slice(),
            [PictureOp::Avc444Dropped(
                crate::renderer::picture::Avc444Release::Every
            )]
        ),
        "{:?}",
        taken.ops
    );
    assert!(taken.held.is_empty());
    assert!(gpu.orphans().is_empty());
}

// A frame takes the GPU only while the store's queue has room for every
// picture the frame will push; the rest take the CPU mode.
#[test]
fn the_queue_bound_counts_every_picture_of_the_frame() {
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let mut gpu = mode(&store);
    let pieces = region_pieces(&[wire(0, 0, 8, 8)]);
    for n in 0..MAX_QUEUED_PICTURES {
        assert!(
            matches!(
                gpu.offer(1, (W, H), &pieces, picture(n as u32)),
                Offer::Taken
            ),
            "picture {n}"
        );
    }
    assert!(matches!(
        gpu.offer(1, (W, H), &pieces, picture(99)),
        Offer::Declined(_, CpuBecause::NoRoom)
    ));
    // Pushed and not taken by the render side: still no room.
    gpu.after_forward(&end_frame());
    let taken = gpu.take_pictures().expect("the frame");
    let mut guard = store.begin_write();
    guard
        .push_pictures(taken.ops, taken.held)
        .expect("room asked for");
    drop(guard);
    assert!(matches!(
        gpu.offer(1, (W, H), &pieces, picture(100)),
        Offer::Declined(_, CpuBecause::NoRoom)
    ));
    crate::renderer::session_picture::model::ModelSession::default()
        .take(&store)
        .expect("the render side takes AVC420");
    assert!(matches!(
        gpu.offer(1, (W, H), &pieces, picture(101)),
        Offer::Taken
    ));
}

// The CPU mode where the GPU cannot show the picture as upstream would.
#[test]
fn updates_the_gpu_cannot_show_as_upstream_take_the_cpu_mode() {
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let pieces = region_pieces(&[wire(0, 0, 8, 8)]);
    let declined = |gpu: &mut GpuMode, pieces: &[Piece], picture: Picture| match gpu.offer(
        1,
        (W, H),
        pieces,
        picture,
    ) {
        Offer::Declined(_, why) => why,
        Offer::Taken => panic!("taken"),
    };
    let mut gpu = mode(&store);
    let mut other_matrix = i420(u32::from(W), u32::from(H), 1);
    other_matrix.matrix = YuvMatrix::Bt601Limited;
    assert_eq!(
        declined(&mut gpu, &pieces, Picture::Planes(other_matrix)),
        CpuBecause::Planes
    );
    let mut short = i420(u32::from(W), u32::from(H), 1);
    short.y.truncate(10);
    assert_eq!(
        declined(&mut gpu, &pieces, Picture::Planes(short)),
        CpuBecause::Planes
    );
    // Task 7.2: a decoder's surface is held to the matrix it announces, as
    // planes are to theirs.
    let mut other_matrix = i420(u32::from(W), u32::from(H), 1);
    other_matrix.matrix = YuvMatrix::Bt601Limited;
    let surface = crate::renderer::session_picture::testing::FakeSurface::new(other_matrix);
    assert_eq!(
        declined(&mut gpu, &pieces, Picture::Surface(Box::new(surface))),
        CpuBecause::Planes
    );
    let off = [piece(
        wire(8, 8, 16, 16),
        Source::PictureOrigin { first_row: 0 },
    )];
    assert_eq!(declined(&mut gpu, &off, picture(1)), CpuBecause::OffOrigin);
    assert_eq!(declined(&mut gpu, &[], picture(1)), CpuBecause::Nothing);
    assert_eq!(
        declined(
            &mut GpuMode::new(
                PictureSink::new(Arc::downgrade(&store), policy()),
                PictureOutput::Planes,
            ),
            &pieces,
            picture(1)
        ),
        CpuBecause::Ineligible(Ineligible::UnknownSurface)
    );

    // No graphics reset on the channel yet: the output's size is unknown.
    let mut unknown = mode(&store);
    unknown.output_unknown();
    assert_eq!(
        declined(&mut unknown, &pieces, picture(1)),
        CpuBecause::FrameSize
    );
    // The store at another size than the output, before the first present
    // after a reset: taken (task 4.2 fix round), since the section that
    // writes the picture gives the store the output's size first.
    let mut resized = mode(&store);
    resized.output_reset(u32::from(W) * 2, u32::from(H));
    assert!(matches!(
        resized.offer(1, (W, H), &pieces, picture(1)),
        Offer::Taken
    ));

    // Another surface on part of this one's area: an update that paints
    // under it takes the CPU mode; one beside it goes (task 4.2 fix round).
    let mut shared = mode(&store);
    for pdu in [
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 2,
            width: 8,
            height: 8,
            pixel_format: PixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 2,
            output_origin_x: 60,
            output_origin_y: 40,
        }),
    ] {
        shared.after_forward(&pdu);
    }
    let under = region_pieces(&[wire(56, 32, 64, 48)]);
    assert_eq!(
        declined(&mut shared, &under, picture(1)),
        CpuBecause::SharedOutput
    );
    assert!(matches!(
        shared.offer(1, (W, H), &pieces, picture(2)),
        Offer::Taken
    ));

    // The store is gone: leave the GPU.
    let gone = SharedFrame::new(u32::from(W), u32::from(H));
    let mut orphaned = mode(&gone);
    drop(gone);
    assert_eq!(
        declined(&mut orphaned, &pieces, picture(1)),
        CpuBecause::FrameStoreGone
    );
    assert_eq!(orphaned.take_exit(), Some(GpuExit::FrameStoreGone));
    assert_eq!(orphaned.take_exit(), None, "asked once");
}

// What forwarding a command needs: nothing while nothing is held; the
// surface it reads paid back first; a write over held pixels watched.
#[test]
fn a_forwarded_command_needs_care_only_where_pixels_are_held() {
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let mut gpu = mode(&store);
    let read = GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
        source_surface_id: 1,
        destination_surface_id: 1,
        source_rectangle: wire(0, 0, 8, 8),
        destination_points: vec![ironrdp_egfx::pdu::Point { x: 32, y: 32 }],
    });
    assert_eq!(gpu.care(&read), Care::default());
    assert!(matches!(
        gpu.offer(1, (W, H), &region_pieces(&[wire(0, 0, 16, 16)]), picture(1)),
        Offer::Taken
    ));
    assert_eq!(
        gpu.care(&read),
        Care {
            pay_back: vec![SurfaceId(1)],
            watch: None,
            cuts: None,
        }
    );
    // A copy onto held pixels cannot fail, but cuts them: it goes alone, and
    // the region is held to the caps after it.
    let onto = GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
        source_surface_id: 1,
        destination_surface_id: 1,
        source_rectangle: wire(32, 32, 40, 40),
        destination_points: vec![ironrdp_egfx::pdu::Point { x: 4, y: 4 }],
    });
    assert_eq!(
        gpu.care(&onto),
        Care {
            pay_back: Vec::new(),
            watch: None,
            cuts: Some(SurfaceId(1)),
        }
    );
    // A decoded update over held pixels may be dropped: watched.
    let decoded = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::ClearCodec,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: wire(4, 4, 12, 12),
        bitmap_data: vec![1, 2, 3],
    });
    assert_eq!(
        gpu.care(&decoded),
        Care {
            pay_back: Vec::new(),
            watch: Some(SurfaceId(1)),
            cuts: Some(SurfaceId(1)),
        }
    );
    // A write with more rectangles than an update may cut: the surface is
    // paid back first, wherever they lie.
    let many = GfxPdu::SolidFill(ironrdp_egfx::pdu::SolidFillPdu {
        surface_id: 1,
        fill_pixel: ironrdp_egfx::pdu::Color {
            b: 0,
            g: 0,
            r: 0,
            xa: 255,
        },
        rectangles: (0..=MAX_UPDATE_RECTS as u16)
            .map(|n| wire(32 + n % 16, 32 + n / 16, 33 + n % 16, 33 + n / 16))
            .collect(),
    });
    assert_eq!(
        gpu.care(&many),
        Care {
            pay_back: vec![SurfaceId(1)],
            watch: None,
            cuts: None,
        }
    );
    let beside = GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::ClearCodec,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: wire(40, 40, 48, 48),
        bitmap_data: vec![1, 2, 3],
    });
    assert_eq!(
        gpu.care(&beside),
        Care::default(),
        "it would subtract nothing held"
    );
    assert!(!gpu.care(&end_frame()).is_needed());
}

/// A GPU mode for a store of `width` x `height` on an output of the same
/// size, with surface 1 of that size mapped at the origin.
fn mode_on(store: &Arc<SharedFrame>, width: u16, height: u16) -> GpuMode {
    let mut gpu = GpuMode::new(
        PictureSink::new(Arc::downgrade(store), policy()),
        PictureOutput::Planes,
    );
    gpu.output_reset(u32::from(width), u32::from(height));
    for pdu in [
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 1,
            width,
            height,
            pixel_format: PixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 1,
            output_origin_x: 0,
            output_origin_y: 0,
        }),
    ] {
        gpu.after_forward(&pdu);
    }
    gpu
}

/// `count` one-pixel-wide columns `height` tall, every other column from the
/// left: no operation merges them.
fn stripes(count: usize, height: u16) -> Vec<SurfaceRect> {
    (0..count)
        .map(|n| {
            let x = u16::try_from(2 * n).expect("a test surface");
            srect(x, 0, x + 1, height)
        })
        .collect()
}

/// `count` one-pixel-high rows `width` wide, every other row from the
/// second: each splits every stripe it crosses in two.
fn lines(count: usize, width: u16) -> Vec<ExclusiveRectangle> {
    (0..count)
        .map(|n| {
            let y = u16::try_from(2 * n + 1).expect("a test surface");
            wire(0, y, width, y + 1)
        })
        .collect()
}

fn fill(rectangles: Vec<ExclusiveRectangle>) -> GfxPdu {
    fill_on(1, rectangles)
}

fn fill_on(surface_id: u16, rectangles: Vec<ExclusiveRectangle>) -> GfxPdu {
    GfxPdu::SolidFill(ironrdp_egfx::pdu::SolidFillPdu {
        surface_id,
        fill_pixel: ironrdp_egfx::pdu::Color {
            b: 1,
            g: 2,
            r: 3,
            xa: 255,
        },
        rectangles,
    })
}

// Task 3.8, from the 3.7 review: a write of at most `MAX_UPDATE_RECTS`
// rectangles whose cuts would fragment a held region past `MAX_HELD_RECTS`
// (256 thin stripes cut by 64 thin lines would make about 16,600) pays the
// surface back before it is forwarded, so it cuts nothing; a cut that stays
// within the cap goes alone as before. The tap's own CPU writes do the same.
#[test]
fn a_write_that_would_fragment_held_pixels_past_the_cap_pays_them_back_first() {
    let (width, height) = (512, 128);
    let store = SharedFrame::new(u32::from(width), u32::from(height));
    let pay_back_first = Care {
        pay_back: vec![SurfaceId(1)],
        watch: None,
        cuts: None,
    };
    let cut_alone = Care {
        pay_back: Vec::new(),
        watch: None,
        cuts: Some(SurfaceId(1)),
    };
    // (stripes held, lines written, what forwarding the write needs): `k`
    // lines cut 64 stripes into 64 * (k + 1) rectangles.
    for (held, written, care) in [
        (MAX_HELD_RECTS, MAX_UPDATE_RECTS, &pay_back_first),
        (MAX_HELD_RECTS, 1, &pay_back_first),
        (64, 4, &pay_back_first),
        (64, 3, &cut_alone),
        (64, 0, &Care::default()),
    ] {
        let mut gpu = mode_on(&store, width, height);
        gpu.held.hold(SurfaceId(1), &stripes(held, height));
        assert_eq!(gpu.held.held_rects(SurfaceId(1)), held);
        let written = lines(written, width);
        assert_eq!(
            &gpu.care(&fill(written.clone())),
            care,
            "{held} stripes, {} lines",
            written.len()
        );
        let pay_first = gpu.before_cpu_write(1, &written, Some(CpuBecause::Planes));
        assert_eq!(
            pay_first,
            care.pay_back,
            "the tap's own write: {held} stripes, {} lines",
            written.len()
        );
    }
}

/// A GPU mode that left the GPU while surface 1 (`width` x `height`) held
/// `MAX_HELD_RECTS` thin stripes, before the next frame's end: surface 2 is
/// mapped over it and surface 1 is deleted, so the stripes are orphans, all
/// reported.
fn orphaned_stripes(store: &Arc<SharedFrame>, width: u16, height: u16) -> GpuMode {
    let mut gpu = mode_on(store, width, height);
    gpu.held
        .hold(SurfaceId(1), &stripes(MAX_HELD_RECTS, height));
    gpu.after_forward(&end_frame());
    gpu.mode = Mode::Left(GpuExit::Canvas);
    for pdu in [
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 2,
            width,
            height,
            pixel_format: PixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 2,
            output_origin_x: 0,
            output_origin_y: 0,
        }),
        GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 }),
    ] {
        gpu.after_forward(&pdu);
    }
    assert_eq!(gpu.orphans.rects().count(), MAX_HELD_RECTS);
    assert!(matches!(
        gpu.take_unpaid().as_slice(),
        [Unpaid::Output { .. }]
    ));
    gpu
}

// Task 3.8 review: a write of at most `MAX_UPDATE_RECTS` rectangles whose
// cuts would fragment the orphans (or the record of those reported) past
// `MAX_HELD_RECTS` gives them up within the write's bounds, reported,
// instead of cutting them one rectangle at a time; the orphans beyond its
// bounds stay. A cut within the cap releases exactly what it writes.
#[test]
fn a_write_that_would_fragment_orphans_gives_them_up_within_its_bounds() {
    let (width, height) = (512, 128);
    let store = SharedFrame::new(u32::from(width), u32::from(height));
    let mut gpu = orphaned_stripes(&store, width, height);
    gpu.after_forward(&fill_on(2, lines(MAX_UPDATE_RECTS, width)));
    let unpaid = gpu.take_unpaid();
    assert!(
        matches!(unpaid.as_slice(), [Unpaid::Output { rects }] if !rects.is_empty()),
        "{unpaid:?}"
    );
    // The fill covers rows 1 to 128: the stripes' first row stays.
    assert_eq!(gpu.orphans.rects().count(), MAX_HELD_RECTS);
    assert!(
        gpu.orphans
            .rects()
            .all(|rect| rect.top() == 0 && rect.bottom() == 1)
    );
    assert!(gpu.reported.rects().count() <= MAX_HELD_RECTS);

    // A short line over the top of a few stripes is cut exactly, and
    // nothing more is reported.
    let mut gpu = orphaned_stripes(&store, width, height);
    gpu.after_forward(&fill_on(2, vec![wire(0, 0, 8, 1)]));
    assert!(gpu.take_unpaid().is_empty());
    assert_eq!(gpu.orphans.rects().count(), MAX_HELD_RECTS);
    assert_eq!(
        gpu.orphans.rects().filter(|rect| rect.top() == 1).count(),
        4,
        "cut exactly"
    );
}

// Task 3.8 review: a surface's held pixels that would join the orphans and
// fragment them past `MAX_HELD_RECTS` (64 thin rows across 256 thin stripes
// would make about 16,600 rectangles) are given up with every orphan, in
// one report, as orphans past the cap always were; the join stops at its
// first step, and nothing is left for later commands to cut.
#[test]
fn orphans_a_join_would_fragment_past_the_cap_are_given_up_with_it() {
    let (width, height) = (512, 128);
    let store = SharedFrame::new(u32::from(width), u32::from(height));
    let mut gpu = mode_on(&store, width, height);
    for pdu in [
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: 2,
            width,
            height,
            pixel_format: PixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: 2,
            output_origin_x: 0,
            output_origin_y: 0,
        }),
    ] {
        gpu.after_forward(&pdu);
    }
    gpu.held
        .hold(SurfaceId(1), &stripes(MAX_HELD_RECTS, height));
    gpu.held.hold(SurfaceId(2), &rows(MAX_UPDATE_RECTS, width));
    gpu.after_forward(&end_frame());
    gpu.after_forward(&GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 1 }));
    assert_eq!(gpu.orphans.rects().count(), MAX_HELD_RECTS);
    assert!(gpu.take_unpaid().is_empty(), "the store shows them");

    gpu.after_forward(&GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 2 }));
    let unpaid = gpu.take_unpaid();
    assert!(
        matches!(
            unpaid.as_slice(),
            [Unpaid::Output { rects }] if rects.len() == MAX_HELD_RECTS + MAX_UPDATE_RECTS
        ),
        "{unpaid:?}"
    );
    assert!(gpu.orphans.is_empty());
    assert!(gpu.reported.is_empty());
}

// Task 3.8 review: what the paint at a switch to the canvas could not put
// into the session's image is reported, so that the session asks the host
// for it; nothing is reported when everything was painted.
#[test]
fn pixels_the_paint_at_the_canvas_switch_missed_are_reported() {
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let mut gpu = mode(&store);
    gpu.not_painted(Vec::new());
    assert!(gpu.take_unpaid().is_empty());
    let missed = vec![output_rect(0, 0, 8, 8), output_rect(16, 0, 24, 8)];
    gpu.not_painted(missed.clone());
    assert_eq!(gpu.take_unpaid(), [Unpaid::Output { rects: missed }]);
}

// Task 3.8 re-review: `GfxTap::paint_left` hands what the paint could not
// put into the session's image on to the reports. Of the pixels the tap
// paid back when it left the GPU, those beyond an image smaller than the
// output are reported as output pixels; those within it are painted and not
// reported; a second paint finds nothing left.
#[test]
fn paint_left_reports_what_the_paint_could_not_put_into_the_image() {
    use ironrdp_egfx::client::GraphicsPipelineHandler;
    use ironrdp_graphics::image_processing::PixelFormat as ImageFormat;
    use ironrdp_session::image::DecodedImage;
    struct Silent;
    impl GraphicsPipelineHandler for Silent {}

    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let mut tap = super::super::GfxTap::new(
        |_| Box::new(Silent),
        None,
        Some(PictureSink::new(Arc::downgrade(&store), policy())),
    );
    let (within, beyond) = (output_rect(0, 0, 4, 4), output_rect(16, 16, 20, 20));
    let pixels = |rect: OutputRect| RectPixels {
        rect,
        rgba: [9, 8, 7, 255].repeat(16),
    };
    tap.gpu.as_mut().expect("the GPU mode").left_pixels = vec![pixels(within), pixels(beyond)];
    let mut image = DecodedImage::new(ImageFormat::RgbA32, 8, 8);
    tap.paint_left(&mut image).expect("paints");
    assert_eq!(
        tap.take_unpaid(),
        [Unpaid::Output {
            rects: vec![beyond]
        }]
    );
    assert_eq!(&image.data()[..4], &[9, 8, 7, 255], "painted within");
    tap.paint_left(&mut image).expect("nothing to paint");
    assert!(tap.take_unpaid().is_empty(), "painted once");
}

/// `rects` of the output of `mode_on(_, width, height)`, as a region.
fn output_region(width: u16, height: u16, rects: &[SurfaceRect]) -> OutputRegion {
    let mut region = Region::default();
    for &rect in rects {
        region.add(rect);
    }
    OutputRegion::placed(
        output_rect(0, 0, u32::from(width), u32::from(height)),
        OutputPoint { x: 0, y: 0 },
        &region,
    )
}

/// `count` one-pixel-high rows `width` wide, every other row from the
/// second, as `lines` writes them.
fn rows(count: usize, width: u16) -> Vec<SurfaceRect> {
    lines(count, width)
        .into_iter()
        .map(|line| srect(line.left, line.top, line.right, line.bottom))
        .collect()
}

// Task 3.8 re-review: telling the orphans given up from those reported
// stops once the orphans left would pass `ORPHAN_RECTS_TOLD_APART`
// rectangles (256 thin columns less 64 thin rows across them would leave
// 16,640), and every orphan then counts as not reported, uncut; a record
// that cuts them little is told apart exactly.
#[test]
fn telling_orphans_from_those_reported_stops_at_its_bound() {
    let (width, height) = (512, 128);
    let store = SharedFrame::new(u32::from(width), u32::from(height));
    let columns = output_region(width, height, &stripes(MAX_HELD_RECTS, height));
    let mut gpu = mode_on(&store, width, height);
    gpu.orphans = columns.clone();
    gpu.reported = output_region(width, height, &rows(MAX_UPDATE_RECTS, width));
    let unreported = gpu.unreported();
    assert_eq!(
        unreported.rects().count(),
        MAX_HELD_RECTS,
        "every orphan, uncut"
    );
    assert_eq!(held_rects(&unreported), held_rects(&columns));

    gpu.reported = output_region(width, height, &stripes(4, height));
    let unreported = gpu.unreported();
    assert_eq!(unreported.rects().count(), MAX_HELD_RECTS - 4, "told apart");
    assert!(
        unreported
            .rects()
            .all(|rect| rect.left() >= 8 && rect.height() == u32::from(height))
    );
}

// Task 3.8 re-review: a write cuts the orphans one rectangle at a time only
// if neither the orphans nor the record of those reported would fragment
// past `MAX_HELD_RECTS`; each is checked on its own. Thin stripes not yet
// reported (the store still shows them), and thin stripes reported within
// one orphan rectangle that covers them, are given up within the bounds of
// 64 thin lines written across them: the first row stays, within the cap.
#[test]
fn a_write_that_would_fragment_the_orphans_or_their_record_gives_them_up() {
    let (width, height) = (512, 128);
    let store = SharedFrame::new(u32::from(width), u32::from(height));
    let stripes = output_region(width, height, &stripes(MAX_HELD_RECTS, height));
    let whole = output_region(width, height, &[srect(0, 0, width, height)]);
    for (orphans, reported, case) in [
        (stripes.clone(), OutputRegion::default(), "the orphans"),
        (whole, stripes, "the record"),
    ] {
        let mut gpu = mode_on(&store, width, height);
        gpu.orphans = orphans;
        gpu.reported = reported;
        gpu.after_forward(&fill(lines(MAX_UPDATE_RECTS, width)));
        let unpaid = gpu.take_unpaid();
        assert!(
            matches!(unpaid.as_slice(), [Unpaid::Output { rects }] if !rects.is_empty()),
            "{case}: {unpaid:?}"
        );
        assert!(!gpu.orphans.is_empty(), "{case}: the first row stays");
        assert!(
            gpu.orphans
                .rects()
                .all(|rect| rect.top() == 0 && rect.bottom() == 1),
            "{case}"
        );
        assert!(gpu.orphans.rects().count() <= MAX_HELD_RECTS, "{case}");
        assert!(gpu.reported.rects().count() <= MAX_HELD_RECTS, "{case}");
    }
}

// Task 3.8, from the 3.7 review: the reports of pixels not paid back that
// wait for the session are capped: at most `MAX_UNPAID`, each with at most
// `MAX_UNPAID_RECTS` rectangles (more keep the rectangle around them, which
// covers every pixel lost); the rest are counted, and a take starts afresh.
#[test]
fn reports_of_pixels_not_paid_back_are_capped_until_taken() {
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let mut gpu = mode(&store);
    let pixels: Vec<OutputRect> = (0..2_000_u32)
        .map(|n| output_rect(n % 64, n / 64, n % 64 + 1, n / 64 + 1))
        .collect();
    let surface_pixels: Vec<SurfaceRect> = (0..600_u16)
        .map(|n| srect(n % 64, n / 64, n % 64 + 1, n / 64 + 1))
        .collect();
    for n in 0..100 {
        gpu.report(if n % 2 == 0 {
            Unpaid::Output {
                rects: pixels.clone(),
            }
        } else {
            Unpaid::Surface {
                surface: SurfaceId(1),
                rects: surface_pixels.clone(),
                why: ReadBackFailure::NoRenderer,
            }
        });
    }
    let unpaid = gpu.take_unpaid();
    assert_eq!(unpaid.len(), MAX_UNPAID);
    for report in &unpaid {
        match report {
            Unpaid::Output { rects } => {
                assert_eq!(rects, &[output_rect(0, 0, 64, 32)], "the bounds");
            }
            Unpaid::Surface { rects, .. } => {
                assert_eq!(rects, &[srect(0, 0, 64, 10)], "the bounds");
            }
            Unpaid::Unconverted { .. } => panic!("not reported"),
        }
    }
    assert!(gpu.take_unpaid().is_empty(), "taken");
    let few = vec![output_rect(1, 2, 3, 4)];
    gpu.report(Unpaid::Output { rects: few.clone() });
    assert_eq!(
        gpu.take_unpaid(),
        [Unpaid::Output { rects: few }],
        "kept as they are"
    );
}

// Task 3.8: a tap whose session lost its store before the graphics channel
// opened (the canvas took over meanwhile) takes the CPU from the start, and
// the details say why before any picture arrives.
#[test]
fn a_tap_whose_store_is_gone_when_the_channel_opens_starts_on_the_cpu() {
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::client::GraphicsPipelineHandler;
    struct Silent;
    impl GraphicsPipelineHandler for Silent {}

    let policy = policy();
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let mut tap = super::super::GfxTap::new(
        |_| Box::new(Silent),
        None,
        Some(PictureSink::new(
            Arc::downgrade(&store),
            Arc::clone(&policy),
        )),
    );
    drop(store);
    tap.start(7).expect("the channel starts");
    let observation = policy.observation();
    assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
    assert_eq!(
        observation.picture_path_reason.as_deref(),
        Some("left the GPU: the session's frame store is gone")
    );
    assert!(tap.take_unpaid().is_empty(), "nothing was held");

    // With its store, a tap starts on the GPU.
    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let policy = self::policy();
    let mut tap = super::super::GfxTap::new(
        |_| Box::new(Silent),
        None,
        Some(PictureSink::new(
            Arc::downgrade(&store),
            Arc::clone(&policy),
        )),
    );
    tap.start(7).expect("the channel starts");
    assert_eq!(
        policy.observation().picture_path,
        Some(PicturePath::GpuConversion)
    );
}

// Leaving the GPU is done once: the details give the first reason, and
// later calls change nothing.
#[test]
fn leaving_the_gpu_twice_leaves_once() {
    use ironrdp_egfx::client::GraphicsPipelineHandler;
    struct Silent;
    impl GraphicsPipelineHandler for Silent {}

    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let policy = policy();
    let mut tap = super::super::GfxTap::new(
        |_| Box::new(Silent),
        None,
        Some(PictureSink::new(
            Arc::downgrade(&store),
            Arc::clone(&policy),
        )),
    );
    let reason = |policy: &CodecErrorPolicy| policy.observation().picture_path_reason;
    assert_eq!(
        reason(&policy).as_deref(),
        Some("chosen with ONE_ONE_H264_PICTURE")
    );
    tap.leave_gpu(GpuExit::Canvas).expect("nothing to pay back");
    assert_eq!(
        reason(&policy).as_deref(),
        Some("left the GPU: the canvas shows the session")
    );
    tap.leave_gpu(GpuExit::TooManyReadBacks)
        .expect("nothing to pay back");
    assert_eq!(
        reason(&policy).as_deref(),
        Some("left the GPU: the canvas shows the session"),
        "the first reason stays"
    );
    assert!(tap.take_unpaid().is_empty());
    assert!(
        tap.gpu_mode()
            .is_some_and(|gpu| gpu.held().held().next().is_none())
    );

    // A tap without the GPU mode has nothing to leave.
    let mut cpu = super::super::GfxTap::new(|_| Box::new(Silent), None, None);
    cpu.leave_gpu(GpuExit::Canvas).expect("nothing");
    assert!(cpu.take_pictures().is_none());
}

// Task 3.7 review: a picture that does not convert for a pay-back (not
// reachable: its planes were checked) is reported, never lost silently.
#[test]
fn a_picture_that_does_not_convert_for_a_pay_back_is_reported() {
    use ironrdp_egfx::client::GraphicsPipelineHandler;
    struct Silent;
    impl GraphicsPipelineHandler for Silent {}

    let store = SharedFrame::new(u32::from(W), u32::from(H));
    let mut tap = super::super::GfxTap::new(
        |_| Box::new(Silent),
        None,
        Some(PictureSink::new(Arc::downgrade(&store), policy())),
    );
    let super::super::GfxTap { gpu, upstream, .. } = &mut tap;
    let gpu = gpu.as_mut().expect("the GPU mode");
    let fresh = mode(&store);
    gpu.output = fresh.output;
    gpu.held = fresh.held;
    let mut broken = i420(u32::from(W), u32::from(H), 1);
    broken.y.truncate(10);
    let rects = vec![srect(0, 0, 16, 16)];
    gpu.held.hold(SurfaceId(1), &rects);
    gpu.pending.push(Accepted::update(
        SurfaceId(1),
        PictureOp::Avc420(Avc420Op {
            picture: Arc::new(Picture::Planes(broken)),
            surface_origin: OutputPoint { x: 0, y: 0 },
            rects: rects.clone(),
        }),
    ));
    gpu.pay_back(upstream, 0, SurfaceId(1), &mut Vec::new())
        .expect("nothing written");
    assert_eq!(
        gpu.take_unpaid(),
        [Unpaid::Unconverted {
            surface: SurfaceId(1),
            rects
        }]
    );
    assert_eq!(gpu.read_backs_asked(), 0, "nothing read back");
    assert!(gpu.held().held().next().is_none(), "the region is settled");
}

/// What the caps of held rectangles cost at worst, in one-pixel rectangles
/// no operation merges: a frame's end building the store's held region of
/// `MAX_OUTPUT_HELD_RECTS` rectangles, the render thread cutting a whole
/// frame of damage with it, and an update of `MAX_UPDATE_RECTS` rectangles
/// checked against a surface at `MAX_HELD_RECTS`. Ignored: run with
/// `--ignored` in a release build.
#[test]
#[ignore = "timing; run with --ignored in release"]
fn the_caps_cost_this_much() {
    use std::time::Instant;
    let side: u16 = 128;
    let store = SharedFrame::new(u32::from(side) * 2, u32::from(side));
    let mut gpu = GpuMode::new(
        PictureSink::new(Arc::downgrade(&store), policy()),
        PictureOutput::Planes,
    );
    gpu.output_reset(u32::from(side) * 2, u32::from(side));
    for (id, x) in [(1, 0), (2, u32::from(side))] {
        gpu.after_forward(&GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: id,
            width: side,
            height: side,
            pixel_format: PixelFormat::XRgb,
        }));
        gpu.after_forward(&GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: id,
            output_origin_x: x,
            output_origin_y: 0,
        }));
    }
    let pixel = |n: usize| {
        let (x, y) = (
            u16::try_from(2 * (n % 64)).unwrap(),
            u16::try_from(2 * (n / 64)).unwrap(),
        );
        srect(x, y, x + 1, y + 1)
    };
    let full: Vec<SurfaceRect> = (0..MAX_HELD_RECTS).map(pixel).collect();
    gpu.held.hold(SurfaceId(1), &full);
    gpu.held.hold(SurfaceId(2), &full);
    let started = Instant::now();
    gpu.after_forward(&end_frame());
    let commit = started.elapsed();
    let held = gpu.take_pictures().expect("a frame").held;
    assert_eq!(held.rects().count(), MAX_OUTPUT_HELD_RECTS);
    let started = Instant::now();
    let outside = held.outside(output_rect(0, 0, 2 * u32::from(side), u32::from(side)));
    let cut = started.elapsed();
    let started = Instant::now();
    let mut region = gpu.held.region(SurfaceId(1)).expect("held").clone();
    for n in 0..MAX_UPDATE_RECTS {
        region.add(srect(
            1 + 2 * (u16::try_from(n).unwrap() % 64),
            1,
            2 + 2 * (u16::try_from(n).unwrap() % 64),
            2,
        ));
    }
    let check = started.elapsed();
    eprintln!(
        "at the caps: a frame's end {commit:?}, cutting a whole frame of damage {cut:?} \
         ({} pieces), checking an update of {MAX_UPDATE_RECTS} against {MAX_HELD_RECTS} {check:?}",
        outside.len()
    );

    // Task 3.8, from the 3.7 review: 256 thin stripes held and one fill of
    // 64 thin lines over them, which would cut them into about 16,600
    // rectangles: checking the write stops at the cap and pays back first.
    let (width, height) = (512, 128);
    let store = SharedFrame::new(u32::from(width), u32::from(height));
    let mut gpu = mode_on(&store, width, height);
    gpu.held
        .hold(SurfaceId(1), &stripes(MAX_HELD_RECTS, height));
    let fragmenting = fill(lines(MAX_UPDATE_RECTS, width));
    let started = Instant::now();
    let care = gpu.care(&fragmenting);
    let check = started.elapsed();
    assert_eq!(care.pay_back, [SurfaceId(1)]);
    let started = Instant::now();
    let mut cut = gpu.held.region(SurfaceId(1)).expect("held").clone();
    for line in lines(MAX_UPDATE_RECTS, width) {
        cut.subtract(srect(line.left, line.top, line.right, line.bottom));
    }
    let uncapped = started.elapsed();
    eprintln!(
        "{MAX_HELD_RECTS} stripes and a fill of {MAX_UPDATE_RECTS} lines: checking the write \
         {check:?}; the cut it avoids would take {uncapped:?} and make {} rectangles",
        cut.rects().len()
    );

    // Task 3.8 review: the same stripes as orphans, all reported, and the
    // same fill on the surface mapped over them.
    let mut gpu = orphaned_stripes(&store, width, height);
    let started = Instant::now();
    gpu.after_forward(&fill_on(2, lines(MAX_UPDATE_RECTS, width)));
    let orphaned = started.elapsed();
    eprintln!(
        "{MAX_HELD_RECTS} orphaned stripes and a fill of {MAX_UPDATE_RECTS} lines: {orphaned:?}, \
         {} orphan and {} reported rectangles left",
        gpu.orphans.rects().count(),
        gpu.reported.rects().count()
    );
}

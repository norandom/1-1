//! A hardware decoder's surfaces through the tap (spec rdp-h264-zero-copy,
//! task 7.2): the three-way differential ([`ThreeWay::with_surfaces`]) with
//! (c) owning a decoder that hands over surfaces, whose layer imports them
//! as every platform does today (the import fails and the surfaces are
//! drawn from their downloads) or as a working import does. Each step
//! checks what the streams of task 3.7 check: the tap on the CPU is upstream
//! alone, the GPU tap answers and decodes as upstream alone, and its session
//! shows upstream alone's image, byte for byte.
//!
//! The harness's handlers do not report to the connection's counters: the
//! tests count each graphics frame's end themselves, as the session's
//! handler does (`DriftGfxHandler::on_frame_complete`), and the counters
//! see the pictures the tap reports itself, those it sends to the GPU, but
//! not the updates of its CPU mode, which reach them through that handler.

use ironrdp_egfx::pdu::{Codec1Type, GfxPdu, Point, SurfaceToSurfacePdu};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::avc420_tests::{avc420, region, unit};
use super::tests::{confirm, framed, rect, with_avc420};
use crate::rdp::egfx::differential::three_way::{Render, SurfaceImports, ThreeStep, ThreeWay};
use crate::rdp::egfx::differential::{Call, Fake, Outcome, ServerStream};
use crate::rdp::egfx::tests::{H, W, create_surface_pdu, map_surface_pdu, reset_pdu};
use crate::rdp::h264::picture::PictureOutput::{Planes, Surfaces};
use crate::renderer::import::ImportError;
use crate::renderer::picture::PicturePath;

/// (c) with a hardware decoder whose surfaces are imported as `imports`
/// says, rendered by `render`; `None` for a render side this machine cannot
/// run.
fn built(render: Render, imports: SurfaceImports) -> Option<(ThreeWay, ServerStream)> {
    Some((
        ThreeWay::with_surfaces(Fake::planes(W, H), render, imports)?,
        ServerStream::new(),
    ))
}

/// The channel opens on the three sides, AVC420 confirmed, and surface 1
/// (`W` x `H`) is mapped at the origin of a `W` x `H` output.
fn open(three: &mut ThreeWay, server: &mut ServerStream) {
    three.start();
    three.send(&server.uncompressed(&[confirm(&with_avc420())]));
    three.send(&server.uncompressed(&[
        reset_pdu(W, H),
        create_surface_pdu(W, H),
        map_surface_pdu(),
    ]));
}

fn opened(render: Render, imports: SurfaceImports) -> Option<(ThreeWay, ServerStream)> {
    let (mut three, mut server) = built(render, imports)?;
    open(&mut three, &mut server);
    Some((three, server))
}

/// The AVC420 updates the GPU tap converted on the CPU in a step.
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

/// Sends frame `frame_id` with `commands` and counts its end, as the
/// session's handler does.
#[track_caller]
fn send_frame(
    three: &mut ThreeWay,
    server: &mut ServerStream,
    frame_id: u32,
    commands: Vec<GfxPdu>,
) -> ThreeStep {
    let step = three.send(&server.uncompressed(&framed(frame_id, commands)));
    three.policy().note_frame_complete();
    step
}

/// The frames counted under each path: no copy, conversion on the GPU,
/// conversion on the CPU.
fn frames(three: &ThreeWay) -> [u64; 3] {
    let counts = three.policy().h264_counts();
    [
        counts.frames(PicturePath::NoCopy),
        counts.frames(PicturePath::GpuConversion),
        counts.frames(PicturePath::CpuConversion),
    ]
}

/// A frame that shows surface 1 again where it is.
fn refresh(frame_id: u32) -> Vec<GfxPdu> {
    framed(frame_id, vec![map_surface_pdu()])
}

/// A copy within surface 1 of `from` to `to`.
fn copy(from: ExclusiveRectangle, to: (u16, u16)) -> GfxPdu {
    GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
        source_surface_id: 1,
        destination_surface_id: 1,
        source_rectangle: from,
        destination_points: vec![Point { x: to.0, y: to.1 }],
    })
}

fn on_every_render_side(stream: fn(Render)) {
    stream(Render::Model);
    stream(Render::Gpu);
}

// Task 7.2, done-when: the hardware decoder's surfaces go to the store
// without a copy ("no copy" in effect and counted). The layer cannot import
// them (these stand-in surfaces have no handle, which no import opens):
// the render side records the failure in the store and draws each surface
// from its download. The tap reads the failure at the next graphics frame's
// end, which is the end of the frame whose update it decoded meanwhile: from
// the next access unit on the decoder hands over planes, converted on the
// GPU, and the details give the changed path and its reason. After every
// step the session shows upstream alone's image, byte for byte, and nothing
// is reported lost: no picture is lost.
#[test]
fn surfaces_go_without_a_copy_until_an_import_fails_then_planes() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(render, SurfaceImports::AsThePlatform) else {
            return;
        };
        let observation = three.policy().observation();
        assert_eq!(observation.picture_path, Some(PicturePath::NoCopy));

        let step = send_frame(
            &mut three,
            &mut server,
            1,
            vec![avc420(&[region(0, 0, W, H)], &unit(1))],
        );
        assert_eq!(on_cpu(&step.gpu), 0, "the surface went to the GPU");
        assert_eq!(three.handed_over(), [Surfaces]);
        // The step looked at what the session shows: the render side took
        // the surface and could not import it.
        let store = three.store().expect("the store");
        assert_eq!(store.import_failure(), Some(ImportError::NoHandle));
        assert_eq!(
            three.policy().observation().picture_path,
            Some(PicturePath::NoCopy),
            "the tap reads the failure at a frame's end"
        );

        // Decoded before its frame's end: a surface still, drawn from its
        // download. At that end the tap reads the failure.
        let step = send_frame(
            &mut three,
            &mut server,
            2,
            vec![avc420(
                &[region(8, 8, 40, 40), region(30, 2, 64, 10)],
                &unit(2),
            )],
        );
        assert_eq!(on_cpu(&step.gpu), 0);
        assert_eq!(three.handed_over(), [Surfaces, Surfaces]);
        let observation = three.policy().observation();
        assert_eq!(observation.picture_path, Some(PicturePath::GpuConversion));
        assert_eq!(
            observation.picture_path_reason.as_deref(),
            Some(
                "the layer could not import the decoder's pictures (the decoder's picture has \
                 no handle the layer can open)"
            )
        );

        // Planes from the next access unit on, converted on the GPU.
        for (frame_id, regions) in [
            (3, vec![region(0, 0, W, H)]),
            (4, vec![region(10, 10, 30, 50)]),
            (5, vec![region(0, 40, 64, 64), region(50, 0, 64, 20)]),
        ] {
            let step = send_frame(
                &mut three,
                &mut server,
                frame_id,
                vec![avc420(&regions, &unit(frame_id as u8))],
            );
            assert_eq!(on_cpu(&step.gpu), 0, "frame {frame_id} on the GPU");
        }
        assert_eq!(
            three.handed_over(),
            [Surfaces, Surfaces, Planes, Planes, Planes]
        );
        assert_eq!(frames(&three), [2, 3, 0], "no copy, GPU, CPU");
        assert_eq!(three.policy().h264_counts().read_backs(), 0);

        // No picture lost: none reported lost or unpaid, and leaving the GPU
        // gives the surfaces upstream alone's pixels.
        let store = three.store().expect("the store");
        assert_eq!(store.take_lost_pixels(), None);
        assert!(three.unpaid().is_empty());
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&refresh(9)));
        assert!(three.unpaid().is_empty());
    });
}

// Task 7.2, with an import that works (what tasks 8.3, 9.3 and 10.2 build):
// every picture goes without a copy. A reader of a surface whose picture
// has not reached the store pays it back from its download; one whose
// picture is in the store reads it back. An update the GPU cannot take
// (more region rectangles than the cap) takes the CPU mode from its
// download, the decoder still handing over surfaces. Leaving the GPU asks
// the decoder for planes, which the CPU mode converts. Every step shows
// upstream alone's image.
#[test]
fn with_a_working_import_every_surface_goes_without_a_copy() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(render, SurfaceImports::Working) else {
            return;
        };
        let step = send_frame(
            &mut three,
            &mut server,
            1,
            vec![avc420(&[region(0, 0, 32, 32)], &unit(1))],
        );
        assert_eq!(on_cpu(&step.gpu), 0);
        // A reader of a picture in the store: read back.
        send_frame(
            &mut three,
            &mut server,
            2,
            vec![copy(rect(8, 8, 24, 24), (40, 40))],
        );
        assert_eq!(three.policy().h264_counts().read_backs(), 1);
        // A reader in the frame of a picture that covers every held pixel:
        // paid back from the surface's download, nothing read back.
        let step = send_frame(
            &mut three,
            &mut server,
            3,
            vec![
                avc420(&[region(0, 0, W, H)], &unit(3)),
                copy(rect(0, 0, 20, 20), (5, 5)),
            ],
        );
        assert_eq!(on_cpu(&step.gpu), 0);
        assert_eq!(three.policy().h264_counts().read_backs(), 1);
        // More region rectangles than the GPU takes: the CPU mode, from the
        // surface's download.
        let count = u16::try_from(super::gpu::MAX_PICTURE_RECTS + 1).expect("small");
        let many: Vec<_> = (0..count)
            .map(|n| region(n % 64, n / 8 % 64, n % 64 + 1, n / 8 % 64 + 1))
            .collect();
        let step = send_frame(&mut three, &mut server, 4, vec![avc420(&many, &unit(4))]);
        assert!(on_cpu(&step.gpu) > 0, "taken on the CPU");
        assert_eq!(three.handed_over(), [Surfaces; 3]);
        let store = three.store().expect("the store");
        assert_eq!(store.import_failure(), None, "every import worked");
        let observation = three.policy().observation();
        assert_eq!(observation.picture_path, Some(PicturePath::NoCopy));
        // The CPU mode's updates reach the counters through the session's
        // handler, which the harness has not: frame 4 counts nowhere here.
        assert_eq!(frames(&three), [2, 0, 0], "no copy, GPU, CPU");

        // Leaving the GPU: planes from the next access unit on, on the CPU.
        three.leave_gpu();
        let step = send_frame(
            &mut three,
            &mut server,
            5,
            vec![avc420(&[region(16, 16, 48, 48)], &unit(5))],
        );
        assert!(on_cpu(&step.gpu) > 0);
        assert_eq!(three.handed_over(), [Surfaces, Surfaces, Surfaces, Planes]);
        three.assert_surfaces_equal(&server.uncompressed(&refresh(6)));
        assert!(three.unpaid().is_empty());
        assert_eq!(
            three.store().and_then(|store| store.take_lost_pixels()),
            None
        );
    });
}

// Task 8.3, Windows: the platform's import opens a decoder's shared texture
// now; a handle that opens on no device (a file's NT handle) fails there.
// On the render thread's real passes (the model cannot fail such an import)
// the failure goes to the store, the surface is drawn from its download,
// and from the access unit after the frame end at which the tap reads the
// failure the decoder hands over planes, converted on the GPU, the details
// giving the import's reason. Every step shows upstream alone's image.
#[cfg(windows)]
#[test]
fn a_handle_that_does_not_open_takes_the_session_to_planes() {
    let Some((mut three, mut server)) = opened(Render::Gpu, SurfaceImports::Unopenable) else {
        return;
    };
    assert_eq!(
        three.policy().observation().picture_path,
        Some(PicturePath::NoCopy)
    );
    let step = send_frame(
        &mut three,
        &mut server,
        1,
        vec![avc420(&[region(0, 0, W, H)], &unit(1))],
    );
    assert_eq!(on_cpu(&step.gpu), 0, "the surface went to the GPU");
    let failure = three.store().expect("the store").import_failure();
    assert!(
        matches!(
            failure,
            Some(ImportError::NotOpened {
                what: "texture",
                ..
            })
        ),
        "{failure:?}"
    );
    for frame_id in 2..=4 {
        let step = send_frame(
            &mut three,
            &mut server,
            frame_id,
            vec![avc420(&[region(0, 0, W, H)], &unit(frame_id as u8))],
        );
        assert_eq!(on_cpu(&step.gpu), 0, "frame {frame_id} on the GPU");
    }
    assert_eq!(three.handed_over(), [Surfaces, Surfaces, Planes, Planes]);
    let observation = three.policy().observation();
    assert_eq!(observation.picture_path, Some(PicturePath::GpuConversion));
    let reason = observation.picture_path_reason.unwrap_or_default();
    assert!(
        reason.starts_with(
            "the layer could not import the decoder's pictures (the decoder's texture did not \
             open on the layer's GPU device (HRESULT 0x"
        ),
        "{reason}"
    );
    assert_eq!(frames(&three), [2, 2, 0], "no copy, GPU, CPU");
    assert_eq!(
        three.store().and_then(|store| store.take_lost_pixels()),
        None
    );
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&refresh(9)));
}

// Task 7.2: a connection made after the layer failed to import a surface of
// the session (the frame store keeps the failure, and outlives the
// connection) starts on planes: the decoder is asked for them when the
// channel starts, before its first access unit, and the details say why.
#[test]
fn a_connection_after_a_failed_import_starts_on_planes() {
    let Some((mut three, mut server)) = built(Render::Model, SurfaceImports::AsThePlatform) else {
        return;
    };
    three
        .store()
        .expect("the store")
        .record_import_failure(ImportError::NotSupported);
    open(&mut three, &mut server);
    let observation = three.policy().observation();
    assert_eq!(observation.picture_path, Some(PicturePath::GpuConversion));
    assert_eq!(
        observation.picture_path_reason.as_deref(),
        Some(
            "the layer could not import the decoder's pictures (the layer cannot import \
             decoder pictures on this platform yet)"
        )
    );
    for frame_id in 1..=2 {
        let step = send_frame(
            &mut three,
            &mut server,
            frame_id,
            vec![avc420(&[region(0, 0, W, H)], &unit(frame_id as u8))],
        );
        assert_eq!(on_cpu(&step.gpu), 0);
    }
    assert_eq!(three.handed_over(), [Planes, Planes]);
    assert_eq!(frames(&three), [0, 2, 0], "no copy, GPU, CPU");
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&refresh(3)));
}

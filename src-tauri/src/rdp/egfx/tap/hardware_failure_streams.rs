//! A hardware decoder that fails, through the tap (spec rdp-h264-zero-copy,
//! task 7.3), and what its pictures take once the layer could not import
//! one where no copy is a platform's default (Windows): the three-way
//! differential ([`ThreeWay::with_surfaces`]) with (c) owning a decoder that
//! hands over surfaces, as the connection gives it to the tap
//! ([`DecoderKind`]). Every step checks what the streams of task 3.7 check:
//! the GPU tap answers and decodes as upstream alone, and its session shows
//! upstream alone's image, byte for byte, failures included.

use ironrdp_egfx::pdu::{Codec1Type, GfxPdu, PixelFormat, WireToSurface1Pdu};

use super::DecoderKind;
use super::avc420_tests::{avc420, failing_unit, region, uncompressed, unit};
use super::avc444_tests::{avc444, both, luma, with_avc444};
use super::tests::{confirm, framed, rect, with_avc420};
use crate::rdp::egfx::differential::three_way::{Render, SurfaceImports, ThreeStep, ThreeWay};
use crate::rdp::egfx::differential::{Call, FAILING, Fake, Outcome, ServerStream};
use crate::rdp::egfx::tests::{H, W, create_surface_pdu, full_rect, map_surface_pdu, reset_pdu};
use crate::rdp::h264::picture::ImportFallback;
use crate::rdp::h264::picture::PictureOutput::{Planes, Surfaces};
use crate::renderer::import::ImportError;
use crate::renderer::picture::PicturePath;

/// The platform's hardware decoder as a connection with `nocopy` gives it.
const ASKED: DecoderKind = DecoderKind::Hardware {
    after_import_failure: ImportFallback::GpuConversion,
};

/// The platform's hardware decoder as a connection with the Windows default
/// gives it: no copy is a default there, conversion on the GPU is not.
const BY_DEFAULT: DecoderKind = DecoderKind::Hardware {
    after_import_failure: ImportFallback::CpuConversion,
};

/// The three sides, (c) with a decoder of surfaces of `kind`, its imports
/// as `imports` says, opened with AVC420 confirmed and surface 1 (`W` x
/// `H`) mapped at the origin of a `W` x `H` output; `None` for a render
/// side this machine cannot run.
fn opened(
    render: Render,
    imports: SurfaceImports,
    kind: DecoderKind,
) -> Option<(ThreeWay, ServerStream)> {
    let mut three = ThreeWay::with_surfaces(Fake::planes(W, H), render, imports)?.of_kind(kind);
    let mut server = ServerStream::new();
    three.start();
    three.send(&server.uncompressed(&[confirm(&with_avc420())]));
    three.send(&server.uncompressed(&[
        reset_pdu(W, H),
        create_surface_pdu(W, H),
        map_surface_pdu(),
    ]));
    Some((three, server))
}

/// [`opened`] for a host set to AVC444, AVC444 confirmed.
fn opened_avc444(
    render: Render,
    imports: SurfaceImports,
    kind: DecoderKind,
) -> Option<(ThreeWay, ServerStream)> {
    let mut three =
        ThreeWay::avc444_with_surfaces(Fake::planes(W, H), render, imports)?.of_kind(kind);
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

/// The H.264 updates the GPU tap converted on the CPU in a step.
fn on_cpu(outcome: &Outcome) -> usize {
    outcome
        .calls
        .iter()
        .filter(|call| {
            matches!(
                call,
                Call::BitmapUpdated {
                    codec: Codec1Type::Avc420 | Codec1Type::Avc444 | Codec1Type::Avc444v2,
                    ..
                }
            )
        })
        .count()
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

/// An AVC420 update whose bitmap stream does not parse: no decoder sees it.
fn unparsable() -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id: 1,
        codec_id: Codec1Type::Avc420,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: full_rect(W, H),
        bitmap_data: vec![0xFF, 0xFF, 0xFF],
    })
}

fn on_every_render_side(stream: impl Fn(Render)) {
    stream(Render::Model);
    stream(Render::Gpu);
}

// Task 7.3: a decode failure of the platform's hardware decoder is dropped
// as upstream drops a failed update (the session's image stays upstream
// alone's), and the first one is kept for the session, once, naming the
// decoder and what failed: the session reconnects without the decoder. A
// bitmap stream that does not parse reaches no decoder and is only dropped,
// as is a later failure once the first was taken. Pictures before the
// failure went without a copy.
#[test]
fn the_first_failure_of_a_hardware_decoder_is_kept_for_the_session_once() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened(render, SurfaceImports::Working, ASKED) else {
            return;
        };
        for frame_id in 1..=2 {
            send_frame(
                &mut three,
                &mut server,
                frame_id,
                vec![avc420(&[region(0, 0, W, H)], &unit(frame_id as u8))],
            );
        }
        assert_eq!(three.take_hardware_failure(), None, "decoded");
        let step = send_frame(&mut three, &mut server, 3, vec![unparsable()]);
        assert_eq!(
            (step.gpu.dropped, step.direct.dropped),
            (1, 1),
            "dropped as upstream drops it"
        );
        assert_eq!(
            three.take_hardware_failure(),
            None,
            "a stream that does not parse is the host's, whatever the decoder"
        );

        // The third access unit fails, between two other updates of the
        // same message, which go on as upstream alone's.
        let step = send_frame(
            &mut three,
            &mut server,
            4,
            vec![
                uncompressed(rect(0, 0, 8, 8), [1, 2, 3]),
                avc420(&[region(0, 0, W, H)], &failing_unit()),
                uncompressed(rect(8, 8, 8, 8), [4, 5, 6]),
            ],
        );
        assert_eq!((step.gpu.dropped, step.direct.dropped), (2, 2));
        let failed = three.take_hardware_failure().expect("the failure is kept");
        assert_eq!(
            failed.to_string(),
            "Test hardware decoder failed: fake decoder failure"
        );
        assert_eq!(three.take_hardware_failure(), None, "taken once");

        // A further failure is dropped and counted, not kept again.
        send_frame(
            &mut three,
            &mut server,
            5,
            vec![avc420(&[region(0, 0, W, H)], &[FAILING, 1])],
        );
        assert_eq!(three.take_hardware_failure(), None);
        assert_eq!(
            three.handed_over(),
            [Surfaces, Surfaces],
            "the failing units handed nothing over"
        );
        assert_eq!(frames(&three)[0], 2, "no copy before the failure");
    });
}

// Task 7.3: on the very first access unit, too.
#[test]
fn a_failure_on_the_first_access_unit_is_kept() {
    let Some((mut three, mut server)) = opened(Render::Model, SurfaceImports::Working, BY_DEFAULT)
    else {
        return;
    };
    send_frame(
        &mut three,
        &mut server,
        1,
        vec![avc420(&[region(0, 0, W, H)], &failing_unit())],
    );
    assert!(three.take_hardware_failure().is_some());
    assert!(three.handed_over().is_empty());
}

// Task 7.3: a decoder of `rdp-terminal-graphics` (Cisco's, VA-API with
// read-back) fails as today: dropped and counted, nothing kept, so the
// session does not reconnect for it.
#[test]
fn another_decoders_failure_is_only_dropped() {
    for three in [
        ThreeWay::with_surfaces(Fake::planes(W, H), Render::Model, SurfaceImports::Working)
            .map(|three| three.of_kind(DecoderKind::Ready)),
        ThreeWay::new(Fake::planes(W, H), Render::Model),
    ] {
        let Some(mut three) = three else {
            return;
        };
        let mut server = ServerStream::new();
        three.start();
        three.send(&server.uncompressed(&[confirm(&with_avc420())]));
        three.send(&server.uncompressed(&[
            reset_pdu(W, H),
            create_surface_pdu(W, H),
            map_surface_pdu(),
        ]));
        let step = send_frame(
            &mut three,
            &mut server,
            1,
            vec![avc420(&[region(0, 0, W, H)], &failing_unit())],
        );
        assert_eq!(step.gpu.dropped, 1);
        assert_eq!(three.take_hardware_failure(), None);
    }
}

// Task 7.3, from task 4.2: either view of an AVC444 update can fail. Here
// the auxiliary view fails after the main view decoded (upstream drops the
// whole update): the failure is kept, and the surface shows upstream alone's
// picture.
#[test]
fn an_avc444_update_whose_auxiliary_view_fails_is_kept() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened_avc444(render, SurfaceImports::Working, ASKED)
        else {
            return;
        };
        let all = [rect(0, 0, W, H)];
        send_frame(
            &mut three,
            &mut server,
            1,
            vec![avc444(
                Codec1Type::Avc444,
                both(&all, &unit(1), &all, &unit(2)),
            )],
        );
        assert_eq!(three.take_hardware_failure(), None);
        let step = send_frame(
            &mut three,
            &mut server,
            2,
            vec![avc444(
                Codec1Type::Avc444v2,
                both(&all, &unit(3), &all, &failing_unit()),
            )],
        );
        assert_eq!((step.gpu.dropped, step.direct.dropped), (1, 1));
        assert_eq!(three.handed_over(), [Surfaces, Surfaces, Surfaces]);
        let failed = three
            .take_hardware_failure()
            .expect("the auxiliary view failed");
        assert!(
            failed.to_string().ends_with("failed: fake decoder failure"),
            "{failed}"
        );
        // And on the main view of a luma-only update, after it was taken:
        // dropped only.
        send_frame(
            &mut three,
            &mut server,
            3,
            vec![avc444(Codec1Type::Avc444, luma(&all, &failing_unit()))],
        );
        assert_eq!(three.take_hardware_failure(), None);
    });
}

// The Windows default (no copy a default, conversion on the GPU not): once
// the layer could not import the hardware decoder's pictures, the tap leaves
// the GPU before its next H.264 update and converts on the CPU from then on,
// with the reason; never conversion on the GPU, which is no default. The
// session shows upstream alone's image throughout, and nothing is lost.
// (With `nocopy` it takes planes to the GPU instead: task 7.2,
// `surface_streams`.)
#[test]
fn where_only_no_copy_is_a_default_a_failed_import_leaves_the_gpu() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) =
            opened(render, SurfaceImports::AsThePlatform, BY_DEFAULT)
        else {
            return;
        };
        let step = send_frame(
            &mut three,
            &mut server,
            1,
            vec![avc420(&[region(0, 0, W, H)], &unit(1))],
        );
        assert_eq!(on_cpu(&step.gpu), 0, "the surface went to the GPU");
        let store = three.store().expect("the store");
        assert_eq!(store.import_failure(), Some(ImportError::NoHandle));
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
        // Before the next update the tap leaves: that update and every later
        // one is decoded to planes and converted on the CPU.
        for frame_id in 3..=5 {
            let step = send_frame(
                &mut three,
                &mut server,
                frame_id,
                vec![avc420(
                    &[region(0, 0, W, H / 2)],
                    &unit(u8::try_from(frame_id).expect("a few frames")),
                )],
            );
            assert_eq!(on_cpu(&step.gpu), 1, "frame {frame_id} on the CPU");
        }
        assert_eq!(
            three.handed_over(),
            [Surfaces, Surfaces, Planes, Planes, Planes]
        );
        let observation = three.policy().observation();
        assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
        assert_eq!(
            observation.picture_path_reason.as_deref(),
            Some(
                "left the GPU: the layer could not import the decoder's pictures (the \
                 decoder's picture has no handle the layer can open)"
            )
        );
        let [no_copy, gpu, _] = frames(&three);
        assert_eq!((no_copy, gpu), (2, 0), "never conversion on the GPU");
        assert_eq!(three.take_hardware_failure(), None, "no decoder failed");
        assert!(three.unpaid().is_empty(), "nothing lost");
    });
}

// The same for AVC444, which the review of the Windows default found
// untested (8 December 2026): the GPU holds the surface's 4:4:4 picture.
// The tap leaves the GPU on the next message and hands that picture back to
// the CPU as it leaves; both views of every later update come as planes and
// are converted on the CPU into it. The session shows upstream alone's image
// after every frame, also after frames that show the surface again; nothing
// is lost and no decoder failed.
#[test]
fn where_only_no_copy_is_a_default_an_avc444_surface_leaves_the_gpu_with_its_picture() {
    // A render side that this machine cannot run is skipped without a word;
    // the test must not pass because both were.
    let ran = std::sync::atomic::AtomicUsize::new(0);
    on_every_render_side(|render| {
        let Some((mut three, mut server)) =
            opened_avc444(render, SurfaceImports::AsThePlatform, BY_DEFAULT)
        else {
            return;
        };
        let all = [rect(0, 0, W, H)];
        let part = [rect(4, 4, 60, 60)];
        let step = send_frame(
            &mut three,
            &mut server,
            1,
            vec![avc444(
                Codec1Type::Avc444,
                both(&all, &unit(1), &all, &unit(2)),
            )],
        );
        assert_eq!(on_cpu(&step.gpu), 0, "both views went to the GPU");
        assert_eq!(three.handed_over(), [Surfaces, Surfaces]);
        assert_eq!(
            three.avc444_held(1),
            (true, false),
            "the GPU holds the 4:4:4 picture"
        );
        // The layer could not import the views: each is drawn from its
        // download. At the frame's end the tap reads the failure.
        let step = send_frame(
            &mut three,
            &mut server,
            2,
            vec![avc444(
                Codec1Type::Avc444v2,
                both(&part, &unit(3), &part, &unit(4)),
            )],
        );
        assert_eq!(on_cpu(&step.gpu), 0);
        assert_eq!(
            three.store().expect("the store").import_failure(),
            Some(ImportError::NoHandle)
        );
        assert_eq!(three.handed_over(), [Surfaces; 4]);
        // The next message makes the tap leave the GPU, and that hands the
        // picture back to the CPU there and then: a frame that shows the
        // surface again gives the session the surface's own pixels.
        three.assert_surfaces_equal(&server.uncompressed(&framed(3, vec![map_surface_pdu()])));
        assert_eq!(
            three.avc444_held(1),
            (false, true),
            "the picture went back to the CPU as the tap left"
        );
        // From then on both views of every update are decoded to planes and
        // converted on the CPU, into the picture that came back.
        for frame_id in 4..=5u32 {
            let n = u8::try_from(2 * frame_id - 5).expect("a few frames");
            let step = send_frame(
                &mut three,
                &mut server,
                frame_id,
                vec![avc444(
                    Codec1Type::Avc444,
                    both(&part, &unit(n), &part, &unit(n + 1)),
                )],
            );
            assert_eq!(on_cpu(&step.gpu), 1, "frame {frame_id} on the CPU");
        }
        let mut handed_over = vec![Surfaces; 4];
        handed_over.extend([Planes; 4]);
        assert_eq!(three.handed_over(), handed_over);
        let observation = three.policy().observation();
        assert_eq!(observation.picture_path, Some(PicturePath::CpuConversion));
        assert_eq!(
            observation.picture_path_reason.as_deref(),
            Some(
                "left the GPU: the layer could not import the decoder's pictures (the \
                 decoder's picture has no handle the layer can open)"
            )
        );
        // Frames the tap converted on the CPU are counted by the session's
        // own handler, which this harness does not have: above they show as
        // the bitmap updates upstream reported.
        let [no_copy, gpu, _] = frames(&three);
        assert_eq!((no_copy, gpu), (2, 0), "never conversion on the GPU");
        assert_eq!(
            three.avc444_held(1),
            (false, true),
            "the CPU holds the picture it was handed back"
        );
        assert_eq!(three.take_hardware_failure(), None, "no decoder failed");
        assert!(three.unpaid().is_empty(), "nothing lost");
        // A frame that shows the surface again: its pixels are those of
        // upstream alone.
        three.assert_surfaces_equal(&server.uncompressed(&framed(9, vec![map_surface_pdu()])));
        ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    assert!(
        ran.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "no render side could run here, so nothing was checked"
    );
}

//! Why H.264 updates take the CPU mode, and the rules the task 4.2 fix round
//! relaxed (spec rdp-h264-zero-copy): the three-way differential
//! ([`ThreeWay`]) of upstream alone, the tap on the CPU and the tap sending
//! pictures to the session's frame store. After every step the tap on the
//! CPU is upstream alone, the GPU tap answers and decodes as upstream alone,
//! and its session shows upstream alone's image; leaving the GPU gives its
//! surfaces upstream's pixels.
//!
//! A real Windows host sent 1421 AVC444v2 frames to a hardware decoder and
//! every one took the CPU mode, without a word at INFO. These streams cover
//! the candidates, each with the rule it was declined by before: a surface
//! mapped scaled to its own size, the first pictures after a graphics reset
//! to another size, a surface another one overlaps elsewhere, a surface
//! past the output, a full-screen update of hundreds of rectangles; and a
//! stream shaped as a Windows host's, the 4:4:4 picture that does not come
//! back, the budget's count, and what the render side keeps after resets.

use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc444BitmapStream, Codec1Type, Encoding, GfxPdu,
    MapSurfaceToScaledOutputPdu, PixelFormat, QuantQuality, ResetGraphicsPdu, WireToSurface1Pdu,
};
use ironrdp_pdu::encode_vec;
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use super::Unpaid;
use super::avc444_gpu_streams::{
    CODECS, both_views, chroma_only, luma_only, on_cpu, on_gpu, opened_planes, too_many_rects,
    whole,
};
use super::avc444_tests::with_avc444;
use super::gpu_streams::{copy, create, map, on_every_render_side, paste, store, uncompressed_to};
use super::tests::{confirm, framed, rect};
use crate::rdp::egfx::differential::three_way::{Render, ThreeStep, ThreeWay};
use crate::rdp::egfx::differential::{Fake, ServerStream};
use crate::rdp::egfx::held::SurfaceId;
use crate::rdp::egfx::tests::{H, W, create_surface_pdu, map_surface_pdu, reset_pdu};
use crate::rdp::h264::picture::ReadBackFailure;
use crate::renderer::picture::SurfaceRect;

/// A scaled mapping of surface `surface_id` to `target` at `origin`.
fn scaled(surface_id: u16, origin: (u32, u32), target: (u16, u16)) -> GfxPdu {
    GfxPdu::MapSurfaceToScaledOutput(MapSurfaceToScaledOutputPdu {
        surface_id,
        output_origin_x: origin.0,
        output_origin_y: origin.1,
        target_width: u32::from(target.0),
        target_height: u32::from(target.1),
    })
}

/// The channel open on the three sides of a host set to AVC444, AVC444
/// confirmed, surface 1 (`W` x `H`) shown by `mapping` on a `W` x `H`
/// output; `None` for a render side this machine cannot run.
fn opened_with(render: Render, mapping: GfxPdu) -> Option<(ThreeWay, ServerStream)> {
    let mut three = ThreeWay::avc444(Fake::planes(W, H), render)?;
    let mut server = ServerStream::new();
    three.start();
    three.send(&server.uncompressed(&[confirm(&with_avc444())]));
    three.send(&server.uncompressed(&[reset_pdu(W, H), create_surface_pdu(W, H), mapping]));
    Some((three, server))
}

/// The whole of surface 1, as the bookkeeping has it.
fn whole_surface() -> SurfaceRect {
    SurfaceRect::new(0, 0, W, H).expect("a rectangle")
}

/// The details' reason of the GPU tap's connection.
fn reason(three: &ThreeWay) -> String {
    three
        .policy()
        .observation()
        .picture_path_reason
        .unwrap_or_default()
}

/// Every update of the step took the CPU mode for `why`, which the details
/// name.
#[track_caller]
fn declined(three: &ThreeWay, step: &ThreeStep, why: &str) {
    assert!(on_cpu(&step.gpu) > 0, "{why}: the CPU mode");
    assert!(
        reason(three).contains(why),
        "the details name {why:?}: {:?}",
        reason(three)
    );
}

// Candidate (a): a surface mapped with `MapSurfaceToScaledOutput` at its own
// size is shown exactly as one mapped unscaled (upstream's
// `MapSurfaceToOutput` is that mapping, and its compositor copies such a
// mapping's pixels unscaled), so its updates go to the GPU; before the fix
// every update of it took the CPU mode ("surface mapped scaled"). A real
// scale still takes the CPU mode, and the details name it; back at its own
// size, the GPU again.
#[test]
fn a_surface_scaled_to_its_own_size_goes_to_the_gpu_and_a_real_scale_does_not() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened_with(render, scaled(1, (0, 0), (W, H))) else {
            return;
        };
        for (n, codec) in (0_u8..).step_by(4).zip(CODECS) {
            let frame = u32::from(n);
            on_gpu(
                &three.send(&server.uncompressed(&framed(
                    frame + 1,
                    vec![both_views(codec, &whole(), n + 1, &whole(), n + 2)],
                ))),
                "both views, scaled to its own size",
            );
            on_gpu(
                &three.send(&server.uncompressed(&framed(
                    frame + 2,
                    vec![luma_only(codec, &[rect(3, 5, 41, 30)], n + 3)],
                ))),
                "luma only",
            );
            on_gpu(
                &three.send(&server.uncompressed(&framed(
                    frame + 3,
                    vec![chroma_only(codec, &[rect(10, 9, 64, 64)], n + 4)],
                ))),
                "chroma only",
            );
        }
        assert!(
            !reason(&three).contains("on the CPU"),
            "nothing took the CPU mode: {:?}",
            reason(&three)
        );
        three.send(&server.uncompressed(&framed(20, vec![scaled(1, (0, 0), (W / 2, H / 2))])));
        let step = three.send(&server.uncompressed(&framed(
            21,
            vec![luma_only(Codec1Type::Avc444v2, &whole(), 21)],
        )));
        declined(&three, &step, "surface mapped scaled");
        three.send(&server.uncompressed(&framed(22, vec![scaled(1, (0, 0), (W, H))])));
        on_gpu(
            &three.send(&server.uncompressed(&framed(
                23,
                vec![chroma_only(Codec1Type::Avc444v2, &whole(), 23)],
            ))),
            "at its own size again",
        );
        three.leave_gpu();
        three.assert_surfaces_equal(
            &server.uncompressed(&framed(24, vec![scaled(1, (0, 0), (W, H))])),
        );
    });
}

// Candidate (b): the store takes the session image's size, the latest
// graphics reset's, in the section that writes the frame's pictures, so the
// pictures in the reset's own message, and those after it, go to the GPU;
// before the fix they took the CPU mode until a frame of damage had resized
// the store ("no output size from a graphics reset yet" is now only for a
// channel before its first reset).
#[test]
fn the_first_pictures_after_a_graphics_reset_to_another_size_go_to_the_gpu() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), render) else {
            return;
        };
        let codec = Codec1Type::Avc444v2;
        for (frame, (width, x)) in [(1_u32, (2 * W, u32::from(W))), (2, (W, 0))] {
            let mut pdus = vec![reset_pdu(width, H), create_surface_pdu(W, H), map(1, x, 0)];
            let n = u8::try_from(frame).expect("small");
            pdus.extend(framed(
                frame,
                vec![both_views(codec, &whole(), 2 * n, &whole(), 2 * n + 1)],
            ));
            on_gpu(
                &three.send(&server.uncompressed(&pdus)),
                "in the reset's message",
            );
            assert_eq!(
                three.store().map(|store| store.dimensions()),
                Some((u32::from(width), u32::from(H))),
                "the store took the reset's size with the pictures"
            );
        }
        on_gpu(
            &three.send(
                &server.uncompressed(&framed(3, vec![luma_only(codec, &[rect(0, 0, 9, 9)], 9)])),
            ),
            "after it",
        );
        three.leave_gpu();
        three.assert_surfaces_equal(&server.uncompressed(&framed(4, vec![map_surface_pdu()])));
    });
}

// Candidate (b), the reset's own section: a graphics reset in a message that
// ends no frame brings no damage (upstream's reset drops the output it has
// not handed over, and a mapping reaches the output only at the next frame's
// end), only the tap's section that ends every 4:4:4 picture. The store
// takes the reset's size in that section, as damage would give it, and the
// next frame's pictures are placed on an output of the store's size.
#[test]
fn a_graphics_reset_alone_gives_the_store_its_size() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), render) else {
            return;
        };
        let codec = Codec1Type::Avc444v2;
        on_gpu(
            &three.send(&server.uncompressed(&framed(
                1,
                vec![both_views(codec, &whole(), 1, &whole(), 2)],
            ))),
            "before the reset",
        );
        three.send(&server.uncompressed(&[reset_pdu(2 * W, H)]));
        assert_eq!(
            three.store().map(|store| store.dimensions()),
            Some((2 * u32::from(W), u32::from(H))),
            "the store took the reset's size in the reset's own section"
        );
        three.send(&server.uncompressed(&[create_surface_pdu(W, H), map(1, u32::from(W), 0)]));
        on_gpu(
            &three.send(&server.uncompressed(&framed(
                2,
                vec![both_views(codec, &whole(), 3, &whole(), 4)],
            ))),
            "after the reset",
        );
        three.leave_gpu();
        three
            .assert_surfaces_equal(&server.uncompressed(&framed(3, vec![map(1, u32::from(W), 0)])));
    });
}

// Candidate (c): an update that paints only where no other surface is shown
// goes to the GPU although another surface overlaps its surface elsewhere;
// one that paints under the other surface takes the CPU mode ("another
// surface shown where it paints"). Before the fix every update of a surface
// whose area met another's took the CPU mode. Upstream's compositor writes
// each surface's dirty rectangles into the output in the order they were
// drawn, so only where two surfaces meet does the order decide a pixel.
#[test]
fn an_update_beside_another_surface_goes_to_the_gpu_and_one_under_it_does_not() {
    let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let codec = Codec1Type::Avc444;
    on_gpu(
        &three.send(&server.uncompressed(&framed(
            1,
            vec![both_views(codec, &whole(), 1, &whole(), 2)],
        ))),
        "alone",
    );
    // Surface 2 over the top right quarter of surface 1.
    let mut pdus = vec![create(2, W / 2, H / 2), map(2, u32::from(W / 2), 0)];
    pdus.extend(framed(
        2,
        vec![uncompressed_to(2, rect(0, 0, W / 2, H / 2), [200, 100, 50])],
    ));
    three.send(&server.uncompressed(&pdus));
    on_gpu(
        &three.send(&server.uncompressed(&framed(
            3,
            vec![luma_only(codec, &[rect(0, 0, W / 2, H)], 3)],
        ))),
        "beside surface 2",
    );
    let step = three.send(&server.uncompressed(&framed(
        4,
        vec![chroma_only(codec, &[rect(W / 2, 0, W, H / 2)], 4)],
    )));
    declined(&three, &step, "another surface shown where it paints");
    on_gpu(
        &three.send(&server.uncompressed(&framed(
            5,
            vec![both_views(
                codec,
                &[rect(W / 2, H / 2, W, H)],
                5,
                &[rect(0, H / 2, W, H)],
                6,
            )],
        ))),
        "below surface 2",
    );
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&framed(
        6,
        vec![map_surface_pdu(), map(2, u32::from(W / 2), 0)],
    )));
}

// Candidate (d), unchanged: a surface past the output (one of whole
// macroblocks over an output that is not) goes to the GPU while it paints
// within the output; an update that paints beyond it takes the CPU mode
// ("paints outside the output"), for that update only. The pixels beyond
// the output stay in upstream's surface, where surface copies, the cache
// and a later mapping reach them; no read-back reaches them (the store's
// picture is the output), and the 4:4:4 picture cannot give them back
// exactly (a view rewrites chroma beyond the pixels it paints).
#[test]
fn a_surface_past_the_output_goes_to_the_gpu_where_it_paints_within_it() {
    let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let codec = Codec1Type::Avc444v2;
    let (width, height) = (W - 2, H - 7);
    three.send(&server.uncompressed(&[
        reset_pdu(width, height),
        create_surface_pdu(W, H),
        map_surface_pdu(),
    ]));
    let within = [rect(0, 0, width, height)];
    on_gpu(
        &three.send(
            &server.uncompressed(&framed(1, vec![both_views(codec, &within, 1, &within, 2)])),
        ),
        "within the output",
    );
    let step = three.send(&server.uncompressed(&framed(2, vec![luma_only(codec, &whole(), 3)])));
    declined(&three, &step, "paints outside the output");
    on_gpu(
        &three.send(&server.uncompressed(&framed(3, vec![chroma_only(codec, &within, 4)]))),
        "within it again",
    );
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&framed(4, vec![map_surface_pdu()])));
}

/// Rectangles of `side` x `side` tiles covering `area` of a surface, the
/// edge tiles clipped to it, row by row.
fn tiles(area: ExclusiveRectangle, side: u16) -> Vec<ExclusiveRectangle> {
    (area.top..area.bottom)
        .step_by(usize::from(side))
        .flat_map(|top| {
            (area.left..area.right)
                .step_by(usize::from(side))
                .map(move |left| ExclusiveRectangle {
                    left,
                    top,
                    right: (left + side).min(area.right),
                    bottom: (top + side).min(area.bottom),
                })
        })
        .collect()
}

// Candidate (e): a full-screen update of a rectangle per 4x4 tile (256 per
// view, more than the 64 the GPU took before the fix) goes to the GPU, held
// merged; one of more scattered rectangles than a surface may hold
// (`MAX_HELD_RECTS`) takes the CPU mode for that update only ("the
// surface's held rectangles are full"), and the next goes to the GPU again;
// over pixels held already, the same scattered rectangles hold nothing new
// and go. More than `MAX_PICTURE_RECTS` in a view take the CPU mode too,
// that update only.
#[test]
fn hundreds_of_tiles_go_to_the_gpu_and_too_many_rectangles_cost_one_update() {
    use super::gpu::MAX_HELD_RECTS;
    let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let codec = Codec1Type::Avc444v2;
    let scattered: Vec<ExclusiveRectangle> = (0..u16::try_from(MAX_HELD_RECTS + 44)
        .expect("small"))
        .map(|n| {
            let (x, y) = (2 * (n % 32), 2 * (n / 32));
            rect(x, y, x + 1, y + 1)
        })
        .collect();
    let step = three.send(&server.uncompressed(&framed(
        1,
        vec![both_views(codec, &scattered, 1, &scattered, 2)],
    )));
    declined(&three, &step, "the surface's held rectangles are full");
    let full = tiles(rect(0, 0, W, H), 4);
    assert_eq!(full.len(), 256);
    on_gpu(
        &three.send(&server.uncompressed(&framed(2, vec![both_views(codec, &full, 3, &full, 4)]))),
        "256 tiles",
    );
    on_gpu(
        &three.send(&server.uncompressed(&framed(3, vec![luma_only(codec, &scattered, 5)]))),
        "the scattered rectangles over held pixels",
    );
    let step = three.send(&server.uncompressed(&framed(4, vec![too_many_rects(codec, 5)])));
    declined(&three, &step, "too many region rectangles");
    on_gpu(
        &three.send(&server.uncompressed(&framed(5, vec![luma_only(codec, &whole(), 7)]))),
        "the next update",
    );
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&framed(6, vec![map_surface_pdu()])));
}

/// An AVC444v2 update of surface `surface_id` as a Windows host's encoder
/// would send it (guessed where marked): the views given, each region
/// rectangle with its own quantisation (`progressive` for a luma-only
/// update, a host's first pass), the destination the rectangles' bounds.
fn host_update(
    surface_id: u16,
    main: Option<(&[ExclusiveRectangle], u8)>,
    auxiliary: Option<(&[ExclusiveRectangle], u8)>,
) -> GfxPdu {
    let units: Vec<Vec<u8>> = [main, auxiliary]
        .iter()
        .flatten()
        .map(|(_, n)| super::avc420_tests::unit(*n))
        .collect();
    let progressive = auxiliary.is_none();
    let stream = |rects: &[ExclusiveRectangle], unit: usize| Avc420BitmapStream {
        rectangles: rects.to_vec(),
        quant_qual_vals: rects
            .iter()
            .enumerate()
            .map(|(index, _)| QuantQuality {
                // Guessed: hosts vary the quantisation from rectangle to
                // rectangle; the tap and upstream do not read it.
                quantization_parameter: 18 + u8::try_from(index % 12).expect("small"),
                progressive,
                quality: if progressive { 60 } else { 100 },
            })
            .collect(),
        data: &units[unit],
    };
    let bitmap = match (main, auxiliary) {
        (Some((main, _)), Some((auxiliary, _))) => Avc444BitmapStream {
            encoding: Encoding::LUMA_AND_CHROMA,
            stream1: stream(main, 0),
            stream2: Some(stream(auxiliary, 1)),
        },
        (Some((main, _)), None) => Avc444BitmapStream {
            encoding: Encoding::LUMA,
            stream1: stream(main, 0),
            stream2: None,
        },
        (None, Some((auxiliary, _))) => Avc444BitmapStream {
            encoding: Encoding::CHROMA,
            stream1: stream(auxiliary, 0),
            stream2: None,
        },
        (None, None) => unreachable!("an update carries a view"),
    };
    let all: Vec<&ExclusiveRectangle> = [main, auxiliary]
        .iter()
        .flatten()
        .flat_map(|(rects, _)| rects.iter())
        .collect();
    let destination = ExclusiveRectangle {
        left: all.iter().map(|r| r.left).min().unwrap_or(0),
        top: all.iter().map(|r| r.top).min().unwrap_or(0),
        right: all.iter().map(|r| r.right).max().unwrap_or(0),
        bottom: all.iter().map(|r| r.bottom).max().unwrap_or(0),
    };
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: Codec1Type::Avc444v2,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: destination,
        bitmap_data: encode_vec(&bitmap).expect("the stream encodes"),
    })
}

/// How the Windows-like stream maps its surface.
#[derive(Debug, Clone, Copy)]
enum HostMapping {
    /// `MapSurfaceToScaledOutput` at the surface's own size (guessed: a
    /// host that confirmed 10.7 may map so).
    ScaledToItsSize,
    /// `MapSurfaceToOutput`.
    Unscaled,
}

/// A stream shaped as a Windows 10/11 host's AVC444v2 session on a `width`
/// x `height` desktop, as far as upstream's code, MS-RDPEGFX and FreeRDP's
/// server let it be known (task 4.2 fix round), the decoder's views `view`
/// in size. Known from the protocol: the capabilities confirmed (10.7, the
/// set 1-1 leads with), a graphics reset to the desktop's size with its one
/// monitor, a surface of the desktop's size, its mapping, frames each
/// between StartFrame and EndFrame that the client acknowledges, AVC444v2
/// updates with both views, the main view alone (LC 1) or the auxiliary
/// view alone (LC 2), and surface copies and the cache between them.
/// Guessed: surface id 0; the mapping ([`HostMapping`]); a first frame of
/// both views over the whole desktop; a rectangle per `tile` x `tile` tile
/// of what changed; luma first, then the chroma of the same tiles in a
/// later frame; a full-screen update as tiles; a scroll as a surface copy
/// and the luma of the strip it uncovers; the quantisation of each
/// rectangle. Every H.264 update goes to the GPU, and the three sides agree
/// after every frame and after leaving the GPU.
fn windows_like(
    render: Render,
    (width, height): (u16, u16),
    view: (u16, u16),
    tile: u16,
    mapping: HostMapping,
) {
    let surface = 0;
    let Some(mut three) = ThreeWay::avc444(Fake::planes(view.0, view.1), render) else {
        return;
    };
    let mut server = ServerStream::new();
    three.start();
    three.send(&server.uncompressed(&[confirm(&with_avc444())]));
    let map = match mapping {
        HostMapping::ScaledToItsSize => scaled(surface, (0, 0), (width, height)),
        HostMapping::Unscaled => map(surface, 0, 0),
    };
    let setup = [
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: u32::from(width),
            height: u32::from(height),
            monitors: vec![Monitor {
                left: 0,
                top: 0,
                right: i32::from(width) - 1,
                bottom: i32::from(height) - 1,
                flags: MonitorFlags::PRIMARY,
            }],
        }),
        create(surface, width, height),
        map.clone(),
    ];
    three.send(&server.uncompressed(&setup));
    let desktop = [rect(0, 0, width, height)];
    let what = format!("{width}x{height}, views {}x{}, {mapping:?}", view.0, view.1);
    let gpu = |three: &mut ThreeWay,
               server: &mut ServerStream,
               frame: u32,
               pdus: Vec<GfxPdu>,
               step: &str| {
        let sent = three.send(&server.uncompressed(&framed(frame, pdus)));
        on_gpu(&sent, &format!("{what}: {step}"));
    };
    gpu(
        &mut three,
        &mut server,
        1,
        vec![host_update(
            surface,
            Some((&desktop, 1)),
            Some((&desktop, 2)),
        )],
        "the first frame",
    );
    // A window of 8 x 5 tiles changes: its luma first, its chroma later.
    let window = tiles(rect(tile, tile, 9 * tile, 6 * tile), tile);
    gpu(
        &mut three,
        &mut server,
        2,
        vec![host_update(surface, Some((&window, 3)), None)],
        "a window's luma",
    );
    gpu(
        &mut three,
        &mut server,
        3,
        vec![host_update(surface, None, Some((&window, 4)))],
        "its chroma",
    );
    // The whole desktop as tiles, both views.
    let all = tiles(desktop[0].clone(), tile);
    gpu(
        &mut three,
        &mut server,
        4,
        vec![host_update(surface, Some((&all, 5)), Some((&all, 6)))],
        "the desktop as tiles",
    );
    // A scroll: the window's content up by a tile, and the strip it
    // uncovers, luma first; the cache keeps a tile and puts it back.
    let scroll = vec![
        copy(
            surface,
            surface,
            rect(tile, 2 * tile, 9 * tile, 6 * tile),
            &[(tile, tile)],
        ),
        host_update(
            surface,
            Some((&tiles(rect(tile, 5 * tile, 9 * tile, 6 * tile), tile), 7)),
            None,
        ),
    ];
    three.send(&server.uncompressed(&framed(5, scroll)));
    three.send(&server.uncompressed(&framed(
        6,
        vec![
            store(surface, 3, rect(tile, tile, 2 * tile, 2 * tile)),
            paste(3, surface, &[(10 * tile, tile)]),
        ],
    )));
    gpu(
        &mut three,
        &mut server,
        7,
        vec![host_update(surface, None, Some((&all, 8)))],
        "the chroma of the desktop",
    );
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&framed(8, vec![map])));
}

// Task 4.2 fix round, item 4: the Windows-like stream at a size that is not
// whole macroblocks, both mappings, views of the surface's size and of
// whole macroblocks, on the CPU model and, where a GPU can build them, the
// render thread's passes.
#[test]
fn a_windows_like_avc444v2_stream_goes_to_the_gpu() {
    on_every_render_side(|render| {
        for mapping in [HostMapping::ScaledToItsSize, HostMapping::Unscaled] {
            windows_like(render, (330, 137), (330, 137), 16, mapping);
        }
        windows_like(
            render,
            (330, 137),
            (336, 144),
            16,
            HostMapping::ScaledToItsSize,
        );
    });
}

// The same stream at the user's session size, 3150x1305, with 64x64 tiles
// (1,050 rectangles in a full-screen view), on the CPU model: about 16 s
// alone in a debug build here. Ignored: in a parallel suite the debug
// model can take longer than the tap waits for a read-back (250 ms) at
// this size, and the tap then leaves the GPU as it must.
#[test]
#[ignore = "run alone: a debug model at 3150x1305 can miss the read-back wait under load"]
fn a_windows_like_avc444v2_stream_at_the_users_size_goes_to_the_gpu() {
    windows_like(
        Render::Model,
        (3150, 1305),
        (3150, 1305),
        64,
        HostMapping::ScaledToItsSize,
    );
}

// Item 5: a 4:4:4 picture that does not come back from the GPU (the render
// side lost it, pixels still read back) is seeded from the surface's pixels
// as the store shows them, upstream's forward transform; every update after
// it reports what it paints where no main view has painted since, so the
// session asks the host to draw it again, until main views have covered
// the surface. What stays inexact meanwhile: a chroma-only update over
// seeded pixels builds on each 2x2 block's chroma average, which the seed
// takes from the shown pixels (`Yuv444Frame::from_rgba`). That is the main
// view's average up to rounding where the shown chroma was not clamped to
// 0 or 255; where it was, far from it. Either way the area is reported.
#[test]
fn a_four_four_four_picture_that_does_not_come_back_is_seeded_from_the_shown_pixels() {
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
    three.lose_avc444_pictures();
    // An update the GPU does not take (too many rectangles), chroma only,
    // so that no main view covers anything yet.
    let count = u16::try_from(super::gpu::MAX_PICTURE_RECTS + 1).expect("small");
    let many: Vec<ExclusiveRectangle> = (0..count).map(|_| rect(0, 0, 4, 4)).collect();
    three.send_after_loss(&server.uncompressed(&framed(2, vec![chroma_only(codec, &many, 3)])));
    let unpaid = three.unpaid();
    assert!(
        unpaid.iter().any(|unpaid| matches!(
            unpaid,
            Unpaid::Surface { surface: SurfaceId(1), why: ReadBackFailure::NoPicture, rects }
                if rects == &[whole_surface()]
        )),
        "the whole surface reported: {unpaid:?}"
    );
    assert_eq!(
        three.seeded_avc444(1),
        Some(vec![whole_surface()]),
        "seeded"
    );
    // A chroma-only update over seeded pixels: reported, and close.
    let part = rect(8, 8, 40, 24);
    let step = three.send_after_loss(&server.uncompressed(&framed(
        3,
        vec![chroma_only(codec, std::slice::from_ref(&part), 5)],
    )));
    let unpaid = three.unpaid();
    assert!(
        unpaid.iter().any(|unpaid| matches!(
            unpaid,
            Unpaid::Surface { surface: SurfaceId(1), rects, .. }
                if rects == &[SurfaceRect::new(8, 8, 40, 24).expect("a rectangle")]
        )),
        "the chroma-only update's area reported: {unpaid:?}"
    );
    let (tap, alone) = (&step.gpu.composited.image, &step.direct.composited.image);
    let most = tap
        .0
        .iter()
        .zip(&alone.0)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    // The most is not bounded: the fake decoder's chroma varies from sample
    // to sample, so upstream's reconstructed chroma clamps often, and the
    // seed's block averages differ from the main view's there (see above).
    // Most pixels are close all the same, which a black start is not.
    let row = usize::from(W) * 4;
    let pixels: Vec<usize> = (part.top..part.bottom)
        .flat_map(|y| {
            (part.left..part.right).map(move |x| usize::from(y) * row + usize::from(x) * 4)
        })
        .collect();
    let close = pixels
        .iter()
        .filter(|&&at| (0..3).all(|c| tap.0[at + c].abs_diff(alone.0[at + c]) <= 8))
        .count();
    eprintln!(
        "a chroma-only update over a seeded picture: at most {most} levels off, {close} of {} \
         pixels within 8",
        pixels.len()
    );
    // Measured here: 219 of 512 from the seed, 14 of 512 from black.
    assert!(
        4 * close >= pixels.len(),
        "a quarter of the pixels within 8 levels: {close} of {}",
        pixels.len()
    );
    // A main view over the left half: exact there from now on.
    three.send_after_loss(&server.uncompressed(&framed(
        4,
        vec![luma_only(codec, &[rect(0, 0, W / 2, H)], 6)],
    )));
    assert_eq!(
        three.seeded_avc444(1),
        Some(vec![SurfaceRect::new(W / 2, 0, W, H).expect("a rectangle")]),
        "the right half still builds on the seed"
    );
    let _ = three.unpaid();
    three.send_after_loss(&server.uncompressed(&framed(
        5,
        vec![chroma_only(codec, &[rect(0, 0, W / 2, H)], 7)],
    )));
    assert!(
        three.unpaid().is_empty(),
        "nothing reported on the left half"
    );
    let step = three.send_after_loss(&server.uncompressed(&framed(
        6,
        vec![luma_only(codec, &[rect(W / 2, 0, W, H)], 8)],
    )));
    assert_eq!(three.seeded_avc444(1), None, "main views covered it");
    assert_eq!(
        step.gpu.composited.image, step.direct.composited.image,
        "exact again"
    );
}

// Item 6: each 4:4:4 picture is charged at least 64 KiB (D3D12 places each
// texture at that), so tiny surfaces cannot make the GPU hold many more than
// the budget's bytes say; and past the cap of pictures the connection
// leaves the GPU as past the budget, the details saying why. Before the fix
// an 8x8 surface's picture was charged 1 KiB, and nothing counted them.
#[test]
fn tiny_surfaces_are_charged_a_texture_each_and_their_count_is_capped() {
    use super::gpu::MIN_AVC444_CHARGE;
    for capped in [false, true] {
        let Some((mut three, mut server)) = opened_planes(Fake::planes(8, 8), Render::Model) else {
            return;
        };
        if capped {
            three.set_avc444_cap(3);
        } else {
            three.set_avc444_budget(3 * MIN_AVC444_CHARGE);
        }
        // Surface 1 covers the output: it goes, so the tiny ones share
        // nothing.
        three.send(&server.uncompressed(&[GfxPdu::DeleteSurface(
            ironrdp_egfx::pdu::DeleteSurfacePdu { surface_id: 1 },
        )]));
        let codec = Codec1Type::Avc444;
        let tile = [rect(0, 0, 8, 8)];
        for surface in 2..=4_u16 {
            let x = u32::from(surface) * 8;
            let mut pdus = vec![create(surface, 8, 8), map(surface, x, 0)];
            let n = u8::try_from(surface).expect("small");
            pdus.extend(framed(
                u32::from(surface),
                vec![super::avc444_tests::avc444_to(
                    surface,
                    codec,
                    super::avc444_tests::both(
                        &tile,
                        &super::avc420_tests::unit(n),
                        &tile,
                        &super::avc420_tests::unit(n + 100),
                    ),
                )],
            ));
            on_gpu(&three.send(&server.uncompressed(&pdus)), "within");
        }
        let mut pdus = vec![create(5, 8, 8), map(5, 40, 0)];
        pdus.extend(framed(
            5,
            vec![super::avc444_tests::avc444_to(
                5,
                codec,
                super::avc444_tests::luma(&tile, &super::avc420_tests::unit(50)),
            )],
        ));
        let step = three.send(&server.uncompressed(&pdus));
        assert!(
            on_cpu(&step.gpu) > 0,
            "capped {capped}: the fourth leaves the GPU"
        );
        assert!(
            reason(&three).starts_with("left the GPU: the AVC444 surfaces' pictures exceed"),
            "{:?}",
            reason(&three)
        );
        three.assert_surfaces_equal(
            &server.uncompressed(&framed(
                6,
                (2..=5)
                    .map(|surface| map(surface, u32::from(surface) * 8, 0))
                    .collect(),
            )),
        );
    }
}

// Item 7: the render side holds no 4:4:4 picture of a surface the graphics
// reset or the protocol reset dropped, at the three-way level, on the CPU
// model and on the render thread's passes: a graphics reset drops them in
// the section that writes it, a protocol reset in the section after the
// host's confirmation. (Upstream's pictures go with both; a surface created
// anew afterwards starts a new one either way, so only the render side's
// memory shows it.)
#[test]
fn the_render_side_holds_no_four_four_four_picture_after_a_reset() {
    on_every_render_side(|render| {
        let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), render) else {
            return;
        };
        let codec = Codec1Type::Avc444v2;
        let picture = |frame: u32, surface: u16, n: u8| {
            framed(
                frame,
                vec![super::avc444_tests::avc444_to(
                    surface,
                    codec,
                    super::avc444_tests::both(
                        &whole(),
                        &super::avc420_tests::unit(n),
                        &whole(),
                        &super::avc420_tests::unit(n + 1),
                    ),
                )],
            )
        };
        on_gpu(
            &three.send(&server.uncompressed(&picture(1, 1, 1))),
            "first",
        );
        assert_eq!(three.render_avc444_surfaces(), [1]);
        // A graphics reset, and surface 2 instead of 1.
        let mut pdus = vec![reset_pdu(W, H), create(2, W, H), map(2, 0, 0)];
        pdus.extend(picture(2, 2, 3));
        on_gpu(&three.send(&server.uncompressed(&pdus)), "after the reset");
        assert_eq!(
            three.render_avc444_surfaces(),
            [2],
            "surface 1's picture went with the graphics reset"
        );
        // A protocol reset; after the confirmation the host makes surface 3
        // without a graphics reset.
        for pipeline in three.pipelines() {
            assert!(pipeline.request_protocol_reset().is_some());
        }
        three.send(&server.uncompressed(&[confirm(&with_avc444())]));
        let mut pdus = vec![create(3, W, H), map(3, 0, 0)];
        pdus.extend(framed(
            3,
            vec![uncompressed_to(3, rect(0, 0, 4, 4), [1, 2, 3])],
        ));
        three.send(&server.uncompressed(&pdus));
        assert_eq!(
            three.render_avc444_surfaces(),
            Vec::<u16>::new(),
            "surface 2's picture went with the protocol reset"
        );
    });
}

/// What `log` records at INFO and above on this thread while `f` runs:
/// a logger for the test process that keeps each thread's records apart
/// (nextest runs each test in a process of its own; under `cargo test`
/// the threads of other tests log beside it).
fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    use std::sync::{Mutex, OnceLock, PoisonError};
    use std::thread::ThreadId;
    struct Capture(Mutex<Vec<(ThreadId, String)>>);
    impl log::Log for Capture {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::Level::Info
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((std::thread::current().id(), record.args().to_string()));
            }
        }
        fn flush(&self) {}
    }
    static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();
    let capture = *CAPTURE.get_or_init(|| {
        let capture: &'static Capture = Box::leak(Box::new(Capture(Mutex::new(Vec::new()))));
        log::set_logger(capture).expect("no other logger in this test process");
        log::set_max_level(log::LevelFilter::Info);
        capture
    });
    let me = std::thread::current().id();
    let lines = |capture: &Capture| -> usize {
        capture
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    };
    let before = lines(capture);
    let value = f();
    let records = capture.0.lock().unwrap_or_else(PoisonError::into_inner);
    let mine = records[before..]
        .iter()
        .filter(|(thread, _)| *thread == me)
        .map(|(_, line)| line.clone())
        .collect();
    (value, mine)
}

// Item 1 and 2: the first update of each reason on a connection is logged
// at INFO, once, with the facts that decided it: the update (codec, LC,
// each view's picture and rectangles, the destination) and the mode's
// (the output the graphics reset gave, the frame store, the surface's size
// and mapping, other surfaces, held rectangles, read-backs, the 4:4:4
// pictures on the GPU); the layout commands each once as the host sent
// them; the first update of a codec with its facts.
#[test]
fn the_first_update_of_each_reason_is_logged_once_with_its_facts() {
    let ((), lines) = logged(|| {
        let Some((mut three, mut server)) =
            opened_with(Render::Model, scaled(1, (0, 0), (W / 2, H / 2)))
        else {
            return;
        };
        let codec = Codec1Type::Avc444v2;
        for frame in 1..=3_u8 {
            let step = three.send(&server.uncompressed(&framed(
                u32::from(frame),
                vec![both_views(
                    codec,
                    &whole(),
                    2 * frame,
                    &whole(),
                    2 * frame + 1,
                )],
            )));
            assert!(on_cpu(&step.gpu) > 0, "frame {frame}: scaled");
        }
        three.send(&server.uncompressed(&framed(4, vec![scaled(1, (0, 0), (W, H))])));
        let step = three.send(&server.uncompressed(&framed(5, vec![too_many_rects(codec, 9)])));
        assert!(on_cpu(&step.gpu) > 0, "too many rectangles");
    });
    let lines: Vec<&String> = lines
        .iter()
        .filter(|line| line.starts_with("Graphics:") || line.starts_with("H.264 update"))
        .collect();
    for line in &lines {
        eprintln!("{line}");
    }
    let scaled_reason = "H.264 update converted on the CPU, the first for this reason on the \
                         connection: surface mapped scaled (";
    let count = |prefix: &str| lines.iter().filter(|line| line.starts_with(prefix)).count();
    assert_eq!(count(scaled_reason), 1, "logged once: {lines:#?}");
    let line = lines
        .iter()
        .find(|line| line.starts_with(scaled_reason))
        .expect("logged");
    for fact in [
        "Avc444v2 LC 0 to a surface of 64x64, destination (0, 0)-(64, 64)",
        "main view planes 64x64",
        "1 region rectangles within (0, 0)-(64, 64)",
        "output 64x64 from the graphics reset",
        "frame store 64x64",
        "surface 1: 64x64, mapped scaled to 32x32 at (0, 0)",
        "no other surface on the output",
        "held rectangles 0 of the surface, 0 of the output",
        "read-backs 0",
        "on the GPU",
    ] {
        assert!(line.contains(fact), "{fact:?} in {line}");
    }
    assert_eq!(
        count(
            "H.264 update converted on the CPU, the first for this reason on the connection: \
             too many region rectangles ("
        ),
        1,
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line
                .contains("surface 1 mapped scaled to the output at (0, 0), target 32x32")),
        "{lines:#?}"
    );
    // The tap on the CPU logs these too: two of each.
    assert_eq!(
        count("Graphics: graphics reset to 64x64 with 0 monitors"),
        2
    );
    assert_eq!(count("Graphics: surface 1 created: 64x64"), 2);
    assert_eq!(
        count("Graphics: the first Avc444v2 update: Avc444v2 LC 0"),
        2
    );
}

// Candidate (b), the channel started again (a reactivation): until the host
// resets the graphics, the output's size is not known, so an update takes
// the CPU mode ("no output size from a graphics reset yet") rather than be
// placed on the size of the reset before.
#[test]
fn a_channel_started_again_sends_nothing_to_the_gpu_before_a_graphics_reset() {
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
    three.start();
    three.send(&server.uncompressed(&[confirm(&with_avc444())]));
    let mut pdus = vec![create_surface_pdu(W, H), map_surface_pdu()];
    pdus.extend(framed(2, vec![both_views(codec, &whole(), 3, &whole(), 4)]));
    let step = three.send(&server.uncompressed(&pdus));
    declined(&three, &step, "no output size from a graphics reset yet");
    let mut pdus = vec![reset_pdu(W, H), create_surface_pdu(W, H), map_surface_pdu()];
    pdus.extend(framed(3, vec![both_views(codec, &whole(), 5, &whole(), 6)]));
    on_gpu(&three.send(&server.uncompressed(&pdus)), "after the reset");
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&framed(4, vec![map_surface_pdu()])));
}

// Item 8: an AVC444 update that the frame store's full picture queue sends
// to the CPU takes its surface's 4:4:4 picture back; when every operation
// of the surface is in the store already, that is a read-back, which the
// session waits for and which counts toward the connection's 32. Counted
// apart for task 4.3 (the closing line names it), and logged once.
#[test]
fn a_full_queue_that_costs_a_read_back_is_counted() {
    use crate::renderer::shared_frame::MAX_QUEUED_PICTURES;
    let Some((mut three, mut server)) = opened_planes(Fake::planes(W, H), Render::Model) else {
        return;
    };
    let codec = Codec1Type::Avc444;
    // Surface 1 on the left of a wider output, its picture in the store.
    let mut pdus = vec![
        reset_pdu(2 * W, H),
        create_surface_pdu(W, H),
        map_surface_pdu(),
    ];
    pdus.extend([create(2, W, H), map(2, u32::from(W), 0)]);
    pdus.extend(framed(1, vec![both_views(codec, &whole(), 1, &whole(), 2)]));
    on_gpu(&three.send(&server.uncompressed(&pdus)), "surface 1");
    // One message: surface 2's updates fill the queue, then surface 1's.
    let mut pdus = Vec::new();
    let fill = MAX_QUEUED_PICTURES / 2;
    for n in 0..fill {
        let n = u8::try_from(n).expect("a few");
        pdus.extend(framed(
            u32::from(n) + 2,
            vec![super::avc444_tests::avc444_to(
                2,
                codec,
                super::avc444_tests::both(
                    &whole(),
                    &super::avc420_tests::unit(2 * n + 10),
                    &whole(),
                    &super::avc420_tests::unit(2 * n + 11),
                ),
            )],
        ));
    }
    pdus.extend(framed(99, vec![luma_only(codec, &[rect(0, 0, 8, 8)], 90)]));
    let ((), lines) = logged(|| {
        let step = three.send(&server.uncompressed(&pdus));
        assert!(
            on_cpu(&step.gpu) > 0,
            "past the queue's bound: the CPU mode"
        );
    });
    let counts = three.policy().h264_counts();
    assert_eq!(counts.full_queue_read_backs(), 1, "{lines:#?}");
    assert!(counts.read_backs() >= 1);
    assert!(
        reason(&three).contains("the frame store's picture queue is full"),
        "{:?}",
        reason(&three)
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("The frame store's picture queue was full"))
            .count(),
        1,
        "{lines:#?}"
    );
    three.leave_gpu();
    three.assert_surfaces_equal(&server.uncompressed(&framed(
        100,
        vec![map_surface_pdu(), map(2, u32::from(W), 0)],
    )));
}

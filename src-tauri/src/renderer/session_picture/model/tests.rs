//! The model's own rules, on the CPU: which source each pixel shows.

use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;

use super::*;
use crate::renderer::picture::SurfaceRect;
use crate::renderer::session_picture::testing::{
    Download, FakeSurface, Step, Writer, i420, nv12, op, output_rect, output_region, pattern_pixel,
    surface_op, surface_rect,
};
use crate::renderer::shared_frame::{LostPixels, Recorded};

const W: u32 = 12;
const H: u32 = 8;

fn pixel(model: &PictureModel, x: u32, y: u32) -> [u8; 4] {
    let at = model.at(x, y);
    model.rgba()[at..at + 4].try_into().expect("four bytes")
}

/// Pixel (`x`, `y`) of `frame` as upstream converts it.
fn picture_pixel(frame: &YuvFrame, x: u32, y: u32) -> [u8; 4] {
    let rgba = upstream_rgba(frame).expect("valid planes");
    let at = ((y * frame.width + x) * 4) as usize;
    rgba[at..at + 4].try_into().expect("four bytes")
}

/// A store of `W` x `H` filled by the CPU with seed 1, its damage taken by
/// the shared texture, and a writer for it.
fn shown_store() -> (Arc<SharedFrame>, Writer) {
    let store = SharedFrame::new(W, H);
    let mut writer = Writer::new(W, H);
    writer.section(&[&store], vec![Step::Rgba(output_rect(0, 0, W, H), 1)]);
    let _ = store.take_damage_received();
    (store, writer)
}

fn started(session: &ModelSession) -> &PictureModel {
    session
        .picture()
        .expect("the first picture started the model")
}

#[test]
fn a_store_without_pictures_is_left_alone() {
    let (store, mut writer) = shown_store();
    writer.section(&[&store], vec![Step::Rgba(output_rect(1, 1, 3, 3), 2)]);
    let mut session = ModelSession::default();
    session.take(&store).expect("nothing to refuse");
    assert!(session.picture().is_none());
    assert!(
        store.has_pending_damage(),
        "the shared texture's damage stays"
    );
}

#[test]
fn pictures_are_drawn_then_damage_outside_the_held_region() {
    let (store, mut writer) = shown_store();
    let frame = i420(5, 4, 1);
    writer.section(
        &[&store],
        vec![
            Step::Picture(op(frame.clone(), (2, 1), &[surface_rect(0, 0, 4, 3)])),
            Step::Rgba(output_rect(9, 0, 12, 8), 2),
        ],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("an AVC420 picture");
    let model = started(&session);
    assert_eq!(model.size(), (W, H));
    for y in 1..4 {
        for x in 2..6 {
            assert_eq!(pixel(model, x, y), picture_pixel(&frame, x - 2, y - 1));
        }
    }
    assert_eq!(
        pixel(model, 6, 1),
        pattern_pixel(6, 1, 1),
        "outside the rect"
    );
    assert_eq!(
        pixel(model, 10, 5),
        pattern_pixel(10, 5, 2),
        "this take's damage"
    );
    assert_eq!(
        pixel(model, 0, 7),
        pattern_pixel(0, 7, 1),
        "the whole frame"
    );
}

#[test]
fn damage_inside_the_held_region_is_not_uploaded() {
    let (store, mut writer) = shown_store();
    let frame = i420(4, 4, 2);
    writer.section(
        &[&store],
        vec![Step::Picture(op(
            frame.clone(),
            (4, 2),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("an AVC420 picture");
    // Two writes at opposite corners: their damage box covers the picture,
    // whose pixels in the store are older RGBA.
    writer.section(
        &[&store],
        vec![
            Step::Rgba(output_rect(0, 0, 2, 2), 3),
            Step::Rgba(output_rect(10, 6, 12, 8), 3),
        ],
    );
    session.take(&store).expect("damage only");
    let model = started(&session);
    assert_eq!(pixel(model, 5, 3), picture_pixel(&frame, 1, 1), "held");
    assert_eq!(
        pixel(model, 3, 3),
        pattern_pixel(3, 3, 1),
        "in the box, not held"
    );
    assert_eq!(pixel(model, 1, 1), pattern_pixel(1, 1, 3));
    assert_eq!(pixel(model, 11, 7), pattern_pixel(11, 7, 3));
}

#[test]
fn a_later_picture_wins_where_pictures_overlap() {
    let (store, mut writer) = shown_store();
    let (first, second) = (i420(6, 6, 3), nv12(&i420(5, 5, 4)));
    writer.section(
        &[&store],
        vec![
            Step::Picture(op(first.clone(), (0, 0), &[surface_rect(0, 0, 6, 6)])),
            Step::Picture(op(second.clone(), (3, 2), &[surface_rect(0, 0, 5, 5)])),
        ],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("AVC420 pictures");
    let model = started(&session);
    assert_eq!(pixel(model, 1, 1), picture_pixel(&first, 1, 1));
    assert_eq!(
        pixel(model, 4, 3),
        picture_pixel(&second, 1, 1),
        "the later one"
    );
    assert_eq!(pixel(model, 7, 6), picture_pixel(&second, 4, 4));
}

#[test]
fn rgba_written_over_a_picture_shows_and_later_damage_keeps_it() {
    let (store, mut writer) = shown_store();
    let frame = i420(8, 6, 5);
    writer.section(
        &[&store],
        vec![Step::Picture(op(
            frame.clone(),
            (0, 0),
            &[surface_rect(0, 0, 8, 6)],
        ))],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("an AVC420 picture");
    // The CPU takes an area back: the held region shrinks.
    writer.section(&[&store], vec![Step::Rgba(output_rect(2, 2, 4, 4), 6)]);
    session.take(&store).expect("damage only");
    writer.section(&[&store], vec![Step::Rgba(output_rect(10, 7, 11, 8), 7)]);
    session.take(&store).expect("damage only");
    let model = started(&session);
    assert_eq!(pixel(model, 3, 3), pattern_pixel(3, 3, 6), "shown again");
    assert_eq!(
        pixel(model, 5, 3),
        picture_pixel(&frame, 5, 3),
        "still held"
    );
    assert_eq!(pixel(model, 10, 7), pattern_pixel(10, 7, 7));
}

/// The first take draws its pictures before the whole frame: a picture's
/// pixel the CPU wrote again, whose damage went to the shared texture, shows
/// the CPU's value.
#[test]
fn the_first_take_lets_newer_rgba_win_over_an_older_picture() {
    let (store, mut writer) = shown_store();
    let frame = i420(6, 6, 8);
    writer.section(
        &[&store],
        vec![Step::Picture(op(
            frame.clone(),
            (0, 0),
            &[surface_rect(0, 0, 6, 6)],
        ))],
    );
    let _ = store.take_damage_received();
    writer.section(&[&store], vec![Step::Rgba(output_rect(1, 1, 3, 3), 9)]);
    let _ = store.take_damage_received();
    let mut session = ModelSession::default();
    session.take(&store).expect("an AVC420 picture");
    let model = started(&session);
    assert_eq!(pixel(model, 2, 2), pattern_pixel(2, 2, 9));
    assert_eq!(pixel(model, 4, 4), picture_pixel(&frame, 4, 4));
}

#[test]
fn a_resize_replaces_the_picture_and_later_pictures_draw_on_it() {
    let (store, mut writer) = shown_store();
    writer.section(
        &[&store],
        vec![Step::Picture(op(
            i420(4, 4, 1),
            (0, 0),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("an AVC420 picture");
    writer.resize(&[&store], 7, 9, 10);
    let frame = i420(3, 3, 11);
    writer.section(
        &[&store],
        vec![Step::Picture(op(
            frame.clone(),
            (4, 6),
            &[surface_rect(0, 0, 3, 3)],
        ))],
    );
    session.take(&store).expect("a resize and a picture");
    let model = started(&session);
    assert_eq!(model.size(), (7, 9));
    assert_eq!(pixel(model, 0, 0), pattern_pixel(0, 0, 10), "the new frame");
    assert_eq!(pixel(model, 5, 7), picture_pixel(&frame, 1, 1));
}

#[test]
fn avc444_updates_paint_upstreams_four_four_four_picture() {
    use ironrdp_egfx::avc444::Avc444Layout;

    use crate::renderer::avc444::reference;
    use crate::renderer::picture::{Avc444Release, Avc444Start, SurfaceId};
    use crate::renderer::session_picture::testing::{avc444_op, avc444_view};

    let (store, mut writer) = shown_store();
    let (main, auxiliary) = (i420(16, 16, 2), i420(16, 16, 3));
    let surface = (10, 7);
    let main_rects = [surface_rect(1, 1, 9, 7)];
    let auxiliary_rects = [surface_rect(4, 0, 12, 3), surface_rect(1, 1, 9, 7)];
    writer.section(
        &[&store],
        vec![Step::Picture(avc444_op(
            1,
            surface,
            (2, 1),
            Avc444Start::New,
            Some(avc444_view(Picture::Planes(main.clone()), &main_rects)),
            Some((
                Avc444Layout::V2,
                avc444_view(Picture::Planes(auxiliary.clone()), &auxiliary_rects),
            )),
        ))],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("the model takes AVC444");
    let wire = |rects: &[SurfaceRect]| -> Vec<ExclusiveRectangle> {
        rects.iter().copied().map(wire_rect).collect()
    };
    let mut frame = Yuv444Frame::new(surface.0, surface.1);
    frame.apply_main_view(&upstream_view(&main).expect("planes"), &wire(&main_rects));
    frame.apply_auxiliary_view(
        Avc444Layout::V2,
        &upstream_view(&auxiliary).expect("planes"),
        &wire(&auxiliary_rects),
    );
    let model = started(&session);
    for y in 0..surface.1 {
        for x in 0..surface.0 {
            let painted = (1..9).contains(&x) && (1..7).contains(&y)
                || (4..10).contains(&x) && (0..3).contains(&y);
            let shown = pixel(model, u32::from(x) + 2, u32::from(y) + 1);
            let expected: [u8; 4] = if painted {
                let one = ExclusiveRectangle {
                    left: x,
                    top: y,
                    right: x + 1,
                    bottom: y + 1,
                };
                frame.to_rgba(&one).try_into().expect("one pixel")
            } else {
                pattern_pixel(u32::from(x) + 2, u32::from(y) + 1, 1)
            };
            assert_eq!(shown, expected, "({x}, {y})");
        }
    }
    assert_eq!(
        model
            .avc444_texels(SurfaceId(1))
            .map(|texels| texels.texels),
        Some(reference::texels(&frame))
    );

    // The end of the picture, then an update that keeps one: refused.
    writer.section(
        &[&store],
        vec![Step::Picture(PictureOp::Avc444Dropped(
            Avc444Release::Surfaces(vec![SurfaceId(1)]),
        ))],
    );
    session.take(&store).expect("an end");
    assert_eq!(started(&session).avc444_texels(SurfaceId(1)), None);
    writer.section(
        &[&store],
        vec![Step::Picture(avc444_op(
            1,
            surface,
            (2, 1),
            Avc444Start::Kept,
            Some(avc444_view(Picture::Planes(main), &main_rects)),
            None,
        ))],
    );
    assert_eq!(session.take(&store), Err(ModelError::Avc444(1)));
}

#[test]
fn damage_of_another_size_without_the_whole_frame_is_refused() {
    let (store, mut writer) = shown_store();
    writer.section(
        &[&store],
        vec![Step::Picture(op(
            i420(4, 4, 1),
            (0, 0),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("an AVC420 picture");
    let mut model = started(&session).clone();
    let update = Update {
        damage: Some(Damage {
            frame_width: W + 1,
            frame_height: H,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            full: false,
            data: vec![9; 4],
        }),
        received: None,
        pictures: Vec::new(),
        held: OutputRegion::default(),
    };
    assert_eq!(model.apply(&store, &update), Err(ModelError::PartialResize));
    assert_eq!(&model, started(&session));
}

/// A decoder's surface (task 7.1): the model stands for a layer whose import
/// fails, so it paints the surface's download, exactly as the same planes,
/// and records the failure in the store, which keeps the session's first
/// for good and says "first" once.
#[test]
fn a_surface_is_painted_from_its_download_and_recorded_once() {
    let (store, mut writer) = shown_store();
    let (planes_store, mut planes_writer) = shown_store();
    let (mut session, mut reference) = (ModelSession::default(), ModelSession::default());
    let mut downloads = Vec::new();
    let mut both = |pictures: &[(YuvFrame, (u32, u32), SurfaceRect)], rgba: OutputRect, seed| {
        let mut surfaces = Vec::new();
        let mut planes = Vec::new();
        for (frame, origin, rect) in pictures {
            let surface = FakeSurface::new(frame.clone());
            downloads.push(surface.downloads());
            surfaces.push(Step::Picture(surface_op(surface, *origin, &[*rect])));
            planes.push(Step::Picture(op(frame.clone(), *origin, &[*rect])));
        }
        surfaces.push(Step::Rgba(rgba, seed));
        planes.push(Step::Rgba(rgba, seed));
        writer.section(&[&store], surfaces);
        planes_writer.section(&[&planes_store], planes);
    };

    both(
        &[(nv12(&i420(5, 4, 1)), (2, 1), surface_rect(0, 0, 5, 4))],
        output_rect(6, 2, 8, 4),
        2,
    );
    session.take(&store).expect("a surface's download");
    reference.take(&planes_store).expect("planes");
    assert_eq!(started(&session), started(&reference), "the first take");
    assert_eq!(store.import_failure(), Some(ImportError::NoHandle));

    both(
        &[
            (nv12(&i420(7, 5, 3)), (4, 2), surface_rect(1, 1, 7, 5)),
            (i420(3, 3, 4), (0, 5), surface_rect(0, 0, 3, 3)),
        ],
        output_rect(5, 3, 7, 5),
        3,
    );
    session.take(&store).expect("two surfaces' downloads");
    reference.take(&planes_store).expect("planes");
    assert_eq!(started(&session), started(&reference), "the second take");
    assert_eq!(
        store.import_failure(),
        Some(ImportError::NoHandle),
        "it stays"
    );
    assert_eq!(
        store.record_import_failure(ImportError::NotSupported),
        Recorded::Again,
        "the first was had"
    );
    assert_eq!(store.take_lost_pixels(), None, "nothing lost");
    for count in &downloads {
        assert_eq!(count.load(AtomicOrdering::SeqCst), 1, "one download each");
    }
}

/// A surface whose download fails, or breaks its contract (another size),
/// is not painted, as on the render thread (task 7.1 review): its area keeps
/// what it showed, the store gets the lost pixels, and the model goes on
/// with the pictures after it.
#[test]
fn a_surface_that_is_not_drawn_is_lost_pixels_and_the_model_goes_on() {
    let (store, mut writer) = shown_store();
    let drawn = |seed| op(i420(3, 3, seed), (9, 0), &[surface_rect(0, 0, 3, 3)]);
    writer.section(&[&store], vec![Step::Picture(drawn(3))]);
    let mut session = ModelSession::default();
    session.take(&store).expect("AVC420");
    let failing = FakeSurface::new(i420(4, 4, 1)).with_download(Download::Fails);
    let resized =
        FakeSurface::new(nv12(&i420(4, 3, 2))).with_download(Download::Gives(nv12(&i420(2, 2, 2))));
    writer.section(
        &[&store],
        vec![
            Step::Picture(surface_op(failing, (0, 0), &[surface_rect(0, 0, 4, 4)])),
            Step::Picture(surface_op(resized, (6, 4), &[surface_rect(0, 0, 4, 3)])),
            Step::Picture(drawn(4)),
        ],
    );
    // What the session showed, with only the picture after the lost ones.
    let mut expected = started(&session).clone();
    let reference_store = SharedFrame::new(W, H);
    Writer::new(W, H).section(&[&reference_store], vec![Step::Picture(drawn(4))]);
    expected
        .apply(&reference_store, &reference_store.take_update())
        .expect("planes");
    session.take(&store).expect("lost pixels are no error");
    assert_eq!(
        started(&session),
        &expected,
        "the lost areas keep what they showed; the picture after them is drawn"
    );
    assert_eq!(
        store.take_lost_pixels(),
        Some(LostPixels {
            around: output_rect(0, 0, 10, 7),
            pictures: 2,
        })
    );
    assert_eq!(store.import_failure(), Some(ImportError::NoHandle));
}

/// A surface that reaches no pixel of the frame is left alone, as on the
/// render thread (task 7.1 review): no download, nothing recorded.
#[test]
fn a_surface_that_reaches_no_pixel_is_left_alone() {
    let (store, mut writer) = shown_store();
    let beyond = FakeSurface::new(i420(4, 4, 1));
    let downloads = beyond.downloads();
    writer.section(
        &[&store],
        vec![
            Step::Picture(op(i420(2, 2, 2), (0, 0), &[surface_rect(0, 0, 2, 2)])),
            Step::Picture(surface_op(beyond, (W, 0), &[surface_rect(0, 0, 4, 4)])),
        ],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("AVC420");
    assert_eq!(downloads.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(store.import_failure(), None);
    assert_eq!(store.take_lost_pixels(), None);
}

/// The render side keeps serving after lost pixels: a read-back of their
/// area gives what it kept, so the tap pays those pixels back, and the host
/// asked by the lost report draws them again.
#[test]
fn a_read_back_of_lost_pixels_gives_what_the_area_kept() {
    let store = SharedFrame::new(W, H);
    let server = ModelServer::start(&store);
    let mut writer = Writer::new(W, H);
    // RGBA, and a picture elsewhere that starts the session's picture.
    writer.section(
        &[&store],
        vec![
            Step::Rgba(output_rect(0, 0, W, H), 1),
            Step::Picture(op(i420(2, 2, 1), (10, 6), &[surface_rect(0, 0, 2, 2)])),
        ],
    );
    // A read-back is served after the update before it: the model took the
    // first section on its own before the next is written.
    store
        .read_back(
            &output_region(&[output_rect(0, 0, 1, 1)]),
            Duration::from_secs(30),
        )
        .expect("served");
    let failing = FakeSurface::new(i420(4, 4, 2)).with_download(Download::Fails);
    writer.section(
        &[&store],
        vec![Step::Picture(surface_op(
            failing,
            (1, 1),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let answer = store
        .read_back(
            &output_region(&[output_rect(1, 1, 5, 5)]),
            Duration::from_secs(30),
        )
        .expect("served");
    let kept: Vec<u8> = (1..5)
        .flat_map(|y| (1..5).flat_map(move |x| pattern_pixel(x, y, 1)))
        .collect();
    assert_eq!(
        answer
            .into_iter()
            .flat_map(|part| part.rgba)
            .collect::<Vec<_>>(),
        kept
    );
    assert!(store.take_lost_pixels().is_some());
    server.stop().expect("the model goes on");
}

#[test]
fn the_pixels_of_a_rectangle_as_shown() {
    let (store, mut writer) = shown_store();
    let frame = i420(4, 4, 12);
    writer.section(
        &[&store],
        vec![Step::Picture(op(
            frame.clone(),
            (1, 1),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let mut session = ModelSession::default();
    session.take(&store).expect("an AVC420 picture");
    let model = started(&session);
    let pixels = model.pixels(output_rect(0, 1, 3, 3)).expect("inside");
    let expected: Vec<u8> = [
        pattern_pixel(0, 1, 1),
        picture_pixel(&frame, 0, 0),
        picture_pixel(&frame, 1, 0),
        pattern_pixel(0, 2, 1),
        picture_pixel(&frame, 0, 1),
        picture_pixel(&frame, 1, 1),
    ]
    .concat();
    assert_eq!(pixels, expected);
    assert_eq!(
        model.pixels(output_rect(10, 6, 13, 8)),
        None,
        "beyond the frame"
    );
}

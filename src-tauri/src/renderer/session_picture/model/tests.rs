//! The model's own rules, on the CPU: which source each pixel shows.

use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;

use super::*;
use crate::renderer::picture::SurfaceRect;
use crate::renderer::session_picture::testing::{
    Download, FakeSurface, Step, Writer, i420, nv12, op, output_rect, output_region, pattern_pixel,
    surface_op, surface_rect,
};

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
fn avc444_views_are_refused_and_nothing_is_drawn() {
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
    let before = started(&session).clone();
    for view in [
        View::Avc444Main,
        View::Avc444Auxiliary(ironrdp_egfx::avc444::Avc444Layout::V1),
    ] {
        let mut avc444 = op(i420(4, 4, 2), (4, 0), &[surface_rect(0, 0, 4, 4)]);
        avc444.view = view;
        writer.section(
            &[&store],
            vec![
                Step::Picture(op(i420(4, 4, 3), (0, 4), &[surface_rect(0, 0, 4, 4)])),
                Step::Picture(avc444),
            ],
        );
        assert_eq!(session.take(&store), Err(ModelError::View(view)));
        assert_eq!(started(&session), &before, "nothing drawn");
    }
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
/// and reports the failure to the store, which files the session's first
/// only.
#[test]
fn a_surface_is_painted_from_its_download_and_reported_once() {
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
    assert_eq!(store.take_import_failure(), Some(ImportError::NoHandle));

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
    assert_eq!(store.take_import_failure(), None, "reported once");
    for count in &downloads {
        assert_eq!(count.load(AtomicOrdering::SeqCst), 1, "one download each");
    }
}

/// A surface whose download fails too is refused after its import failure
/// was reported, as the GPU picture refuses it; nothing is painted.
#[test]
fn a_surface_neither_imported_nor_downloaded_is_refused() {
    let (store, mut writer) = shown_store();
    let failing = FakeSurface::new(i420(4, 4, 1)).with_download(Download::Fails);
    writer.section(
        &[&store],
        vec![Step::Picture(surface_op(
            failing,
            (0, 0),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let mut session = ModelSession::default();
    assert_eq!(
        session.take(&store),
        Err(ModelError::Download(
            "the decoder's picture was not downloaded: failure forced by a test".into()
        ))
    );
    assert!(session.picture().is_none());
    assert_eq!(store.take_import_failure(), Some(ImportError::NoHandle));
}

/// The render side of a session that refuses a surface ends as a failed
/// layer does: the session's read-back is answered with "no renderer", the
/// answer on which the tap asks the host for the pixels again (task 3.8).
#[test]
fn after_a_refused_surface_a_read_back_finds_no_renderer() {
    let store = SharedFrame::new(W, H);
    let server = ModelServer::start(&store);
    let failing = FakeSurface::new(i420(4, 4, 1)).with_download(Download::Fails);
    Writer::new(W, H).section(
        &[&store],
        vec![Step::Picture(surface_op(
            failing,
            (0, 0),
            &[surface_rect(0, 0, 4, 4)],
        ))],
    );
    let answer = store.read_back(
        &output_region(&[output_rect(0, 0, 4, 4)]),
        Duration::from_secs(30),
    );
    assert!(
        matches!(answer, Err(ReadBackError::NoRenderer)),
        "{answer:?}"
    );
    assert!(matches!(server.stop(), Err(ModelError::Download(_))));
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

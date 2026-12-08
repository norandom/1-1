//! The model as the render thread's stand-in for read-backs (task 3.5): the
//! session's `SharedFrame::read_back` answered without a GPU, as the tap's
//! differential test (task 3.7) uses it.

use std::time::Instant;

use super::*;
use crate::renderer::session_picture::testing::{
    STRESS_SIZE, Step, Writer, assert_read_back, i420, nv12, op, output_rect, output_region,
    stress, surface_rect,
};

/// A wait no test expects to reach.
const LONG: Duration = Duration::from_secs(30);

/// Scheduling slack on a loaded test machine; far below `LONG`.
const MARGIN: Duration = Duration::from_millis(1500);

const W: u32 = 40;
const H: u32 = 30;

/// A store with RGBA and AVC420 pictures served by the stand-in, the
/// pictures of a second section still queued.
fn queued() -> (Arc<SharedFrame>, ModelServer) {
    let store = SharedFrame::new(W, H);
    let mut writer = Writer::new(W, H);
    writer.section(
        &[&store],
        vec![
            Step::Rgba(output_rect(0, 0, W, H), 1),
            Step::Picture(op(i420(17, 13, 1), (4, 3), &[surface_rect(0, 0, 17, 13)])),
        ],
    );
    let server = ModelServer::start(&store);
    // The stand-in took the first section; the second may wait in the
    // queue when the read-back comes.
    writer.section(
        &[&store],
        vec![
            Step::Picture(op(i420(21, 11, 2), (15, 10), &[surface_rect(2, 1, 21, 11)])),
            Step::Rgba(output_rect(16, 12, 20, 14), 5),
            Step::Picture(op(
                nv12(&i420(9, 25, 3)),
                (31, 2),
                &[surface_rect(0, 0, 9, 25)],
            )),
        ],
    );
    (store, server)
}

#[test]
fn the_stand_in_answers_with_the_models_pixels_after_queued_pictures() {
    let (store, server) = queued();
    let asked = [
        output_rect(0, 0, 1, 1),
        output_rect(39, 29, 40, 30),
        output_rect(0, 0, 40, 2),
        output_rect(14, 9, 25, 16),
        output_rect(20, 12, 33, 20),
        output_rect(35, 25, 50, 40),
        output_rect(5, 5, 5, 9),
    ];
    let first = store
        .read_back(&output_region(&asked), LONG)
        .expect("served");
    assert!(
        !store.has_queued_pictures() && !store.has_pending_damage(),
        "the update was applied first"
    );
    let again = store
        .read_back(&output_region(&asked), LONG)
        .expect("served again");
    let whole = [output_rect(0, 0, W, H)];
    let all = store
        .read_back(&output_region(&whole), LONG)
        .expect("the whole frame");
    let one = [output_rect(39, 0, 40, 1)];
    let corner = store
        .read_back(&output_region(&one), LONG)
        .expect("one pixel");
    let model = server.stop().expect("the model takes every update");
    let picture = model.picture().expect("started");
    assert_read_back(&first, &asked, (W, H), picture.rgba(), "first");
    assert_eq!(again, first, "nothing new: the same pixels");
    assert_read_back(&all, &whole, (W, H), picture.rgba(), "whole");
    assert_read_back(&corner, &one, (W, H), picture.rgba(), "one pixel");
}

/// One pass of the model, as one pass of the render thread: the read-back
/// filed while pictures and RGBA wait in the queue is answered after them.
#[test]
fn a_model_pass_answers_after_the_queued_update() {
    let store = SharedFrame::new(W, H);
    let wake = Arc::new(Wake::default());
    store.set_wake(Arc::clone(&wake));
    let mut writer = Writer::new(W, H);
    let mut model = ModelSession::default();
    writer.section(
        &[&store],
        vec![
            Step::Rgba(output_rect(0, 0, W, H), 1),
            Step::Picture(op(i420(17, 13, 1), (4, 3), &[surface_rect(0, 0, 17, 13)])),
        ],
    );
    model.take(&store).expect("an AVC420 picture");
    writer.section(
        &[&store],
        vec![
            Step::Picture(op(i420(21, 11, 2), (15, 10), &[surface_rect(2, 1, 21, 11)])),
            Step::Rgba(output_rect(16, 12, 20, 14), 5),
        ],
    );
    let asked = [output_rect(10, 8, 40, 20), output_rect(0, 0, 3, 3)];
    let seen = wake.wait(u64::MAX, Duration::ZERO);
    let reader = {
        let store = Arc::clone(&store);
        thread::spawn(move || store.read_back(&output_region(&asked), LONG))
    };
    assert_ne!(wake.wait(seen, LONG), seen, "the read-back was filed");
    assert!(store.has_queued_pictures() && store.has_pending_damage());
    model.take(&store).expect("AVC420 pictures");
    let answer = reader
        .join()
        .expect("the reader does not panic")
        .expect("served");
    assert!(!store.has_queued_pictures() && !store.has_pending_damage());
    let picture = model.picture().expect("started");
    assert_read_back(&answer, &asked, (W, H), picture.rgba(), "after the queue");
}

#[test]
fn the_stand_in_answers_no_picture_for_a_session_without_pictures() {
    let store = SharedFrame::new(8, 8);
    Writer::new(8, 8).section(&[&store], vec![Step::Rgba(output_rect(0, 0, 8, 8), 1)]);
    let server = ModelServer::start(&store);
    let start = Instant::now();
    let answer = store.read_back(&output_region(&[output_rect(0, 0, 4, 4)]), LONG);
    assert_eq!(answer, Err(ReadBackError::NoPicture));
    assert!(start.elapsed() < MARGIN);
    assert!(
        store.has_pending_damage(),
        "the shared texture's damage is left alone"
    );
    drop(server);
}

#[test]
fn after_the_stand_in_stops_read_backs_fail_at_once() {
    let (store, server) = queued();
    server.stop().expect("the model takes every update");
    let start = Instant::now();
    let answer = store.read_back(&output_region(&[output_rect(0, 0, 4, 4)]), LONG);
    assert_eq!(answer, Err(ReadBackError::NoRenderer));
    assert!(start.elapsed() < MARGIN);
}

/// An update the model refuses ends the stand-in as it ends the layer: the
/// read-back taken with it answers that nothing renders.
#[test]
fn a_refused_update_answers_no_renderer() {
    let store = SharedFrame::new(8, 8);
    let wake = Arc::new(Wake::default());
    store.set_wake(Arc::clone(&wake));
    // An AVC444 update that keeps a 4:4:4 picture nobody made.
    let avc444 = crate::renderer::session_picture::testing::avc444_op(
        1,
        (4, 4),
        (0, 0),
        crate::renderer::picture::Avc444Start::Kept,
        Some(crate::renderer::session_picture::testing::avc444_view(
            Picture::Planes(i420(4, 4, 1)),
            &[surface_rect(0, 0, 4, 4)],
        )),
        None,
    );
    Writer::new(8, 8).section(&[&store], vec![Step::Picture(avc444)]);
    // Filed before the stand-in starts, so its first take carries both.
    let seen = wake.wait(u64::MAX, Duration::ZERO);
    let reader = {
        let store = Arc::clone(&store);
        thread::spawn(move || {
            let start = Instant::now();
            let answer = store.read_back(&output_region(&[output_rect(0, 0, 4, 4)]), LONG);
            (answer, start.elapsed())
        })
    };
    assert_ne!(wake.wait(seen, LONG), seen, "the read-back was filed");
    let server = ModelServer::start(&store);
    let (answer, took) = reader.join().expect("the reader does not panic");
    assert_eq!(answer, Err(ReadBackError::NoRenderer));
    assert!(took < MARGIN, "{took:?}");
    assert_eq!(server.stop().err(), Some(ModelError::Avc444(1)));
}

/// The stand-in serves while a writer pushes pictures and damage and a
/// reader reads back; [`stress`] says what is asserted.
#[test]
fn read_backs_under_concurrent_writes_show_a_prefix_of_the_sections() {
    let store = SharedFrame::new(STRESS_SIZE.0, STRESS_SIZE.1);
    let server = ModelServer::start(&store);
    let reads = stress(&store, 120, 40, |finished| {
        while !finished() {
            thread::sleep(Duration::from_millis(1));
        }
    });
    assert_eq!(reads, 40);
    server.stop().expect("the model takes every update");
}

//! The read-back protocol between the session and the render side, without
//! a GPU: the test thread plays the render side through `take_read_back`
//! and `answer`, or ends it. Every wait the tests do not expect to reach is
//! long, and every failure is checked to come within its bound.

use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::*;
use crate::renderer::display_path::{DisplayPathState, Path, Reason};
use crate::renderer::native_layer::Wake;
use crate::renderer::session_picture::testing::{output_rect, output_region};

/// A wait no test expects to reach.
const LONG: Duration = Duration::from_secs(30);

/// Scheduling slack on a loaded test machine; far below `LONG`.
const MARGIN: Duration = Duration::from_millis(1500);

/// What a read-back on another thread gave, and how long it took.
type Outcome = (ReadBackAnswer, Duration);

fn generation(wake: &Wake) -> u64 {
    // Returns at once: the generation is never `u64::MAX` here.
    wake.wait(u64::MAX, Duration::ZERO)
}

/// A store with a wake of its own, as a store the layer registered.
fn rung_store(width: u32, height: u32) -> (Arc<SharedFrame>, Arc<Wake>) {
    let store = SharedFrame::new(width, height);
    let wake = Arc::new(Wake::default());
    store.set_wake(Arc::clone(&wake));
    (store, wake)
}

fn timed(store: &SharedFrame, region: &OutputRegion, wait: Duration) -> Outcome {
    let start = Instant::now();
    let answer = store.read_back(region, wait);
    (answer, start.elapsed())
}

/// Starts a read-back on a thread, as the session does, and returns once it
/// is filed: the store rang `wake`.
fn filed(
    store: &Arc<SharedFrame>,
    wake: &Wake,
    region: OutputRegion,
    wait: Duration,
) -> JoinHandle<Outcome> {
    let seen = generation(wake);
    let reader = {
        let store = Arc::clone(store);
        thread::spawn(move || timed(&store, &region, wait))
    };
    assert_ne!(wake.wait(seen, LONG), seen, "the read-back was filed");
    reader
}

fn joined(reader: JoinHandle<Outcome>) -> Outcome {
    reader.join().expect("the reader does not panic")
}

/// An answer for `rects` whose every byte is `value`.
fn filled(rects: &[OutputRect], value: u8) -> ReadBackAnswer {
    Ok(rects
        .iter()
        .map(|&rect| RectPixels {
            rect,
            rgba: vec![value; rect.width() as usize * rect.height() as usize * 4],
        })
        .collect())
}

fn first_byte(answer: &ReadBackAnswer) -> u8 {
    answer.as_ref().expect("pixels")[0].rgba[0]
}

/// The slot's answer of pixels `answer`.
fn given(answer: ReadBackAnswer) -> Answer {
    answer.map(Given::Pixels)
}

/// The first byte of the pixels the slot answered.
fn first_given_byte(answer: &Answer) -> u8 {
    match answer {
        Ok(Given::Pixels(pixels)) => pixels[0].rgba[0],
        other => panic!("pixels expected: {other:?}"),
    }
}

fn no_renderer(answer: Option<Answer>) -> bool {
    matches!(answer, Some(Err(ReadBackError::NoRenderer)))
}

// --- The slot ---

#[test]
fn the_slot_hands_each_answer_to_its_own_request_only() {
    let rects = vec![output_rect(0, 0, 1, 1)];
    let pixels = || Asked::Pixels(rects.clone());
    let mut slot = ReadBackSlot::default();
    assert!(slot.is_free());
    assert!(slot.take().is_none(), "nothing filed");

    let first = slot.file(pixels());
    assert!(!slot.is_free());
    assert!(
        !slot.answer(first, given(filled(&rects, 1))),
        "not taken yet"
    );
    let (taken, taken_asked) = slot.take().expect("filed");
    assert_eq!((taken, taken_asked), (first, pixels()));
    assert!(slot.take().is_none(), "taken once");
    assert!(slot.collect(first).is_none(), "not answered yet");
    assert!(slot.answer(first, given(filled(&rects, 1))));
    assert!(
        !slot.answer(first, given(filled(&rects, 2))),
        "answered once"
    );
    assert_eq!(slot.collect(first).map(|a| first_given_byte(&a)), Some(1));
    assert!(slot.is_free());

    // Withdrawn while filed: never served.
    let second = slot.file(pixels());
    assert_ne!(second, first, "ids are not reused");
    slot.withdraw(second);
    assert!(slot.is_free() && slot.take().is_none());

    // Withdrawn while served: the late answer is dropped, and it does not
    // reach the next request either, filed or served.
    let third = slot.file(pixels());
    let _ = slot.take();
    slot.withdraw(third);
    let fourth = slot.file(pixels());
    assert!(!slot.answer(third, given(filled(&rects, 3))));
    let _ = slot.take();
    assert!(!slot.answer(third, given(filled(&rects, 3))));
    assert!(slot.collect(third).is_none());
    assert!(slot.answer(fourth, given(filled(&rects, 4))));
    slot.withdraw(fourth);
    assert_eq!(
        slot.collect(fourth).map(|a| first_given_byte(&a)),
        Some(4),
        "an answered request is not withdrawn"
    );

    // Ended: what is filed or served answers that nothing renders.
    let fifth = slot.file(pixels());
    assert!(slot.end());
    assert!(no_renderer(slot.collect(fifth)));
    let sixth = slot.file(Asked::Avc444(SurfaceId(3)));
    let (_, asked) = slot.take().expect("filed");
    assert_eq!(asked, Asked::Avc444(SurfaceId(3)));
    assert!(slot.end());
    assert!(!slot.end(), "nothing left to end");
    assert!(no_renderer(slot.collect(sixth)));
}

// A read-back of a 4:4:4 picture (task 4.2) takes the same slot: filed,
// taken by the render side, which sees the surface and no rectangles, and
// answered in kind; a request of pixels is not answered with texels.
#[test]
fn a_read_back_of_a_four_four_four_picture_gets_its_texels() {
    let (store, wake) = rung_store(8, 6);
    let seen = generation(&wake);
    let reader = {
        let store = Arc::clone(&store);
        thread::spawn(move || store.read_back_avc444(SurfaceId(5), LONG))
    };
    assert_ne!(wake.wait(seen, LONG), seen, "the read-back was filed");
    let request = store.take_read_back().expect("filed");
    assert_eq!(request.avc444_surface(), Some(SurfaceId(5)));
    assert!(request.rects().is_empty());
    let texels = Avc444Texels {
        surface: (3, 2),
        texels: vec![9; 16 * 16 * 4],
    };
    request.answer_avc444(Ok(texels.clone()));
    assert_eq!(reader.join().expect("no panic"), Ok(texels));

    // The render side failing it: the waiter gets the reason.
    let seen = generation(&wake);
    let reader = {
        let store = Arc::clone(&store);
        thread::spawn(move || store.read_back_avc444(SurfaceId(5), LONG))
    };
    assert_ne!(wake.wait(seen, LONG), seen, "filed");
    let request = store.take_read_back().expect("filed");
    request.answer_avc444(Err(ReadBackError::NoPicture));
    assert_eq!(
        reader.join().expect("no panic"),
        Err(ReadBackError::NoPicture)
    );

    // Dropped unanswered: nothing renders.
    let seen = generation(&wake);
    let reader = {
        let store = Arc::clone(&store);
        thread::spawn(move || store.read_back_avc444(SurfaceId(5), LONG))
    };
    assert_ne!(wake.wait(seen, LONG), seen, "filed");
    drop(store.take_read_back().expect("filed"));
    assert_eq!(
        reader.join().expect("no panic"),
        Err(ReadBackError::NoRenderer)
    );
}

// --- Served ---

#[test]
fn a_filed_read_back_gets_the_answer_of_the_render_side() {
    let (store, wake) = rung_store(8, 6);
    let asked = [output_rect(1, 1, 3, 2), output_rect(6, 4, 12, 9)];
    let reader = filed(&store, &wake, output_region(&asked), LONG);

    let request = store.take_read_back().expect("filed");
    let mut rects = request.rects().to_vec();
    rects.sort_by_key(|rect| (rect.top(), rect.left()));
    assert_eq!(
        rects,
        [output_rect(1, 1, 3, 2), output_rect(6, 4, 8, 6)],
        "clipped to the frame"
    );
    assert!(store.take_read_back().is_none(), "taken once");
    let answer = filled(request.rects(), 7);
    request.answer(answer.clone());

    let (got, _) = joined(reader);
    assert_eq!(got, answer);
    assert!(store.take_read_back().is_none(), "the slot is free again");
    let reader = filed(&store, &wake, output_region(&asked), LONG);
    let request = store.take_read_back().expect("a second request");
    let answer = filled(request.rects(), 8);
    request.answer(answer.clone());
    assert_eq!(joined(reader).0, answer);
}

#[test]
fn a_region_outside_the_frame_is_answered_at_once_without_a_render_thread() {
    // No wake: nothing could serve a request.
    let store = SharedFrame::new(8, 6);
    for region in [
        output_region(&[]),
        output_region(&[output_rect(8, 0, 20, 6), output_rect(0, 6, 8, 9)]),
    ] {
        let (answer, took) = timed(&store, &region, LONG);
        assert_eq!(answer, Ok(Vec::new()));
        assert!(took < MARGIN, "{took:?}");
    }
}

#[test]
fn an_unbounded_wait_is_served_like_any_other() {
    let (store, wake) = rung_store(4, 4);
    let reader = filed(
        &store,
        &wake,
        output_region(&[output_rect(0, 0, 4, 4)]),
        Duration::MAX,
    );
    let request = store.take_read_back().expect("filed");
    let answer = filled(request.rects(), 5);
    request.answer(answer.clone());
    assert_eq!(joined(reader).0, answer);
}

#[test]
fn read_backs_from_two_threads_are_served_one_after_another() {
    let (store, wake) = rung_store(4, 4);
    let region = || output_region(&[output_rect(0, 0, 2, 2)]);
    let first = filed(&store, &wake, region(), LONG);
    let after_first = generation(&wake);
    let second = {
        let store = Arc::clone(&store);
        let region = region();
        thread::spawn(move || timed(&store, &region, LONG))
    };

    let request = store.take_read_back().expect("the first request");
    assert!(
        store.take_read_back().is_none(),
        "the second waits for the slot"
    );
    request.answer(filled(&[output_rect(0, 0, 2, 2)], 1));
    assert_eq!(first_byte(&joined(first).0), 1);

    assert_ne!(
        wake.wait(after_first, LONG),
        after_first,
        "the second request is filed once the first is answered"
    );
    let request = store.take_read_back().expect("the second request");
    request.answer(filled(&[output_rect(0, 0, 2, 2)], 2));
    assert_eq!(first_byte(&joined(second).0), 2);
}

// --- No renderer ---

#[test]
fn without_a_render_thread_a_read_back_fails_at_once() {
    let region = output_region(&[output_rect(0, 0, 2, 2)]);
    // Never registered.
    let (answer, took) = timed(&SharedFrame::new(4, 4), &region, LONG);
    assert_eq!(answer, Err(ReadBackError::NoRenderer));
    assert!(took < MARGIN, "{took:?}");

    // The canvas is in force: the layer takes no store.
    let canvas = DisplayPathState::new(Path::Canvas, Reason::Available);
    let store = SharedFrame::new(4, 4);
    assert!(!canvas.register("a", &store));
    let (answer, took) = timed(&store, &region, LONG);
    assert_eq!(answer, Err(ReadBackError::NoRenderer));
    assert!(took < MARGIN, "{took:?}");
}

#[test]
fn after_the_render_thread_ended_a_read_back_fails_at_once() {
    let region = output_region(&[output_rect(0, 0, 2, 2)]);
    let ended = |end: &dyn Fn(&DisplayPathState)| {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        let store = SharedFrame::new(4, 4);
        assert!(stores.register("a", &store));
        end(&stores);
        let (answer, took) = timed(&store, &region, LONG);
        assert_eq!(answer, Err(ReadBackError::NoRenderer));
        assert!(took < MARGIN, "{took:?}");
        // A store registered after the end gets the ended wake.
        let late = SharedFrame::new(4, 4);
        if stores.register("b", &late) {
            assert_eq!(
                timed(&late, &region, LONG).0,
                Err(ReadBackError::NoRenderer)
            );
        }
    };
    ended(&|stores| stores.renderer_ended());
    ended(&|stores| stores.fall_back(Reason::RuntimeFailure("lost device".into())));
}

/// How the render side ends in a test.
type End = fn(&DisplayPathState);

/// How far the render side got with a request when it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Filed,
    Taken,
}

#[test]
fn a_waiting_read_back_ends_when_the_render_thread_ends() {
    let ends: [(End, Pending); 4] = [
        (|stores| stores.renderer_ended(), Pending::Filed),
        (|stores| stores.renderer_ended(), Pending::Taken),
        (
            |stores| stores.fall_back(Reason::RuntimeFailure("lost device".into())),
            Pending::Filed,
        ),
        (
            |stores| stores.fall_back(Reason::RuntimeFailure("lost device".into())),
            Pending::Taken,
        ),
    ];
    for (case, (end, pending)) in ends.into_iter().enumerate() {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        let store = SharedFrame::new(4, 4);
        assert!(stores.register("a", &store));
        let reader = filed(
            &store,
            &stores.wake(),
            output_region(&[output_rect(0, 0, 2, 2)]),
            LONG,
        );
        // A request the render side took is still being served.
        let taken = match pending {
            Pending::Filed => None,
            Pending::Taken => Some(store.take_read_back().expect("filed")),
        };
        end(&stores);
        let (answer, took) = joined(reader);
        assert_eq!(answer, Err(ReadBackError::NoRenderer), "case {case}");
        assert!(took < MARGIN, "case {case}: {took:?}");
        if let Some(late) = taken {
            late.answer(filled(&[output_rect(0, 0, 2, 2)], 9));
        }
        assert!(
            store.take_read_back().is_none(),
            "case {case}: nothing left"
        );
    }
}

#[test]
fn a_request_the_render_side_drops_unanswered_ends_its_wait() {
    let (store, wake) = rung_store(4, 4);
    let reader = filed(
        &store,
        &wake,
        output_region(&[output_rect(0, 0, 4, 4)]),
        LONG,
    );
    drop(store.take_read_back().expect("filed"));
    let (answer, took) = joined(reader);
    assert_eq!(answer, Err(ReadBackError::NoRenderer));
    assert!(took < MARGIN, "{took:?}");
}

// --- Timed out ---

#[test]
fn a_read_back_nobody_answers_times_out_and_is_withdrawn() {
    let (store, _wake) = rung_store(4, 4);
    let wait = Duration::from_millis(200);
    let (answer, took) = timed(&store, &output_region(&[output_rect(0, 0, 4, 4)]), wait);
    assert_eq!(answer, Err(ReadBackError::TimedOut));
    assert!(took >= wait && took < wait + MARGIN, "{took:?}");
    assert!(
        store.take_read_back().is_none(),
        "the render side has nothing to do for it"
    );
}

/// The render side can tell, before it copies, that the waiter of a request
/// it took has given up.
#[test]
fn a_taken_request_whose_waiter_gave_up_is_no_longer_awaited() {
    let (store, wake) = rung_store(4, 4);
    let wait = Duration::from_millis(200);
    let reader = filed(
        &store,
        &wake,
        output_region(&[output_rect(0, 0, 4, 4)]),
        wait,
    );
    let request = store.take_read_back().expect("filed");
    assert!(request.is_awaited(), "its waiter waits");
    let (answer, took) = joined(reader);
    assert_eq!(answer, Err(ReadBackError::TimedOut));
    assert!(took >= wait && took < wait + MARGIN, "{took:?}");
    assert!(!request.is_awaited(), "its waiter gave up");
    request.answer(filled(&[output_rect(0, 0, 4, 4)], 1));
    assert!(store.take_read_back().is_none(), "nothing left");
}

#[test]
fn a_late_answer_never_reaches_a_later_request() {
    let (store, wake) = rung_store(4, 4);
    let region = output_region(&[output_rect(0, 0, 4, 4)]);
    let wait = Duration::from_millis(200);
    let (sender, outcomes) = mpsc::channel();
    let seen = generation(&wake);
    let reader = {
        let store = Arc::clone(&store);
        thread::spawn(move || {
            for wait in [wait, LONG] {
                sender.send(timed(&store, &region, wait)).expect("sent");
            }
        })
    };
    let first_filed = wake.wait(seen, LONG);
    assert_ne!(first_filed, seen, "the first request is filed");
    let first = store.take_read_back().expect("the first request");

    let (answer, took) = outcomes.recv().expect("the first outcome");
    assert_eq!(answer, Err(ReadBackError::TimedOut));
    assert!(took >= wait && took < wait + MARGIN, "{took:?}");
    assert_ne!(
        wake.wait(first_filed, LONG),
        first_filed,
        "the second request is filed"
    );

    // The first answer comes late, while the second request is filed.
    first.answer(filled(&[output_rect(0, 0, 4, 4)], 1));
    let second = store
        .take_read_back()
        .expect("the second request is still filed");
    second.answer(filled(&[output_rect(0, 0, 4, 4)], 2));
    let (answer, _) = outcomes.recv().expect("the second outcome");
    assert_eq!(first_byte(&answer), 2, "the second request's own answer");
    reader.join().expect("the reader does not panic");
}

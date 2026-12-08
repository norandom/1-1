//! Read-backs served by the render thread's passes (spec rdp-h264-zero-copy,
//! task 3.5), on a real GPU without a window (skipped with a note without
//! one), and the end of the render thread, which needs no GPU.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};

use super::*;
use crate::renderer::picture::OutputRect;
use crate::renderer::session_picture::testing::{
    STRESS_SIZE, assert_read_back, output_region, stress,
};
use crate::renderer::shared_frame::{ReadBackAnswer, ReadBackError};

/// A wait no test expects to reach.
const LONG: Duration = Duration::from_secs(30);

/// Scheduling slack on a loaded test machine; far below `LONG`.
const MARGIN: Duration = Duration::from_millis(1500);

const A: (u32, u32) = (40, 30);

fn generation(wake: &Wake) -> u64 {
    // Returns at once: the generation is never `u64::MAX` here.
    wake.wait(u64::MAX, Duration::ZERO)
}

/// Reads `asked` back from `store` on a thread of its own, as the session
/// does, and returns once the request is filed (the layer's wake rang).
pub(super) fn filed(
    stores: &DisplayPathState,
    store: &Arc<SharedFrame>,
    asked: &[OutputRect],
) -> JoinHandle<(ReadBackAnswer, Duration)> {
    filed_for(stores, store, asked, LONG)
}

/// [`filed`] with a wait of `wait`.
fn filed_for(
    stores: &DisplayPathState,
    store: &Arc<SharedFrame>,
    asked: &[OutputRect],
    wait: Duration,
) -> JoinHandle<(ReadBackAnswer, Duration)> {
    let wake = stores.wake();
    let seen = generation(&wake);
    let region = output_region(asked);
    let reader = {
        let store = Arc::clone(store);
        thread::spawn(move || {
            let start = Instant::now();
            let answer = store.read_back(&region, wait);
            (answer, start.elapsed())
        })
    };
    assert_ne!(wake.wait(seen, LONG), seen, "the read-back was filed");
    reader
}

pub(super) fn answered(reader: JoinHandle<(ReadBackAnswer, Duration)>) -> ReadBackAnswer {
    reader.join().expect("the reader does not panic").0
}

/// A registered session "a" of `A` with its model's store, after a first
/// section with RGBA and an AVC420 picture that a pass took.
struct SessionA {
    store: Arc<SharedFrame>,
    model_store: Arc<SharedFrame>,
    writer: Writer,
    model: ModelSession,
}

impl SessionA {
    fn started(layer: &mut Layer, visible: &str) -> Self {
        let (store, model_store) = (SharedFrame::new(A.0, A.1), SharedFrame::new(A.0, A.1));
        layer.stores.register("a", &store);
        let mut session = Self {
            store,
            model_store,
            writer: Writer::new(A.0, A.1),
            model: ModelSession::default(),
        };
        session.section(vec![
            Step::Rgba(output_rect(0, 0, A.0, A.1), 1),
            Step::Picture(op(i420(17, 13, 1), (4, 3), &[surface_rect(0, 0, 17, 13)])),
        ]);
        let _ = layer.pass(visible);
        session.model.take(&session.model_store).expect("AVC420");
        session
    }

    fn section(&mut self, steps: Vec<Step>) {
        self.writer
            .section(&[&self.store, &self.model_store], steps);
    }

    /// Pictures and RGBA, queued.
    fn queue(&mut self, seed: u32) {
        self.section(vec![
            Step::Picture(op(
                i420(21, 11, seed),
                (15, 10),
                &[surface_rect(2, 1, 21, 11)],
            )),
            Step::Rgba(output_rect(16, 12, 20, 14), seed),
            Step::Picture(op(
                nv12(&i420(9, 25, seed + 1)),
                (31, 2),
                &[surface_rect(0, 0, 9, 25)],
            )),
        ]);
    }

    /// The model after the update the layer took.
    fn shown(&mut self) -> &[u8] {
        self.model.take(&self.model_store).expect("AVC420");
        self.model.picture().expect("started").rgba()
    }
}

/// The task's "done when": after queued pictures and RGBA not yet taken, a
/// read-back gives exactly the model's pixels for 1 x 1, edge, overlapping,
/// partly outside and empty rectangles, and the whole frame; the queue is
/// empty after it, and a second read-back with nothing new gives the same.
#[test]
fn a_read_back_after_queued_pictures_gives_the_models_pixels() {
    let Some(mut layer) = layer() else { return };
    let mut a = SessionA::started(&mut layer, "a");
    a.queue(2);
    let asked = [
        output_rect(0, 0, 1, 1),
        output_rect(39, 29, 40, 30),
        output_rect(0, 0, 40, 2),
        output_rect(14, 9, 25, 16),
        output_rect(20, 12, 33, 20),
        output_rect(35, 25, 50, 40),
        output_rect(5, 5, 5, 9),
    ];
    let reader = filed(&layer.stores, &a.store, &asked);
    assert!(a.store.has_queued_pictures() && a.store.has_pending_damage());
    let pass = layer.pass("a");
    let answer = answered(reader).expect("served");
    assert!(
        !a.store.has_queued_pictures() && !a.store.has_pending_damage(),
        "the update was applied first"
    );
    assert_eq!(pass.content, Content::Changed);
    let shown = a.shown().to_vec();
    assert_read_back(&answer, &asked, A, &shown, "after the queue");

    let reader = filed(&layer.stores, &a.store, &asked);
    let pass = layer.pass("a");
    assert_eq!(answered(reader), Ok(answer), "nothing new: the same pixels");
    assert_eq!(pass.content, Content::Unchanged);

    for asked in [[output_rect(0, 0, A.0, A.1)], [output_rect(39, 0, 40, 1)]] {
        let reader = filed(&layer.stores, &a.store, &asked);
        let _ = layer.pass("a");
        let answer = answered(reader).expect("served");
        assert_read_back(&answer, &asked, A, &shown, &format!("{asked:?}"));
    }
    assert_eq!(
        a.store.read_back(&output_region(&[]), LONG),
        Ok(Vec::new()),
        "an empty region needs no pass"
    );
}

/// A read-back of the visible session applies its update: the same pass
/// presents it, once, with the update's own time; a read-back alone
/// presents nothing and adds no time.
#[test]
fn a_read_back_of_the_visible_session_is_presented_once_and_not_timed_by_itself() {
    let Some(mut layer) = layer() else { return };
    let mut a = SessionA::started(&mut layer, "a");
    assert_eq!(layer.clock.presented(), None, "a switch is not timed");
    let received = Instant::now();
    a.writer.section_received(
        &[&a.store, &a.model_store],
        vec![
            Step::Picture(op(i420(13, 13, 4), (10, 8), &[surface_rect(0, 0, 13, 13)])),
            Step::Rgba(output_rect(12, 10, 14, 25), 7),
        ],
        received,
    );
    let whole = [output_rect(0, 0, A.0, A.1)];
    let reader = filed(&layer.stores, &a.store, &whole);
    let pass = layer.pass("a");
    let answer = answered(reader).expect("served");
    let shown = a.shown().to_vec();
    assert_read_back(&answer, &whole, A, &shown, "read back");
    assert_eq!(pass.content, Content::Changed, "the change is presented");
    assert_shows(&layer.presented("a", A, &pass), &shown, A.0, "presented");
    assert_eq!(layer.clock.presented(), Some(received), "the update's time");
    assert_eq!(
        layer.pass("a").content,
        Content::Unchanged,
        "not presented twice"
    );

    let reader = filed(&layer.stores, &a.store, &whole);
    let pass = layer.pass("a");
    assert_eq!(answered(reader), Ok(answer));
    assert_eq!(pass.content, Content::Unchanged, "nothing to present");
    assert_eq!(layer.clock.presented(), None, "no time of its own");
}

/// Hidden sessions and a minimized window have their read-backs served too;
/// what a read-back applied to the visible session while minimized is shown
/// on restore, once.
#[test]
fn read_backs_are_served_for_a_hidden_session_and_while_minimized() {
    let Some(mut layer) = layer() else { return };
    let b = SharedFrame::new(8, 8);
    layer.stores.register("b", &b);
    Writer::new(8, 8).section(&[&b], vec![Step::Rgba(output_rect(0, 0, 8, 8), 3)]);
    let mut a = SessionA::started(&mut layer, "b");
    let whole = [output_rect(0, 0, A.0, A.1)];

    a.queue(2);
    let reader = filed(&layer.stores, &a.store, &whole);
    let _ = layer.pass("b");
    let answer = answered(reader).expect("served while hidden");
    assert_read_back(&answer, &whole, A, a.shown(), "hidden");

    a.queue(4);
    let reader = filed(&layer.stores, &a.store, &whole);
    layer.minimized();
    let answer = answered(reader).expect("served while minimized");
    assert_read_back(&answer, &whole, A, a.shown(), "minimized");

    let _ = layer.pass("a");
    a.queue(6);
    let reader = filed(&layer.stores, &a.store, &whole);
    layer.minimized();
    let answer = answered(reader).expect("served while minimized");
    let shown = a.shown().to_vec();
    assert_read_back(&answer, &whole, A, &shown, "visible, minimized");
    let pass = layer.pass("a");
    assert_eq!(pass.content, Content::Changed, "the restore shows it");
    assert_shows(&layer.presented("a", A, &pass), &shown, A.0, "restored");
    assert_eq!(layer.pass("a").content, Content::Unchanged, "once");
}

#[test]
fn a_session_without_a_gpu_picture_answers_no_picture() {
    let Some(mut layer) = layer() else { return };
    let store = SharedFrame::new(8, 8);
    layer.stores.register("a", &store);
    Writer::new(8, 8).section(&[&store], vec![Step::Rgba(output_rect(0, 0, 8, 8), 1)]);
    let reader = filed(&layer.stores, &store, &[output_rect(0, 0, 4, 4)]);
    let pass = layer.pass("a");
    let (answer, took) = reader.join().expect("the reader does not panic");
    assert_eq!(answer, Err(ReadBackError::NoPicture));
    assert!(took < MARGIN, "{took:?}");
    assert_eq!(pass.shown, Shown::SharedTexture, "it still shows");
}

/// A copy the GPU refuses (here from a destroyed texture) answers the
/// reason; the pass itself goes on.
#[test]
fn a_copy_the_gpu_refuses_answers_gpu() {
    let Some(mut layer) = layer() else { return };
    let a = SessionA::started(&mut layer, "a");
    layer.frames.sessions["a"].picture.texture().destroy();
    let reader = filed(&layer.stores, &a.store, &[output_rect(0, 0, 4, 4)]);
    let _ = layer.pass("a");
    let (answer, took) = reader.join().expect("the reader does not panic");
    assert!(matches!(answer, Err(ReadBackError::Gpu(_))), "{answer:?}");
    assert!(took < MARGIN, "{took:?}");
}

/// A pass that fails (it ends the layer) drops the read-back it took, which
/// answers that nothing renders.
#[test]
fn a_pass_that_fails_answers_no_renderer() {
    let Some(mut layer) = layer() else { return };
    let mut a = SessionA::started(&mut layer, "a");
    // An AVC444 update that keeps a 4:4:4 picture the GPU does not hold.
    let avc444 = crate::renderer::session_picture::testing::avc444_op(
        1,
        (4, 4),
        (0, 0),
        crate::renderer::picture::Avc444Start::Kept,
        Some(crate::renderer::session_picture::testing::avc444_view(
            crate::renderer::picture::Picture::Planes(i420(4, 4, 1)),
            &[surface_rect(0, 0, 4, 4)],
        )),
        None,
    );
    a.writer.section(&[&a.store], vec![Step::Picture(avc444)]);
    let reader = filed(&layer.stores, &a.store, &[output_rect(0, 0, 4, 4)]);
    assert!(
        layer
            .frames
            .pass(&layer.stores, Some("a"), &mut layer.clock)
            .is_err()
    );
    let (answer, took) = reader.join().expect("the reader does not panic");
    assert_eq!(answer, Err(ReadBackError::NoRenderer));
    assert!(took < MARGIN, "{took:?}");
}

/// How the window is when a pass runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Window {
    Shown,
    Minimized,
}

/// A device lost while a read-back waits for the GPU (wgpu 24.0.x to 31.0.1
/// panic in `Device::poll`; here the seam panics instead): the read-back is answered
/// with the reason and the pass fails, shown or minimized, so `run` returns
/// the failure. Once the render thread has ended, later read-backs of the
/// store fail at once.
#[test]
fn a_device_lost_during_a_read_back_ends_the_layer() {
    for window in [Window::Shown, Window::Minimized] {
        let Some(mut layer) = layer() else { return };
        let a = SessionA::started(&mut layer, "a");
        layer.frames.wait_for_gpu =
            |_| std::panic::resume_unwind(Box::new("Parent device is lost"));
        let reader = filed(&layer.stores, &a.store, &[output_rect(0, 0, 4, 4)]);
        let failed = match window {
            Window::Shown => layer
                .frames
                .pass(&layer.stores, Some("a"), &mut layer.clock)
                .err(),
            Window::Minimized => layer.frames.drain(&layer.stores).err(),
        };
        let failure = failed.unwrap_or_else(|| panic!("{window:?}: the pass fails"));
        assert!(
            matches!(failure.session_error(), Some(SessionPictureError::DeviceLost(reason))
                if reason.contains("Parent device is lost")),
            "{window:?}: {failure}"
        );
        let (answer, took) = reader.join().expect("the reader does not panic");
        assert!(
            matches!(&answer, Err(ReadBackError::Gpu(reason))
                if reason.contains("Parent device is lost")),
            "{window:?}: {answer:?}"
        );
        assert!(took < MARGIN, "{window:?}: {took:?}");

        // `run` returns the failure, so the render thread ends.
        drop(RendererEnd(Arc::clone(&layer.stores)));
        let start = Instant::now();
        assert_eq!(
            a.store
                .read_back(&output_region(&[output_rect(0, 0, 4, 4)]), LONG),
            Err(ReadBackError::NoRenderer),
            "{window:?}"
        );
        assert!(start.elapsed() < MARGIN, "{window:?}");
    }
}

/// A request whose waiter gave up after the render side took it is dropped
/// without a copy; one still awaited is copied and answered.
#[test]
fn a_read_back_whose_waiter_gave_up_is_not_copied() {
    static WAITS: AtomicUsize = AtomicUsize::new(0);
    let Some(mut layer) = layer() else { return };
    let a = SessionA::started(&mut layer, "a");
    layer.frames.wait_for_gpu = |device| {
        WAITS.fetch_add(1, Ordering::SeqCst);
        session_picture::wait_for_gpu(device);
    };
    let asked = [output_rect(0, 0, 4, 4)];

    let reader = filed(&layer.stores, &a.store, &asked);
    let request = a.store.take_read_back().expect("filed");
    layer.frames.serve("a", request).expect("served");
    assert_eq!(WAITS.load(Ordering::SeqCst), 1, "copied");
    assert!(answered(reader).is_ok());

    let reader = filed_for(&layer.stores, &a.store, &asked, Duration::from_millis(100));
    let request = a.store.take_read_back().expect("filed");
    assert_eq!(answered(reader), Err(ReadBackError::TimedOut));
    layer.frames.serve("a", request).expect("nothing to serve");
    assert_eq!(WAITS.load(Ordering::SeqCst), 1, "not copied");
    assert!(a.store.take_read_back().is_none());
}

/// A store the layer lets go of while its read-back waits (another store
/// registered under its session's id) answers that nothing renders it.
#[test]
fn a_store_replaced_while_its_read_back_waits_answers_no_renderer() {
    let Some(mut layer) = layer() else { return };
    let a = SessionA::started(&mut layer, "a");
    let reader = filed(&layer.stores, &a.store, &[output_rect(0, 0, 4, 4)]);
    let second = SharedFrame::new(A.0, A.1);
    layer.stores.register("a", &second);
    let _ = layer.pass("a");
    assert!(layer.frames.sessions.is_empty(), "the old picture is gone");
    let (answer, took) = reader.join().expect("the reader does not panic");
    assert_eq!(answer, Err(ReadBackError::NoRenderer));
    assert!(took < MARGIN, "{took:?}");
}

/// The render thread's end, by an error or by unwinding, ends a waiting
/// read-back and every later one at once.
#[test]
fn the_end_of_the_render_thread_ends_read_backs_even_when_it_unwinds() {
    for unwinds in [false, true] {
        let stores = DisplayPathState::new(Path::Native, Reason::Available);
        let store = SharedFrame::new(4, 4);
        assert!(stores.register("a", &store));
        let reader = filed(&stores, &store, &[output_rect(0, 0, 4, 4)]);
        let render = {
            let stores = Arc::clone(&stores);
            thread::spawn(move || {
                let _ended = RendererEnd(stores);
                if unwinds {
                    std::panic::resume_unwind(Box::new("the render thread unwinds"));
                }
            })
        };
        assert_eq!(render.join().is_err(), unwinds);
        let (answer, took) = reader.join().expect("the reader does not panic");
        assert_eq!(answer, Err(ReadBackError::NoRenderer), "unwinds: {unwinds}");
        assert!(took < MARGIN, "{took:?}");
        let start = Instant::now();
        assert_eq!(
            store.read_back(&output_region(&[output_rect(0, 0, 4, 4)]), LONG),
            Err(ReadBackError::NoRenderer)
        );
        assert!(start.elapsed() < MARGIN);
    }
}

/// The passes serve while a writer pushes pictures and damage and a reader
/// reads back; `stress` says what is asserted.
#[test]
fn read_backs_under_concurrent_writes_show_a_prefix_of_the_sections() {
    let Some(mut layer) = layer() else { return };
    let store = SharedFrame::new(STRESS_SIZE.0, STRESS_SIZE.1);
    layer.stores.register("a", &store);
    let wake = layer.stores.wake();
    let reads = stress(&store, 120, 40, |finished| {
        let mut seen = 0;
        while !finished() {
            let _ = layer.pass("a");
            seen = wake.wait(seen, Duration::from_millis(10));
        }
    });
    assert_eq!(reads, 40);
}

/// How long the session waits for a whole full-HD frame read back, and how
/// long the pass that serves it takes, on this machine's GPU.
#[test]
#[ignore = "a timing on this machine's GPU: cargo nextest run --run-ignored only full_hd"]
fn the_time_of_a_full_hd_read_back() {
    let Some(mut layer) = layer() else { return };
    let (width, height) = (1920, 1080);
    let store = SharedFrame::new(width, height);
    layer.stores.register("a", &store);
    Writer::new(width, height).section(
        &[&store],
        vec![
            Step::Rgba(output_rect(0, 0, width, height), 1),
            Step::Picture(op(
                i420(64, 64, 1),
                (100, 100),
                &[surface_rect(0, 0, 64, 64)],
            )),
        ],
    );
    let _ = layer.pass("a");
    let whole = [output_rect(0, 0, width, height)];
    let mut waits = Vec::new();
    let mut passes = Vec::new();
    for _ in 0..20 {
        let reader = filed(&layer.stores, &store, &whole);
        let start = Instant::now();
        let _ = layer.pass("a");
        passes.push(start.elapsed());
        let (answer, took) = reader.join().expect("the reader does not panic");
        assert_eq!(
            answer.expect("served")[0].rgba.len(),
            width as usize * height as usize * 4
        );
        waits.push(took);
    }
    waits.sort();
    passes.sort();
    eprintln!(
        "full-HD read-back: the session waited median {:?} (min {:?}, max {:?}); the serving pass took median {:?} (min {:?}, max {:?})",
        waits[10], waits[0], waits[19], passes[10], passes[0], passes[19]
    );
}

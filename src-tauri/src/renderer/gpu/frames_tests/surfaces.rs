//! Hardware decoders' surfaces on the render thread (spec
//! rdp-h264-zero-copy, task 7.1), on a real GPU without a window (skipped
//! with a note without one, and on GL): imported, converted and released in
//! one pass, or, when the import fails, drawn from the download with the
//! failure recorded once; lost pixels when the download fails too; and
//! released when the render thread ends without taking them.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::read_backs::{answered, filed};
use super::*;
use crate::renderer::import::ImportError;
use crate::renderer::picture::{OutputRect, Picture, PictureOp, SurfaceRect};
use crate::renderer::session_picture::testing::{
    Download, FakeSurface, assert_read_back, import_by_upload, pattern_pixel, surface_op,
};
use crate::renderer::shared_frame::{LostPixels, Recorded};
use crate::renderer::yuv::YuvFrame;

const A: (u32, u32) = (40, 30);

/// A registered session "a" of `A` whose pictures are decoder surfaces, and
/// a model store that gets the same pictures: as planes (what the surfaces'
/// downloads give), or as the same surfaces.
struct SurfaceSession {
    store: Arc<SharedFrame>,
    model_store: Arc<SharedFrame>,
    writer: Writer,
    model_writer: Writer,
    model: ModelSession,
    /// The download counts of every surface written so far.
    downloads: Vec<Arc<AtomicUsize>>,
    /// Every surface written so far, to see that it was released.
    surfaces: Vec<std::sync::Weak<Picture>>,
}

/// One picture of a section: planes, their origin and one rectangle.
type Placed = (YuvFrame, (u32, u32), SurfaceRect);

impl SurfaceSession {
    fn new(layer: &Layer) -> Self {
        let (store, model_store) = (SharedFrame::new(A.0, A.1), SharedFrame::new(A.0, A.1));
        layer.stores.register("a", &store);
        Self {
            store,
            model_store,
            writer: Writer::new(A.0, A.1),
            model_writer: Writer::new(A.0, A.1),
            model: ModelSession::default(),
            downloads: Vec::new(),
            surfaces: Vec::new(),
        }
    }

    /// Writes RGBA over `rgba` with `seed`, then `pictures` over it (as
    /// surfaces for the layer, as planes for the model).
    fn section(&mut self, rgba: OutputRect, seed: u32, pictures: &[Placed]) {
        let mut surfaces = vec![Step::Rgba(rgba, seed)];
        let mut planes = vec![Step::Rgba(rgba, seed)];
        for (frame, origin, rect) in pictures {
            let surface = FakeSurface::new(frame.clone());
            surfaces.push(Step::Picture(self.watched(surface, *origin, *rect)));
            planes.push(Step::Picture(op(frame.clone(), *origin, &[*rect])));
        }
        self.writer.section(&[&self.store], surfaces);
        self.model_writer.section(&[&self.model_store], planes);
    }

    /// Writes `surfaces` as they are to the layer and to the model.
    fn surfaces(&mut self, surfaces: Vec<(FakeSurface, (u32, u32), SurfaceRect)>) {
        let ops: Vec<PictureOp> = surfaces
            .into_iter()
            .map(|(surface, origin, rect)| self.watched(surface, origin, rect))
            .collect();
        let steps = |ops: &[PictureOp]| ops.iter().cloned().map(Step::Picture).collect();
        self.writer.section(&[&self.store], steps(&ops));
        self.model_writer.section(&[&self.model_store], steps(&ops));
    }

    /// The operation drawing `surface`, whose downloads and release are
    /// watched.
    fn watched(
        &mut self,
        surface: FakeSurface,
        origin: (u32, u32),
        rect: SurfaceRect,
    ) -> PictureOp {
        self.downloads.push(surface.downloads());
        let picture = surface_op(surface, origin, &[rect]);
        self.surfaces.push(Arc::downgrade(&picture.picture));
        picture
    }

    /// The model after the same pictures.
    fn shown(&mut self) -> &[u8] {
        self.model.take(&self.model_store).expect("AVC420");
        self.model.picture().expect("started").rgba()
    }

    /// Every surface written so far was downloaded `times` and released.
    fn assert_each(&self, times: usize, step: &str) {
        for count in &self.downloads {
            assert_eq!(count.load(Ordering::SeqCst), times, "{step}: downloads");
        }
        self.assert_released(step);
    }

    fn assert_released(&self, step: &str) {
        for surface in &self.surfaces {
            assert!(
                surface.upgrade().is_none(),
                "{step}: a surface went back to its decoder in the pass that took it"
            );
        }
    }
}

/// The task's "done when": surfaces whose import fails (no handle, as on
/// every platform until tasks 8.3, 9.3 and 10.2) are drawn from their
/// downloads, pixel for pixel as the same planes, and the session's first
/// failure stays recorded, read as often as asked, logged once, over two
/// passes and three surfaces. A read-back filed before the second pass shows
/// the downloads drawn.
#[test]
fn a_surface_that_is_not_imported_is_drawn_from_its_download_and_recorded_once() {
    let Some(mut layer) = layer() else { return };
    let mut a = SurfaceSession::new(&layer);

    a.section(
        output_rect(0, 0, A.0, A.1),
        1,
        &[(nv12(&i420(17, 13, 1)), (4, 3), surface_rect(0, 0, 17, 13))],
    );
    let pass = layer.pass("a");
    assert_eq!(pass.shown, Shown::SessionPicture);
    let shown = a.shown().to_vec();
    let inside = ((8 * A.0 + 10) * 4) as usize;
    assert_ne!(
        shown[inside..inside + 4],
        pattern_pixel(10, 8, 1),
        "the picture shows over the RGBA"
    );
    assert_shows(
        &layer.presented("a", A, &pass),
        &shown,
        A.0,
        "the first take",
    );
    assert_eq!(
        a.store.import_failure(),
        Some(ImportError::NoHandle),
        "the failure is recorded"
    );
    a.assert_each(1, "the first take");

    a.section(
        output_rect(16, 12, 20, 14),
        2,
        &[
            (nv12(&i420(21, 11, 2)), (15, 10), surface_rect(2, 1, 21, 11)),
            (nv12(&i420(9, 25, 3)), (31, 2), surface_rect(0, 0, 9, 25)),
        ],
    );
    let asked = [
        output_rect(14, 9, 25, 16),
        output_rect(30, 0, 40, 30),
        output_rect(0, 0, 1, 1),
    ];
    let reader = filed(&layer.stores, &a.store, &asked);
    let pass = layer.pass("a");
    let shown = a.shown().to_vec();
    assert_read_back(
        &answered(reader).expect("the read-back is served"),
        &asked,
        A,
        &shown,
        "the read-back",
    );
    assert_shows(
        &layer.presented("a", A, &pass),
        &shown,
        A.0,
        "the second take",
    );
    assert_eq!(
        a.store.import_failure(),
        Some(ImportError::NoHandle),
        "the first failure stays readable"
    );
    assert_eq!(
        a.store.record_import_failure(ImportError::NotSupported),
        Recorded::Again,
        "the render thread had its one first: logged once"
    );
    a.assert_each(1, "the second take");
}

/// Where an import works (a stand-in here: no platform's does yet), the
/// surface is drawn from its imported planes, at an odd visible size in a
/// larger texture, nothing is recorded, and the surface is released in the
/// pass that drew it.
#[test]
fn an_imported_surface_is_drawn_and_released_in_its_pass() {
    let Some(mut layer) = layer() else { return };
    layer.frames.import = import_by_upload;
    let mut a = SurfaceSession::new(&layer);
    a.section(
        output_rect(0, 0, A.0, A.1),
        5,
        &[
            (nv12(&i420(17, 13, 4)), (5, 3), surface_rect(0, 0, 10, 13)),
            (nv12(&i420(17, 13, 6)), (5, 3), surface_rect(8, 4, 17, 13)),
        ],
    );
    let pass = layer.pass("a");
    let shown = a.shown().to_vec();
    assert_shows(&layer.presented("a", A, &pass), &shown, A.0, "imported");
    assert_eq!(a.store.import_failure(), None, "nothing to record");
    // The stand-in import reads the download; no fallback downloads again.
    a.assert_each(1, "imported");
}

/// Task 7.1 review: a surface that is neither imported nor downloaded, or
/// whose download breaks its contract (another size), is not drawn: its
/// area keeps the pixels it had, which a read-back gives, the store reports
/// the lost pixels for the session to ask the host again, and the pass goes
/// on, for this session's other pictures and for other sessions. The model,
/// given the same surfaces, shows and reports the same.
#[test]
fn a_surface_that_is_not_drawn_is_lost_pixels_and_the_layer_goes_on() {
    let Some(mut layer) = layer() else { return };
    let mut a = SurfaceSession::new(&layer);
    a.section(
        output_rect(0, 0, A.0, A.1),
        1,
        &[(nv12(&i420(17, 13, 1)), (4, 3), surface_rect(0, 0, 17, 13))],
    );
    let _ = layer.pass("a");
    let _ = a.shown();
    let b = SharedFrame::new(8, 8);
    layer.stores.register("b", &b);
    let mut b_writer = Writer::new(8, 8);
    let b_picture = || op(i420(8, 8, 9), (0, 0), &[surface_rect(0, 0, 8, 8)]);
    b_writer.section(&[&b], vec![Step::Picture(b_picture())]);

    let failing = FakeSurface::new(nv12(&i420(8, 8, 2))).with_download(Download::Fails);
    let resized =
        FakeSurface::new(nv12(&i420(6, 6, 3))).with_download(Download::Gives(nv12(&i420(4, 4, 3))));
    let drawn = FakeSurface::new(nv12(&i420(9, 9, 4)));
    a.surfaces(vec![
        (failing, (8, 0), surface_rect(0, 0, 8, 8)),
        (resized, (20, 10), surface_rect(0, 0, 6, 6)),
        (drawn, (30, 20), surface_rect(0, 0, 9, 9)),
    ]);
    let asked = [output_rect(8, 0, 26, 16)];
    let reader = filed(&layer.stores, &a.store, &asked);
    let pass = layer
        .frames
        .pass(&layer.stores, Some("a"), &mut layer.clock)
        .expect("lost pixels do not fail the pass");
    let shown = a.shown().to_vec();
    assert_shows(&layer.presented("a", A, &pass), &shown, A.0, "lost");
    assert_read_back(
        &answered(reader).expect("the read-back is served"),
        &asked,
        A,
        &shown,
        "the lost area as shown",
    );
    let lost = Some(LostPixels {
        around: output_rect(8, 0, 26, 16),
        pictures: 2,
    });
    assert_eq!(a.store.take_lost_pixels(), lost, "reported to the session");
    assert_eq!(a.model_store.take_lost_pixels(), lost, "the model too");
    a.assert_released("lost");

    let pass = layer.pass("b");
    let mut b_model = ModelSession::default();
    let b_model_store = SharedFrame::new(8, 8);
    Writer::new(8, 8).section(&[&b_model_store], vec![Step::Picture(b_picture())]);
    b_model.take(&b_model_store).expect("AVC420");
    assert_shows(
        &layer.presented("b", (8, 8), &pass),
        b_model.picture().expect("started").rgba(),
        8,
        "another session goes on",
    );
}

/// Task 7.1 review: a surface none of whose rectangles lands in the picture
/// (beyond the frame, beyond its visible size) is neither imported nor
/// downloaded, so nothing is recorded and no import stages work for a
/// submit that never comes; it is released all the same.
#[test]
fn a_surface_that_reaches_no_pixel_is_neither_imported_nor_downloaded() {
    let Some(mut layer) = layer() else { return };
    let mut a = SurfaceSession::new(&layer);
    // RGBA and planes that start the session's picture.
    let start = || {
        vec![
            Step::Rgba(output_rect(0, 0, A.0, A.1), 1),
            Step::Picture(op(i420(5, 5, 9), (30, 20), &[surface_rect(0, 0, 5, 5)])),
        ]
    };
    a.writer.section(&[&a.store], start());
    a.model_writer.section(&[&a.model_store], start());
    let _ = layer.pass("a");
    let _ = a.shown();
    a.surfaces(vec![
        (
            FakeSurface::new(nv12(&i420(8, 8, 1))),
            (A.0, 0),
            surface_rect(0, 0, 8, 8),
        ),
        (
            FakeSurface::new(nv12(&i420(8, 8, 2))),
            (0, 0),
            surface_rect(8, 0, 16, 8),
        ),
        (
            FakeSurface::new(nv12(&i420(8, 8, 3))).with_download(Download::Fails),
            (0, A.1),
            surface_rect(0, 0, 8, 8),
        ),
    ]);
    let pass = layer.pass("a");
    let shown = a.shown().to_vec();
    assert_shows(&layer.presented("a", A, &pass), &shown, A.0, "unchanged");
    assert_eq!(a.store.import_failure(), None, "no import was tried");
    assert_eq!(a.store.take_lost_pixels(), None);
    assert_eq!(a.model_store.import_failure(), None, "the model neither");
    a.assert_each(0, "nothing drawn");
}

/// Task 7.1 review: a pass that fails at one session leaves the sessions
/// after it untaken; the end of the render thread that follows lets go of
/// every store, so their queued surfaces go back to their decoders then.
#[test]
fn surfaces_behind_a_failing_session_are_released_when_the_renderer_ends() {
    let Some(mut layer) = layer() else { return };
    let failing = SharedFrame::new(8, 8);
    layer.stores.register("failing", &failing);
    let mut avc444 = op(i420(4, 4, 1), (0, 0), &[surface_rect(0, 0, 4, 4)]);
    avc444.view = PictureView::Avc444Main;
    Writer::new(8, 8).section(&[&failing], vec![Step::Picture(avc444)]);
    let mut stores = Vec::new();
    let mut queued = Vec::new();
    for n in 0..6 {
        let store = SharedFrame::new(8, 8);
        layer.stores.register(&format!("queued-{n}"), &store);
        let surface = surface_op(
            FakeSurface::new(nv12(&i420(8, 8, n))),
            (0, 0),
            &[surface_rect(0, 0, 8, 8)],
        );
        queued.push(Arc::downgrade(&surface.picture));
        Writer::new(8, 8).section(&[&store], vec![Step::Picture(surface)]);
        stores.push(store);
    }
    let failure = layer
        .frames
        .pass(&layer.stores, Some("failing"), &mut layer.clock)
        .err()
        .expect("an AVC444 view fails the pass");
    assert!(failure.to_string().contains("session failing"), "{failure}");
    // What `RendererEnd` does when the render thread returns the failure.
    layer.stores.renderer_ended();
    assert!(queued.iter().all(|picture| picture.upgrade().is_none()));
    assert!(stores.iter().all(|store| !store.has_queued_pictures()));
}

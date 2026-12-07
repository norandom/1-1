//! Hardware decoders' surfaces on the render thread (spec
//! rdp-h264-zero-copy, task 7.1), on a real GPU without a window (skipped
//! with a note without one, and on GL): imported, converted and released in
//! one pass, or, when the import fails, drawn from the download with the
//! failure reported once.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::read_backs::{answered, filed};
use super::*;
use crate::renderer::import::ImportError;
use crate::renderer::picture::{OutputRect, PictureError, SurfaceRect};
use crate::renderer::session_picture::testing::{
    Download, FakeSurface, assert_read_back, import_by_upload, pattern_pixel, surface_op,
};
use crate::renderer::yuv::YuvFrame;

const A: (u32, u32) = (40, 30);

/// A registered session "a" of `A` whose pictures are decoder surfaces, and
/// a model store that gets the same pictures as planes: what the surfaces'
/// downloads give.
struct SurfaceSession {
    store: Arc<SharedFrame>,
    model_store: Arc<SharedFrame>,
    writer: Writer,
    model_writer: Writer,
    model: ModelSession,
    /// The download counts of every surface written so far.
    downloads: Vec<Arc<AtomicUsize>>,
    /// Every surface written so far, to see that it was released.
    surfaces: Vec<std::sync::Weak<crate::renderer::picture::Picture>>,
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
            self.downloads.push(surface.downloads());
            let picture = surface_op(surface, *origin, &[*rect]);
            self.surfaces.push(Arc::downgrade(&picture.picture));
            surfaces.push(Step::Picture(picture));
            planes.push(Step::Picture(op(frame.clone(), *origin, &[*rect])));
        }
        self.writer.section(&[&self.store], surfaces);
        self.model_writer.section(&[&self.model_store], planes);
    }

    /// The model after the same pictures as planes.
    fn shown(&mut self) -> &[u8] {
        self.model.take(&self.model_store).expect("planes");
        self.model.picture().expect("started").rgba()
    }

    /// Every surface written so far was downloaded `times` and released.
    fn assert_each(&self, times: usize, step: &str) {
        for count in &self.downloads {
            assert_eq!(count.load(Ordering::SeqCst), times, "{step}: downloads");
        }
        for surface in &self.surfaces {
            assert!(
                surface.upgrade().is_none(),
                "{step}: a surface went back to its decoder in the pass that drew it"
            );
        }
    }
}

/// The task's "done when": surfaces whose import fails (no handle, as on
/// every platform until tasks 8.3, 9.3 and 10.2) are drawn from their
/// downloads, pixel for pixel as the same planes, with exactly one failure
/// reported for the session over two passes and three surfaces. A
/// read-back filed before the second pass shows the downloads drawn.
#[test]
fn a_surface_that_is_not_imported_is_drawn_from_its_download_and_reported_once() {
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
        a.store.take_import_failure(),
        Some(ImportError::NoHandle),
        "the failure is reported"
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
        a.store.take_import_failure(),
        None,
        "exactly one failure is reported"
    );
    a.assert_each(1, "the second take");
}

/// Where an import works (a stand-in here: no platform's does yet), the
/// surface is drawn from its imported planes, at an odd visible size in a
/// larger texture, nothing is reported, and the surface is released in the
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
    assert_eq!(a.store.take_import_failure(), None, "nothing to report");
    // The stand-in import reads the download; no fallback downloads again.
    a.assert_each(1, "imported");
}

/// A surface that is neither imported nor downloaded ends the layer, as any
/// picture it cannot convert: the pass fails with the reason, after the
/// import failure was reported, nothing panics, and the surface is
/// released. The session then shows on the canvas and asks the host for
/// what it lost (task 3.8); a session without a picture yet gets none.
#[test]
fn a_surface_neither_imported_nor_downloaded_ends_the_layer() {
    let Some(mut layer) = layer() else { return };
    let mut a = SurfaceSession::new(&layer);
    a.section(
        output_rect(0, 0, A.0, A.1),
        1,
        &[(nv12(&i420(8, 8, 1)), (0, 0), surface_rect(0, 0, 8, 8))],
    );
    let pass = layer.pass("a");
    let before = layer.presented("a", A, &pass);
    assert_eq!(a.store.take_import_failure(), Some(ImportError::NoHandle));

    let failing = |seed| FakeSurface::new(nv12(&i420(8, 8, seed))).with_download(Download::Fails);
    let op = surface_op(failing(2), (8, 0), &[surface_rect(0, 0, 8, 8)]);
    let released = Arc::downgrade(&op.picture);
    Writer::new(A.0, A.1).section(&[&a.store], vec![Step::Picture(op)]);
    let failure = layer
        .frames
        .pass(&layer.stores, Some("a"), &mut layer.clock)
        .err()
        .expect("the download fails");
    assert!(failure.to_string().contains("session a"), "{failure}");
    assert_eq!(
        failure.error,
        SessionPictureError::Download(PictureError::Download("failure forced by a test".into()))
    );
    assert!(released.upgrade().is_none(), "released all the same");
    assert_eq!(layer.presented("a", A, &pass), before, "nothing drawn");

    let b = SharedFrame::new(8, 8);
    layer.stores.register("b", &b);
    Writer::new(8, 8).section(
        &[&b],
        vec![Step::Picture(surface_op(
            failing(3),
            (0, 0),
            &[surface_rect(0, 0, 8, 8)],
        ))],
    );
    let failure = layer
        .frames
        .pass(&layer.stores, Some("b"), &mut layer.clock)
        .err()
        .expect("the download fails");
    assert!(matches!(failure.error, SessionPictureError::Download(_)));
    assert!(!layer.frames.sessions.contains_key("b"), "no picture made");
    assert_eq!(
        b.take_import_failure(),
        Some(ImportError::NoHandle),
        "reported for that session too"
    );
}

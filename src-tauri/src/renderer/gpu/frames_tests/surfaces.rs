//! Hardware decoders' surfaces on the render thread (spec
//! rdp-h264-zero-copy, tasks 7.1 and 8.3), on a real GPU without a window
//! (skipped with a note without one, and on GL): imported, converted and
//! held until the GPU has read them, or, when the import fails, drawn from
//! the download with the failure recorded once and released in the pass;
//! lost pixels when the download fails too; and released when the render
//! thread ends without taking them, or when the device goes while they are
//! held.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::read_backs::{answered, filed};
use super::*;
use crate::renderer::import::{ImportError, Importer};
use crate::renderer::picture::{OutputRect, Picture, PictureOp, SurfaceRect};
use crate::renderer::session_picture::testing::{
    Download, FakeSurface, assert_read_back, avc420, import_by_upload, pattern_pixel, surface_op,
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
        self.surfaces
            .push(Arc::downgrade(&avc420(&picture).picture));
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

/// The task's "done when": surfaces whose import fails (no handle, as a
/// stand-in surface has) are drawn from their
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

/// Task 8.3, Windows: the platform's import tries a surface's handle; one
/// that opens on no device (a file's NT handle) fails there. The failure is
/// recorded once, the surface is drawn from its download (as the model
/// draws it, which takes any decoder's handle as imported) and goes back to
/// its decoder in the pass, not held.
#[cfg(windows)]
#[test]
fn a_surface_whose_handle_does_not_open_is_drawn_from_its_download() {
    use crate::renderer::import::dx12::test_handle;

    let Some(mut layer) = layer() else { return };
    let mut a = SurfaceSession::new(&layer);
    a.section(output_rect(0, 0, A.0, A.1), 1, &[]);
    let unopenable = |seed| FakeSurface::new(nv12(&i420(18, 14, seed))).with_handle(test_handle());
    a.surfaces(vec![(unopenable(1), (4, 3), surface_rect(0, 0, 18, 14))]);
    let pass = layer.pass("a");
    assert_eq!(layer.frames.importer.held(), 0, "nothing imported");
    let shown = a.shown().to_vec();
    assert_shows(&layer.presented("a", A, &pass), &shown, A.0, "the download");
    let failure = a.store.import_failure();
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
    assert_eq!(a.model_store.import_failure(), None, "the model imports it");
    // Downloaded twice: by the layer, once, and by the model, which gets
    // the same surface.
    a.assert_each(2, "the first");

    a.surfaces(vec![(unopenable(2), (20, 10), surface_rect(2, 2, 18, 14))]);
    let pass = layer.pass("a");
    let shown = a.shown().to_vec();
    assert_shows(&layer.presented("a", A, &pass), &shown, A.0, "the second");
    assert_eq!(a.store.import_failure(), failure, "the first stays");
    assert_eq!(
        a.store.record_import_failure(ImportError::NoHandle),
        Recorded::Again,
        "recorded once"
    );
    a.assert_each(2, "the second");
}

/// Where an import works (a stand-in here, which any GPU runs), the surface
/// is drawn from its imported planes, at an odd visible size in a larger
/// texture, and nothing is recorded. Task 8.3: an imported surface is not
/// let go of with the pass's update; the importer holds it until the GPU has
/// done the submit that read it. The last one's callback can only come after
/// the pass (nothing submits after its conversion), so it is still held
/// then; once the GPU has done everything (the read-back of the present
/// waits for that), every surface is back with its decoder.
#[test]
fn an_imported_surface_is_held_until_the_gpu_read_it() {
    let Some(mut layer) = layer() else { return };
    layer.frames.importer = Importer::new(import_by_upload);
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
    assert!(
        layer.frames.importer.held() >= 1,
        "the last imported surface waits for the GPU"
    );
    assert!(
        a.surfaces
            .last()
            .and_then(std::sync::Weak::upgrade)
            .is_some(),
        "held after the pass"
    );
    let shown = a.shown().to_vec();
    assert_shows(&layer.presented("a", A, &pass), &shown, A.0, "imported");
    assert_eq!(a.store.import_failure(), None, "nothing to record");
    assert_eq!(layer.frames.importer.held(), 0, "the GPU is done");
    // The stand-in import reads the download; no fallback downloads again.
    a.assert_each(1, "imported");
}

/// Task 8.3, the poll: a held surface goes back to its decoder in the passes
/// that follow once the GPU is done, though nothing is submitted any more
/// (no new picture, no present): every pass polls the device while
/// surfaces are held.
#[test]
fn held_surfaces_go_back_in_later_passes_without_another_submit() {
    let Some(mut layer) = layer() else { return };
    layer.frames.importer = Importer::new(import_by_upload);
    let mut a = SurfaceSession::new(&layer);
    a.section(
        output_rect(0, 0, A.0, A.1),
        5,
        &[(nv12(&i420(17, 13, 4)), (5, 3), surface_rect(0, 0, 17, 13))],
    );
    let _ = layer.pass("a");
    assert_eq!(layer.frames.importer.held(), 1, "held after its pass");
    let started = std::time::Instant::now();
    while layer.frames.importer.held() > 0 {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the passes did not let go of the surface"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        let _ = layer.pass("a");
    }
    a.assert_released("let go of by a pass");
}

/// Task 8.3: the surfaces the importer holds go back to their decoders when
/// the layer's device goes, as when the layer ends or its device is lost
/// (dropping the queue waits for the GPU and runs every callback); nothing
/// keeps a decoder's pool texture for ever.
#[test]
fn held_surfaces_go_back_when_the_device_goes() {
    let Some(mut layer) = layer() else { return };
    layer.frames.importer = Importer::new(import_by_upload);
    let mut a = SurfaceSession::new(&layer);
    a.section(
        output_rect(0, 0, A.0, A.1),
        5,
        &[(nv12(&i420(17, 13, 4)), (5, 3), surface_rect(0, 0, 17, 13))],
    );
    let _ = layer.pass("a");
    assert_eq!(layer.frames.importer.held(), 1, "held after its pass");
    // As a lost device: wgpu takes it as lost, and the layer ends.
    layer.frames.device.destroy();
    drop(layer);
    a.assert_released("the device went");
}

/// A poll that panics, as wgpu's does on a lost device.
fn lost_device_poll(_device: &wgpu::Device) {
    panic!("Parent device is lost");
}

/// Task 8.3 review: the device found lost while held surfaces are released
/// (the poll panics, `Importer::release`) fails the pass with that reason,
/// which ends the layer; the held surface goes back to its decoder when the
/// layer is dropped.
#[test]
fn a_device_lost_while_held_surfaces_are_released_ends_the_layer() {
    let Some(mut layer) = layer() else { return };
    layer.frames.importer = Importer::new(import_by_upload).polling(lost_device_poll);
    let mut a = SurfaceSession::new(&layer);
    a.section(
        output_rect(0, 0, A.0, A.1),
        5,
        &[(nv12(&i420(17, 13, 4)), (5, 3), surface_rect(0, 0, 17, 13))],
    );
    let _ = layer.pass("a");
    assert_eq!(layer.frames.importer.held(), 1, "held after its pass");
    let failure = layer
        .frames
        .pass(&layer.stores, Some("a"), &mut layer.clock)
        .err()
        .expect("the poll fails the pass");
    assert!(
        matches!(&failure, PassFailure::Release(why) if why.contains("Parent device is lost")),
        "{failure:?}"
    );
    assert!(
        failure.to_string().starts_with("the GPU device failed: "),
        "{failure}"
    );
    drop(layer);
    a.assert_released("the layer ended");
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
        queued.push(Arc::downgrade(&avc420(&surface).picture));
        Writer::new(8, 8).section(&[&store], vec![Step::Picture(surface)]);
        stores.push(store);
    }
    let failure = layer
        .frames
        .pass(&layer.stores, Some("failing"), &mut layer.clock)
        .err()
        .expect("the AVC444 update fails the pass");
    assert!(failure.to_string().contains("session failing"), "{failure}");
    // What `RendererEnd` does when the render thread returns the failure.
    layer.stores.renderer_ended();
    assert!(queued.iter().all(|picture| picture.upgrade().is_none()));
    assert!(stores.iter().all(|store| !store.has_queued_pictures()));
}

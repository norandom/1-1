//! The render thread's pass over every session (spec rdp-h264-zero-copy,
//! task 3.4), on a real GPU without a window: what is taken from each store,
//! and what a present of the visible session shows, drawn at 1:1 into a
//! texture and read back. Skipped with a note on machines without a GPU,
//! and on wgpu's GL backend, which cannot build the present pipeline.

use super::*;
use crate::renderer::session_picture::model::ModelSession;
use crate::renderer::session_picture::testing::{
    Step, Writer, i420, nv12, op, output_rect, present_gpu, read_back, surface_rect,
};

/// The frames of a layer, its registry of stores, and the present clock.
struct Layer {
    frames: Frames,
    stores: Arc<DisplayPathState>,
    clock: PresentClock,
}

/// `Frames::new` builds the present pipeline, so every test here needs a
/// GPU that can (`present_gpu`): it skips, with the reason, on GL.
fn layer() -> Option<Layer> {
    let (device, queue) = present_gpu()?;
    Some(Layer {
        frames: Frames::new(device, queue, wgpu::TextureFormat::Rgba8Unorm),
        stores: DisplayPathState::new(Path::Native, Reason::Available),
        clock: PresentClock::default(),
    })
}

impl Layer {
    /// One wake of the render loop while the window has no size.
    fn minimized(&mut self) {
        self.clock.hidden();
        self.frames
            .drain(&self.stores)
            .expect("the pictures are taken");
    }

    fn pass(&mut self, visible: &str) -> Pass {
        self.frames
            .pass(&self.stores, Some(visible), &mut self.clock)
            .expect("the pass succeeds")
    }

    /// What a present of `pass` shows for `visible`, whose frame is `size`,
    /// at 1:1 with nearest sampling.
    fn presented(&self, visible: &str, size: (u32, u32), pass: &Pass) -> Vec<u8> {
        let (width, height) = size;
        let target = self.frames.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("present"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let whole = rect(0.0, 0.0, f64::from(width), f64::from(height));
        let view = View {
            session: Some(visible.to_owned()),
            dest: whole,
            source: whole,
            smooth: false,
            background: [7, 7, 7],
        };
        self.frames.draw(
            &target.create_view(&Default::default()),
            &view,
            size,
            pass.shown,
        );
        read_back(&self.frames.device, &self.frames.queue, &target)
    }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// `shown` equals `expected`, or the first differing pixel is named.
fn assert_shows(shown: &[u8], expected: &[u8], width: u32, step: &str) {
    assert_eq!(shown.len(), expected.len(), "{step}: size");
    if let Some(at) = shown
        .chunks(4)
        .zip(expected.chunks(4))
        .position(|(got, want)| got != want)
    {
        panic!(
            "{step}: pixel ({}, {}) shows {:?}, expected {:?}",
            at as u32 % width,
            at as u32 / width,
            &shown[at * 4..at * 4 + 4],
            &expected[at * 4..at * 4 + 4]
        );
    }
}

/// Two sessions, one that gets pictures and one that never does, switched
/// back and forth while both receive updates. The picture session's queue is
/// drained while hidden and it shows exactly its model; the other goes
/// through the shared texture as before: its whole frame when it comes on
/// screen, its damage while shown, nothing taken while hidden.
#[test]
fn two_sessions_show_their_own_pixels_across_switches() {
    let Some(mut layer) = layer() else { return };
    const A: (u32, u32) = (40, 30);
    const B: (u32, u32) = (36, 20);
    let (a, a_model, b) = (
        SharedFrame::new(A.0, A.1),
        SharedFrame::new(A.0, A.1),
        SharedFrame::new(B.0, B.1),
    );
    layer.stores.register("a", &a);
    layer.stores.register("b", &b);
    let (mut a_writer, mut b_writer) = (Writer::new(A.0, A.1), Writer::new(B.0, B.1));
    let a_stores = [a.as_ref(), a_model.as_ref()];
    let mut model = ModelSession::default();
    let shows_model = |layer: &Layer, pass: &Pass, model: &ModelSession, step: &str| {
        let picture = model.picture().expect("the model has a picture");
        assert_eq!(pass.shown, Shown::SessionPicture, "{step}");
        assert_shows(&layer.presented("a", A, pass), picture.rgba(), A.0, step);
    };
    let shows_frame = |layer: &Layer, pass: &Pass, id: &str, store: &SharedFrame, step: &str| {
        let full = store.take_full();
        assert_eq!(pass.shown, Shown::SharedTexture, "{step}");
        let size = (full.frame_width, full.frame_height);
        assert_shows(&layer.presented(id, size, pass), &full.data, size.0, step);
    };

    // A on screen, no pictures yet: the shared texture.
    a_writer.section(&a_stores, vec![Step::Rgba(output_rect(0, 0, 40, 30), 1)]);
    b_writer.section(&[&b], vec![Step::Rgba(output_rect(0, 0, 36, 20), 2)]);
    let mut pass = layer.pass("a");
    model.take(&a_model).expect("no pictures");
    assert!(model.picture().is_none());
    assert_eq!(pass.content, Content::Changed);
    shows_frame(&layer, &pass, "a", &a, "a without pictures");
    assert!(b.has_pending_damage(), "hidden B keeps its damage");

    // A's first picture while it is on screen.
    a_writer.section(
        &a_stores,
        vec![
            Step::Rgba(output_rect(0, 0, 10, 5), 3),
            Step::Picture(op(i420(17, 13, 1), (4, 3), &[surface_rect(0, 0, 17, 13)])),
        ],
    );
    b_writer.section(&[&b], vec![Step::Rgba(output_rect(1, 1, 5, 5), 4)]);
    pass = layer.pass("a");
    model.take(&a_model).expect("an AVC420 picture");
    assert_eq!(pass.content, Content::Changed);
    assert!(!a.has_queued_pictures());
    shows_model(&layer, &pass, &model, "a's first picture");
    assert!(b.has_pending_damage());

    // B on screen; A gets pictures while hidden.
    a_writer.section(
        &a_stores,
        vec![
            Step::Picture(op(i420(21, 11, 2), (15, 10), &[surface_rect(2, 1, 21, 11)])),
            Step::Picture(op(
                nv12(&i420(9, 25, 3)),
                (30, 2),
                &[surface_rect(0, 0, 9, 25)],
            )),
            Step::Rgba(output_rect(16, 12, 20, 14), 5),
        ],
    );
    pass = layer.pass("b");
    model.take(&a_model).expect("AVC420 pictures");
    assert!(!a.has_queued_pictures(), "drained while hidden");
    assert!(!b.has_pending_damage(), "the whole frame took the damage");
    shows_frame(&layer, &pass, "b", &b, "b comes on screen");

    // B's damage while shown; A's pictures and RGBA while hidden.
    b_writer.section(&[&b], vec![Step::Rgba(output_rect(10, 10, 20, 15), 6)]);
    a_writer.section(
        &a_stores,
        vec![
            Step::Picture(op(i420(13, 13, 4), (10, 8), &[surface_rect(0, 0, 13, 13)])),
            Step::Rgba(output_rect(12, 10, 14, 25), 7),
        ],
    );
    pass = layer.pass("b");
    model.take(&a_model).expect("an AVC420 picture");
    assert_eq!(pass.content, Content::Changed);
    assert!(!a.has_queued_pictures());
    assert!(!b.has_pending_damage(), "the damage was taken");
    shows_frame(&layer, &pass, "b", &b, "b's damage");

    // Back to A; B's damage waits while hidden.
    b_writer.section(&[&b], vec![Step::Rgba(output_rect(0, 15, 36, 20), 8)]);
    pass = layer.pass("a");
    model.take(&a_model).expect("nothing new");
    assert_eq!(pass.content, Content::Changed, "a switch");
    shows_model(&layer, &pass, &model, "a again");
    assert!(b.has_pending_damage());

    // B again: its whole frame, with the damage written while hidden.
    pass = layer.pass("b");
    assert!(!b.has_pending_damage());
    shows_frame(&layer, &pass, "b", &b, "b again");

    pass = layer.pass("b");
    assert_eq!(pass.content, Content::Unchanged, "nothing to present");

    // The passes hold only the visible session's store, B's.
    assert_eq!(layer.frames.sessions.len(), 1);
    drop((a, a_model));
    pass = layer.pass("b");
    assert!(layer.frames.sessions.is_empty(), "released with its store");
    shows_frame(&layer, &pass, "b", &b, "b after a closed");
}

/// A store replaced under the same session id loses the old store's
/// picture and comes on screen through the shared texture, whole.
#[test]
fn a_replaced_store_shows_through_the_shared_texture_again() {
    let Some(mut layer) = layer() else { return };
    let first = SharedFrame::new(16, 8);
    layer.stores.register("a", &first);
    let mut writer = Writer::new(16, 8);
    writer.section(
        &[&first],
        vec![
            Step::Rgba(output_rect(0, 0, 16, 8), 1),
            Step::Picture(op(i420(8, 8, 1), (0, 0), &[surface_rect(0, 0, 8, 8)])),
        ],
    );
    assert_eq!(layer.pass("a").shown, Shown::SessionPicture);
    let second = SharedFrame::new(16, 8);
    Writer::new(16, 8).section(&[&second], vec![Step::Rgba(output_rect(0, 0, 16, 8), 2)]);
    layer.stores.register("a", &second);
    let pass = layer.pass("a");
    assert!(layer.frames.sessions.is_empty(), "the old picture is gone");
    assert_eq!(pass.content, Content::Changed);
    assert_eq!(pass.shown, Shown::SharedTexture);
    let full = second.take_full();
    assert_shows(
        &layer.presented("a", (16, 8), &pass),
        &full.data,
        16,
        "the new store",
    );
    drop(first);
}

/// The visible session's picture times its present; a hidden session's
/// pictures are never timed.
#[test]
fn only_the_visible_sessions_picture_is_timed() {
    let Some(mut layer) = layer() else { return };
    let (a, b) = (SharedFrame::new(8, 8), SharedFrame::new(8, 8));
    layer.stores.register("a", &a);
    layer.stores.register("b", &b);
    let push = |store: &SharedFrame, at: Option<Instant>| {
        let mut guard = store.begin_write();
        guard.update_rect(0, 0, 2, 2, &[9; 16], 8);
        guard
            .push_pictures(
                vec![op(i420(4, 4, 1), (4, 4), &[surface_rect(0, 0, 4, 4)])],
                Default::default(),
            )
            .expect("room");
        if let Some(at) = at {
            guard.note_received(at);
        }
        drop(guard);
        store.mark_dirty();
    };
    push(&a, None);
    push(&b, None);
    let _ = layer.pass("a");
    assert_eq!(layer.frames.sessions.len(), 2);
    assert_eq!(layer.clock.presented(), None, "a switch is not timed");

    let early = Instant::now();
    push(&b, Some(early));
    let pass = layer.pass("a");
    assert_eq!(
        pass.content,
        Content::Unchanged,
        "only a hidden session changed"
    );
    assert_eq!(layer.clock.presented(), None);

    let late = Instant::now();
    push(&a, Some(late));
    let pass = layer.pass("a");
    assert_eq!(pass.content, Content::Changed);
    assert_eq!(layer.clock.presented(), Some(late));
}

/// While the window has no size the pictures of every session are still
/// taken. What the visible session's own picture took meanwhile is shown by
/// the first pass after the restore, once and untimed; when another session
/// is on screen at the restore, it comes on screen as after any switch.
#[test]
fn a_restored_window_shows_what_the_visible_picture_took_while_minimized() {
    let Some(mut layer) = layer() else { return };
    let (a, a_model, b) = (
        SharedFrame::new(24, 16),
        SharedFrame::new(24, 16),
        SharedFrame::new(8, 8),
    );
    layer.stores.register("a", &a);
    layer.stores.register("b", &b);
    let a_stores = [a.as_ref(), a_model.as_ref()];
    let (mut a_writer, mut b_writer) = (Writer::new(24, 16), Writer::new(8, 8));
    let mut model = ModelSession::default();
    a_writer.section(
        &a_stores,
        vec![
            Step::Rgba(output_rect(0, 0, 24, 16), 1),
            Step::Picture(op(i420(11, 9, 1), (5, 3), &[surface_rect(0, 0, 11, 9)])),
        ],
    );
    b_writer.section(
        &[&b],
        vec![Step::Picture(op(
            i420(8, 8, 2),
            (0, 0),
            &[surface_rect(0, 0, 8, 8)],
        ))],
    );
    let mut pass = layer.pass("a");
    model.take(&a_model).expect("an AVC420 picture");
    let shown = |layer: &Layer, pass: &Pass, model: &ModelSession, step: &str| {
        let picture = model.picture().expect("the model has a picture");
        assert_eq!(pass.shown, Shown::SessionPicture, "{step}");
        assert_shows(
            &layer.presented("a", (24, 16), pass),
            picture.rgba(),
            24,
            step,
        );
    };
    shown(&layer, &pass, &model, "a on screen");

    // Minimized: both sessions get pictures and RGBA.
    a_writer.section_received(
        &a_stores,
        vec![
            Step::Picture(op(i420(9, 7, 3), (12, 6), &[surface_rect(0, 0, 9, 7)])),
            Step::Rgba(output_rect(0, 0, 4, 4), 2),
        ],
        Instant::now(),
    );
    b_writer.section(&[&b], vec![Step::Rgba(output_rect(0, 0, 2, 2), 3)]);
    layer.minimized();
    assert!(!a.has_queued_pictures() && !b.has_queued_pictures());
    assert!(!a.has_pending_damage() && !b.has_pending_damage());
    model.take(&a_model).expect("an AVC420 picture");

    pass = layer.pass("a");
    assert_eq!(
        pass.content,
        Content::Changed,
        "the restore shows the change"
    );
    shown(&layer, &pass, &model, "restored");
    assert_eq!(layer.clock.presented(), None, "not timed");
    pass = layer.pass("a");
    assert_eq!(pass.content, Content::Unchanged, "shown once");

    // Minimized again; B is on screen at the restore.
    a_writer.section(&a_stores, vec![Step::Rgba(output_rect(20, 12, 24, 16), 4)]);
    layer.minimized();
    model.take(&a_model).expect("damage only");
    pass = layer.pass("b");
    assert_eq!(pass.content, Content::Changed, "a switch");
    assert_eq!(pass.shown, Shown::SessionPicture);
    pass = layer.pass("b");
    assert_eq!(
        pass.content,
        Content::Unchanged,
        "A's change does not linger"
    );
    pass = layer.pass("a");
    assert_eq!(pass.content, Content::Changed, "a switch");
    shown(&layer, &pass, &model, "a after b");
}

/// A session on screen through the shared texture whose first picture
/// arrives while the window has no size shows its picture on the first pass
/// after the restore, untimed.
#[test]
fn a_first_picture_that_arrives_while_minimized_shows_on_restore() {
    let Some(mut layer) = layer() else { return };
    let (c, c_model) = (SharedFrame::new(20, 12), SharedFrame::new(20, 12));
    layer.stores.register("c", &c);
    let c_stores = [c.as_ref(), c_model.as_ref()];
    let mut writer = Writer::new(20, 12);
    let mut model = ModelSession::default();
    writer.section(&c_stores, vec![Step::Rgba(output_rect(0, 0, 20, 12), 1)]);
    let mut pass = layer.pass("c");
    model.take(&c_model).expect("no pictures");
    assert_eq!(pass.shown, Shown::SharedTexture);
    let full = c.take_full();
    assert_shows(
        &layer.presented("c", (20, 12), &pass),
        &full.data,
        20,
        "shared",
    );

    writer.section_received(
        &c_stores,
        vec![
            Step::Rgba(output_rect(0, 0, 6, 3), 2),
            Step::Picture(op(i420(7, 11, 1), (4, 1), &[surface_rect(0, 0, 7, 11)])),
        ],
        Instant::now(),
    );
    layer.minimized();
    assert!(
        layer.frames.sessions.contains_key("c"),
        "made while minimized"
    );
    model.take(&c_model).expect("an AVC420 picture");

    pass = layer.pass("c");
    assert_eq!(
        pass.content,
        Content::Changed,
        "the restore shows the picture"
    );
    assert_eq!(pass.shown, Shown::SessionPicture);
    let picture = model.picture().expect("started");
    assert_shows(
        &layer.presented("c", (20, 12), &pass),
        picture.rgba(),
        20,
        "restored",
    );
    assert_eq!(layer.clock.presented(), None, "not timed");
}

/// AVC444 updates (task 4.2) through the render thread's passes: a first
/// picture made of one, more of them with AVC420 between, each present
/// showing what the model shows; the surface's 4:4:4 picture read back
/// through the store, served by a pass, equal to the model's. An update
/// that keeps a 4:4:4 picture the GPU does not hold ends the layer with a
/// reason.
#[test]
fn avc444_updates_are_drawn_and_their_pictures_read_back() {
    use ironrdp_egfx::avc444::Avc444Layout;

    use crate::renderer::picture::{Avc444Start, Picture, SurfaceId};
    use crate::renderer::session_picture::testing::{avc444_op, avc444_view};

    let Some(mut layer) = layer() else { return };
    let (a, model_store) = (SharedFrame::new(24, 20), SharedFrame::new(24, 20));
    layer.stores.register("a", &a);
    let mut model = ModelSession::default();
    let mut writer = Writer::new(24, 20);
    let update = |start, seed| {
        avc444_op(
            7,
            (19, 15),
            (3, 2),
            start,
            Some(avc444_view(
                Picture::Planes(i420(32, 16, seed)),
                &[surface_rect(0, 0, 19, 15)],
            )),
            Some((
                Avc444Layout::V2,
                avc444_view(
                    Picture::Planes(nv12(&i420(19, 15, seed + 1))),
                    &[surface_rect(3, 1, 15, 11), surface_rect(9, 9, 9, 13)],
                ),
            )),
        )
    };
    writer.section(
        &[&a, &model_store],
        vec![
            Step::Rgba(output_rect(0, 0, 24, 20), 1),
            Step::Picture(update(Avc444Start::New, 2)),
        ],
    );
    let pass = layer.pass("a");
    model.take(&model_store).expect("the model takes AVC444");
    let shown = |model: &ModelSession| model.picture().expect("started").rgba().to_vec();
    assert_shows(
        &layer.presented("a", (24, 20), &pass),
        &shown(&model),
        24,
        "first",
    );
    writer.section(
        &[&a, &model_store],
        vec![
            Step::Picture(op(i420(8, 8, 4), (0, 0), &[surface_rect(0, 0, 8, 8)])),
            Step::Picture(update(Avc444Start::Kept, 5)),
            Step::Rgba(output_rect(10, 10, 14, 12), 6),
        ],
    );
    let pass = layer.pass("a");
    model.take(&model_store).expect("the model takes AVC444");
    assert_shows(
        &layer.presented("a", (24, 20), &pass),
        &shown(&model),
        24,
        "second",
    );

    // The 4:4:4 picture, read back as the tap does, served by a pass.
    let reader = {
        let a = Arc::clone(&a);
        let seen = layer.stores.wake().wait(u64::MAX, Duration::ZERO);
        let reader =
            std::thread::spawn(move || a.read_back_avc444(SurfaceId(7), Duration::from_secs(30)));
        assert_ne!(
            layer.stores.wake().wait(seen, Duration::from_secs(30)),
            seen,
            "filed"
        );
        reader
    };
    let _ = layer.pass("a");
    let texels = reader.join().expect("no panic").expect("read back");
    assert_eq!(
        Some(texels),
        model
            .picture()
            .and_then(|picture| picture.avc444_texels(SurfaceId(7)))
    );

    // Keeping a picture the GPU does not hold.
    writer.section(
        &[&a],
        vec![Step::Picture(avc444_op(
            8,
            (4, 4),
            (0, 0),
            Avc444Start::Kept,
            None,
            Some((
                Avc444Layout::V1,
                avc444_view(Picture::Planes(i420(4, 4, 9)), &[surface_rect(0, 0, 4, 4)]),
            )),
        ))],
    );
    let failure = layer
        .frames
        .pass(&layer.stores, Some("a"), &mut layer.clock)
        .err()
        .expect("the pass fails");
    assert!(failure.to_string().contains("session a"), "{failure}");
    assert!(
        matches!(
            failure.session_error(),
            Some(SessionPictureError::Avc444 { surface: 8, .. })
        ),
        "{failure}"
    );
}

mod read_backs;

mod surfaces;

#[cfg(windows)]
mod imports;

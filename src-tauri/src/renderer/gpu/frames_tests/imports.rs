//! The Windows hardware decoder's pictures on the render thread with the
//! platform's import (spec rdp-h264-zero-copy, task 8.3): drawn from the
//! imported pool texture as the model draws their downloads, and given back
//! to the decoder's pool only once the GPU has read them, or when the layer
//! ends. On the decoder's adapter, chosen by its LUID; skipped only where
//! the machine has no hardware H.264 decoder (`hardware_decoder_or_skip`).

use super::*;
use crate::rdp::h264::connection::tests::access_units;
use crate::rdp::h264::media_foundation::Decoder;
use crate::rdp::h264::media_foundation::testing::{TINY, TINY_SIZE, hardware_decoder_or_skip};
use crate::rdp::h264::picture::PictureDecoder;
use crate::renderer::picture::{OutputPoint, Picture, PictureOp};
use crate::renderer::session_picture::testing::gpu_on;

/// A layer on the device of the decoder's adapter, with the platform's
/// import, and the decoder; `None` where the machine has no hardware
/// decoder.
fn decoding_layer() -> Option<(Layer, Decoder)> {
    let (adapter, decoder) = hardware_decoder_or_skip()?;
    let (device, queue) = gpu_on(adapter.luid);
    let layer = Layer {
        frames: Frames::new(device, queue, wgpu::TextureFormat::Rgba8Unorm),
        stores: DisplayPathState::new(Path::Native, Reason::Available),
        clock: PresentClock::default(),
    };
    Some((layer, decoder))
}

const SIZE: (u32, u32) = (TINY_SIZE.width, TINY_SIZE.height);

/// A store for session "a" of the fixture's size on `layer`, and the same
/// for the model.
fn sessions(layer: &Layer) -> (Arc<SharedFrame>, Arc<SharedFrame>) {
    let store = SharedFrame::new(SIZE.0, SIZE.1);
    layer.stores.register("a", &store);
    (store, SharedFrame::new(SIZE.0, SIZE.1))
}

/// The decoder's next picture, which must be a surface, over the whole
/// frame, written to `stores`; and the picture, to watch.
fn write_picture(
    decoder: &mut Decoder,
    unit: &[u8],
    stores: &[&SharedFrame],
) -> std::sync::Weak<Picture> {
    write(decoder.decode(unit).expect("a picture"), stores)
}

/// `picture`, which must be a surface, over the whole frame, written to
/// `stores`; and the picture, to watch.
fn write(picture: Picture, stores: &[&SharedFrame]) -> std::sync::Weak<Picture> {
    let picture = Arc::new(picture);
    assert!(matches!(*picture, Picture::Surface(_)), "a surface");
    let watched = Arc::downgrade(&picture);
    let op = PictureOp {
        picture,
        view: PictureView::Avc420,
        surface_origin: OutputPoint { x: 0, y: 0 },
        rects: vec![surface_rect(
            0,
            0,
            TINY_SIZE.width as u16,
            TINY_SIZE.height as u16,
        )],
    };
    Writer::new(SIZE.0, SIZE.1).section(stores, vec![Step::Picture(op)]);
    watched
}

/// The keep-alive with the real pool: after the pass that imported it, the
/// picture is still held and its pool texture still lent, though the pass
/// let go of its update; the session shows it as the model shows its
/// download; once the GPU has done everything (the present's read-back
/// waits for that), the texture is back in the pool. Every picture of the
/// fixture, so the pool texture and the fence opened first are used again.
#[test]
fn an_imported_picture_goes_back_to_its_pool_once_the_gpu_read_it() {
    let Some((mut layer, mut decoder)) = decoding_layer() else {
        return;
    };
    let (store, model_store) = sessions(&layer);
    let mut model = ModelSession::default();
    for (index, unit) in access_units(TINY).iter().enumerate() {
        let watched = write_picture(&mut decoder, unit, &[&store, &model_store]);
        model.take(&model_store).expect("AVC420");
        let pass = layer.pass("a");
        assert_eq!(store.import_failure(), None, "#{index}: imported");
        assert_eq!(layer.frames.importer.held(), 1, "#{index}: held");
        assert!(watched.upgrade().is_some(), "#{index}: held");
        assert_eq!(
            decoder.pool_counts(),
            Some((1, 1)),
            "#{index}: not back before the GPU read it"
        );
        let shown = layer.presented("a", SIZE, &pass);
        assert_shows(
            &shown,
            model.picture().expect("started").rgba(),
            SIZE.0,
            &format!("#{index}"),
        );
        assert_eq!(layer.frames.importer.held(), 0, "#{index}: read");
        assert!(watched.upgrade().is_none(), "#{index}: let go of");
        assert_eq!(decoder.pool_counts(), Some((1, 0)), "#{index}: back");
    }
    assert_eq!(
        layer.frames.importer.opened().dx12().counts(),
        (1, 1),
        "one texture and one fence, each opened once"
    );
    // The layer goes with a texture and a fence opened, before the decoder:
    // the fence keeps wgpu's device until it is closed (`dx12::Fence`).
    drop(layer);
}

/// When the layer ends with imported pictures held (its device goes with
/// it, lost or not), they go back to their pool: nothing keeps a pool
/// texture for ever.
#[test]
fn held_pictures_go_back_to_their_pool_when_the_layer_ends() {
    let Some((mut layer, mut decoder)) = decoding_layer() else {
        return;
    };
    let (store, _) = sessions(&layer);
    let units = access_units(TINY);
    let first = write_picture(&mut decoder, units[0], &[&store]);
    let _ = layer.pass("a");
    let second = write_picture(&mut decoder, units[1], &[&store]);
    let _ = layer.pass("a");
    assert!(layer.frames.importer.held() >= 1, "the last one is held");
    assert!(second.upgrade().is_some());
    let lent = decoder.pool_counts().map(|(_, lent)| lent);
    assert!(lent >= Some(1), "{lent:?} lent");
    drop(layer);
    assert!(first.upgrade().is_none() && second.upgrade().is_none());
    assert_eq!(decoder.pool_counts().map(|(_, lent)| lent), Some(0), "back");
}

/// Task 8.3 review: the layer ends while a submit waits for a decoder's
/// fence value that never comes (its device removed after the flush, made
/// here by a picture that waits for a value the decoder never signals). The
/// layer's drop ends the wait, after up to a second's wait on the CPU,
/// before its queue goes: the end completes, and the picture goes back to
/// its pool. Bounded: a hang ends the test as a failure (`within`).
#[test]
fn the_layer_ends_although_a_fence_value_never_arrives() {
    use crate::renderer::import::dx12::{UNBLOCKED_AFTER, delayed};
    use crate::renderer::picture::{SurfaceHandle, checked_download};
    use crate::renderer::session_picture::testing::{FakeSurface, within};

    within(std::time::Duration::from_secs(40), || {
        let Some((mut layer, mut decoder)) = decoding_layer() else {
            return;
        };
        let (store, _) = sessions(&layer);
        let Picture::Surface(decoded) = decoder.decode(access_units(TINY)[0]).expect("a picture")
        else {
            panic!("a surface");
        };
        let Some(SurfaceHandle::SharedNv12(shared)) = decoded.handle() else {
            panic!("a shared NV12 handle");
        };
        let stalled = FakeSurface::new(checked_download(decoded.as_ref()).expect("downloads"))
            .with_handle(delayed(shared, 1000));
        let watched = write(Picture::Surface(Box::new(stalled)), &[&store]);
        let _ = layer.pass("a");
        assert_eq!(store.import_failure(), None, "imported");
        assert_eq!(layer.frames.importer.held(), 1, "waits on the GPU");
        let started = std::time::Instant::now();
        drop(layer);
        let (_, wait) = UNBLOCKED_AFTER;
        assert!(
            started.elapsed() >= wait,
            "the end waited for the decoder first: {:?}",
            started.elapsed()
        );
        assert!(watched.upgrade().is_none(), "back to its pool");
    });
}

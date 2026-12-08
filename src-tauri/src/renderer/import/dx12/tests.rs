//! The Windows handle and its import (tasks 8.2 and 8.3).
//!
//! The import's tests that need the hardware decoder make it with
//! `hardware_decoder_or_skip`, which skips only where the machine has no
//! hardware H.264 decoder (and fails then with `ONE_ONE_REQUIRE_HW_H264=1`),
//! and make the layer's device on the decoder's adapter, chosen by its LUID
//! (`gpu_on`). CI's Windows runners have only the software adapter: there
//! they skip, and the tests of handles that open nowhere still run.

use super::*;
use crate::rdp::h264::connection::tests::access_units;
use crate::rdp::h264::media_foundation::testing::{
    SMALL, SMALL_SIZE, TINY, TINY_SIZE, hardware_decoder_or_skip, software_adapter,
};
use crate::rdp::h264::picture::PictureDecoder;
use crate::renderer::import::{Importer, Opened as LayerOpened};
use crate::renderer::picture::{DecoderSurface, OutputPoint, Picture, checked_download};
use crate::renderer::session_picture::FORMAT;
use crate::renderer::session_picture::testing::{
    FakeSurface, gpu, gpu_on, gpu_with, i420, nv12, read_back, surface_rect, within,
};
use crate::renderer::yuv::YuvConverter;

#[test]
fn a_pool_texture_has_even_sides_and_an_id_of_its_own() {
    let size = |width, height| PictureSize { width, height };
    for refused in [size(17, 14), size(18, 13), size(0, 14), size(18, 0)] {
        assert!(
            SharedTexture::new(test_nt_handle(), refused).is_none(),
            "{refused:?}"
        );
    }
    let first = SharedTexture::new(test_nt_handle(), size(18, 14)).expect("even sides");
    let second = SharedTexture::new(test_nt_handle(), size(18, 14)).expect("even sides");
    let fence = SharedFence::new(test_nt_handle());
    assert_eq!(first.size, size(18, 14));
    assert_ne!(first.id, second.id);
    assert_ne!(fence.id, first.id);
    assert_ne!(fence.id, second.id);
    assert_ne!(first.handle.as_raw_handle(), fence.handle.as_raw_handle());
}

#[test]
fn a_picture_shares_its_pool_texture_and_fence() {
    let texture = Arc::new(
        SharedTexture::new(
            test_nt_handle(),
            PictureSize {
                width: 4,
                height: 2,
            },
        )
        .expect("even sides"),
    );
    let fence = Arc::new(SharedFence::new(test_nt_handle()));
    let picture = SharedNv12::new(Arc::clone(&texture), FencePoint::new(Arc::clone(&fence), 3));
    assert_eq!(picture.texture.id, texture.id);
    assert_eq!(picture.ready.fence.id, fence.id);
    assert_eq!(picture.ready.value, 3);
    assert_eq!(Arc::strong_count(&texture), 2, "the pool and the picture");
    drop(picture);
    assert_eq!(Arc::strong_count(&texture), 1, "the pool alone again");
    assert_eq!(Arc::strong_count(&fence), 1);
}

/// The layer's side on the decoder's adapter: a device made as the layer
/// makes its own, the converter, and the platform's import.
struct Layer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    converter: YuvConverter,
    importer: Importer,
}

impl Layer {
    /// On the adapter `luid` names, which must have NV12 textures.
    fn on(luid: AdapterLuid) -> Self {
        let (device, queue) = gpu_on(luid);
        assert!(
            device
                .features()
                .contains(wgpu::Features::TEXTURE_FORMAT_NV12),
            "the decoder's adapter has no NV12 textures, so its pictures cannot be imported"
        );
        let converter = YuvConverter::new(&device, FORMAT);
        Self {
            device,
            queue,
            converter,
            importer: Importer::new(LayerOpened::import),
        }
    }

    /// A target for the whole of a picture of `size`.
    fn target(&self, size: PictureSize) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("converted"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    }

    /// `surface` imported and converted whole, read back as RGBA, with the
    /// wgpu texture its planes are views of. The conversion is submitted
    /// right after the import, as the render thread does.
    fn imported(&self, surface: &dyn DecoderSurface) -> (Vec<u8>, wgpu::Texture) {
        let size = surface.visible_size();
        let target = self.target(size);
        let planes = self
            .importer
            .import(&self.device, &self.queue, surface)
            .unwrap_or_else(|error| panic!("the decoder's picture is imported: {error}"));
        let texture = planes.luma.texture().clone();
        self.converter.convert_views(
            &self.device,
            &self.queue,
            &planes.views(surface.matrix()),
            &[whole(size)],
            OutputPoint { x: 0, y: 0 },
            &target,
        );
        (read_back(&self.device, &self.queue, &target), texture)
    }

    /// `surface`'s download converted whole, read back as RGBA.
    fn downloaded(&mut self, surface: &dyn DecoderSurface) -> Vec<u8> {
        let size = surface.visible_size();
        let target = self.target(size);
        let frame = checked_download(surface).expect("the picture downloads as announced");
        self.converter
            .convert_planes(
                &self.device,
                &self.queue,
                &frame,
                &[whole(size)],
                OutputPoint { x: 0, y: 0 },
                &target,
            )
            .expect("the download converts");
        read_back(&self.device, &self.queue, &target)
    }

    /// The textures and fences the import keeps open.
    fn opened(&self) -> (usize, usize) {
        self.importer.opened().dx12().counts()
    }
}

/// The whole of a picture of `size`.
fn whole(size: PictureSize) -> crate::renderer::picture::SurfaceRect {
    let side = |side: u32| u16::try_from(side).expect("a fixture's side");
    surface_rect(0, 0, side(size.width), side(size.height))
}

/// `picture`, which must be a surface.
fn surface(picture: Picture) -> Box<dyn DecoderSurface> {
    match picture {
        Picture::Surface(surface) => surface,
        Picture::Planes(_) => panic!("a surface, not planes"),
    }
}

/// `imported` equals `downloaded`, or the first differing pixel is named.
fn assert_same_pixels(imported: &[u8], downloaded: &[u8], size: PictureSize, step: &str) {
    assert_eq!(imported.len(), downloaded.len(), "{step}: size");
    if let Some(at) = imported
        .chunks(4)
        .zip(downloaded.chunks(4))
        .position(|(imported, downloaded)| imported != downloaded)
    {
        panic!(
            "{step}: pixel ({}, {}) is {:?} imported and {:?} downloaded",
            at as u32 % size.width,
            at as u32 / size.width,
            &imported[at * 4..at * 4 + 4],
            &downloaded[at * 4..at * 4 + 4],
        );
    }
    assert!(
        imported.chunks(4).any(|pixel| pixel[..3] != [0, 0, 0]),
        "{step}: a picture, not an empty texture"
    );
}

/// Task 8.3, done-when: the hardware decoder's pictures, imported on a
/// device of the decoder's adapter and converted, are pixel for pixel what
/// their downloads convert to. Each picture is imported and converted right
/// after it was decoded, before anything else reads it, so the conversion
/// has to wait for the decoder's copy on the GPU (the probe of task 8.1 read
/// stale pictures without the wait). Both fixtures: 136x88 cropped from
/// 144x96 (its coded height differs from the visible one) and 96x64. The
/// first stream keeps every surface, so its pool makes a texture per
/// picture; the same stream again drops each surface after its read, so its
/// pictures reuse a pool texture opened before, with later values of the one
/// fence; a new size makes a new pool.
#[test]
fn imported_pictures_convert_to_what_their_downloads_convert_to() {
    let Some((adapter, mut decoder)) = hardware_decoder_or_skip() else {
        return;
    };
    eprintln!("decoder: {}", decoder.name());
    let mut layer = Layer::on(adapter.luid);
    let units = access_units(TINY);
    let mut kept = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let surface = surface(decoder.decode(unit).expect("a picture"));
        assert_eq!(surface.visible_size(), TINY_SIZE);
        let (imported, _) = layer.imported(surface.as_ref());
        let downloaded = layer.downloaded(surface.as_ref());
        assert_same_pixels(&imported, &downloaded, TINY_SIZE, &format!("#{index}"));
        kept.push(surface);
    }
    let made = units.len();
    assert_eq!(decoder.pool_counts(), Some((made, made)), "a texture each");
    assert_eq!(layer.opened(), (made, 1), "each opened once, one fence");
    drop(kept);

    for (index, unit) in units.iter().enumerate() {
        let surface = surface(decoder.decode(unit).expect("a picture"));
        let (imported, _) = layer.imported(surface.as_ref());
        let downloaded = layer.downloaded(surface.as_ref());
        assert_same_pixels(
            &imported,
            &downloaded,
            TINY_SIZE,
            &format!("reused #{index}"),
        );
    }
    assert_eq!(decoder.pool_counts(), Some((made, 0)), "nothing new made");
    assert_eq!(layer.opened(), (made, 1), "nothing opened again");

    for (index, unit) in access_units(SMALL).iter().enumerate() {
        let surface = surface(decoder.decode(unit).expect("a picture"));
        assert_eq!(surface.visible_size(), SMALL_SIZE);
        let (imported, _) = layer.imported(surface.as_ref());
        let downloaded = layer.downloaded(surface.as_ref());
        assert_same_pixels(
            &imported,
            &downloaded,
            SMALL_SIZE,
            &format!("96x64 #{index}"),
        );
    }
}

/// Task 8.3, the cache: a pool texture is opened once, however often its
/// pictures come back (the second picture's planes are views of the very
/// texture the first one's were); the cache does not keep the pool's
/// texture alive; and what was opened for a pool and a decoder that are gone
/// is forgotten at the next pass's sweep (`Importer::release`).
#[test]
fn a_pool_texture_is_opened_once_and_forgotten_when_its_pool_is_gone() {
    let Some((adapter, mut decoder)) = hardware_decoder_or_skip() else {
        return;
    };
    let layer = Layer::on(adapter.luid);
    let units = access_units(TINY);
    let first = surface(decoder.decode(units[0]).expect("a picture"));
    let (_, texture) = layer.imported(first.as_ref());
    drop(first);
    let second = surface(decoder.decode(units[1]).expect("a picture"));
    assert_eq!(decoder.pool_counts(), Some((1, 1)), "the one texture again");
    let (_, again) = layer.imported(second.as_ref());
    assert_eq!(again, texture, "the texture opened for the first picture");
    assert_eq!(layer.opened(), (1, 1));

    let Some(crate::renderer::picture::SurfaceHandle::SharedNv12(shared)) = second.handle() else {
        panic!("a shared NV12 handle");
    };
    let pool_texture = Arc::downgrade(shared.texture());
    drop((second, decoder));
    assert!(
        pool_texture.upgrade().is_none(),
        "the cache keeps no pool texture alive"
    );
    assert_eq!(layer.opened(), (1, 1), "kept until the sweep");
    layer
        .importer
        .release(&layer.device)
        .expect("the device is there");
    assert_eq!(layer.opened(), (0, 0), "forgotten");
}

/// Task 8.3: a handle of another kind (a file's) does not open on the
/// layer's device: the import gives an error, panics not, and keeps
/// nothing. Runs on any DX12 adapter, CI's software one included.
#[test]
fn a_handle_that_is_no_texture_does_not_open() {
    let Some((device, queue)) = gpu() else {
        eprintln!("skipped: no GPU adapter or device");
        return;
    };
    let opened = LayerOpened::default();
    let surface = FakeSurface::new(nv12(&i420(18, 14, 1))).with_handle(test_handle());
    let error = opened.import(&device, &queue, &surface).err();
    eprintln!("refused: {error:?}");
    assert!(
        matches!(
            error,
            Some(ImportError::NotOpened {
                what: "texture",
                ..
            })
        ),
        "{error:?}"
    );
    assert_eq!(opened.dx12().counts(), (0, 0), "nothing kept");
}

/// Task 8.3: the decoder's picture does not open on another adapter's
/// device (the software adapter's here): an import error, not a panic, and
/// the picture still downloads.
#[test]
fn a_picture_of_another_adapter_does_not_open() {
    let Some((_, mut decoder)) = hardware_decoder_or_skip() else {
        return;
    };
    let (device, queue) = gpu_on(software_adapter().luid);
    let surface = surface(decoder.decode(access_units(TINY)[0]).expect("a picture"));
    let opened = LayerOpened::default();
    let error = opened.import(&device, &queue, surface.as_ref()).err();
    eprintln!("refused: {error:?}");
    assert!(
        matches!(
            error,
            Some(ImportError::NotOpened {
                what: "texture",
                ..
            })
        ),
        "{error:?}"
    );
    assert_eq!(opened.dx12().counts(), (0, 0), "nothing kept");
    assert!(checked_download(surface.as_ref()).is_ok());
}

/// The handle of `surface`, a picture of the Windows decoder.
fn shared(surface: &dyn DecoderSurface) -> &SharedNv12 {
    match surface.handle() {
        Some(crate::renderer::picture::SurfaceHandle::SharedNv12(shared)) => shared,
        None => panic!("a shared NV12 handle"),
    }
}

/// Task 8.3: a handle that opens as another texture than announced (here a
/// pool texture of 136x88 announced as 96x64) is refused before wgpu sees
/// it: an import error, and nothing is kept.
#[test]
fn a_texture_of_another_size_than_announced_is_refused() {
    let Some((adapter, mut decoder)) = hardware_decoder_or_skip() else {
        return;
    };
    let layer = Layer::on(adapter.luid);
    let picture = surface(decoder.decode(access_units(TINY)[0]).expect("a picture"));
    let real = shared(picture.as_ref());
    let announced = SMALL_SIZE;
    let handle = real
        .texture
        .handle
        .try_clone()
        .expect("the handle is duplicated");
    let misdescribed = SharedNv12::new(
        Arc::new(SharedTexture::new(handle, announced).expect("even sides")),
        FencePoint::new(Arc::clone(&real.ready.fence), real.ready.value),
    );
    let opened = LayerOpened::default();
    let error = opened
        .dx12()
        .import(&layer.device, &layer.queue, &misdescribed, announced)
        .err();
    assert_eq!(error, Some(ImportError::WrongTexture { size: announced }));
    assert_eq!(opened.dx12().counts(), (0, 0), "nothing kept");
}

/// Task 8.3: on a device made without NV12 textures the decoder's texture
/// opens but is not wrapped: the import says why, panics not, and keeps
/// nothing; wgpu is not asked (it would refuse the format).
#[test]
fn a_device_without_nv12_textures_does_not_import() {
    let Some((adapter, mut decoder)) = hardware_decoder_or_skip() else {
        return;
    };
    let (device, queue) = gpu_with(adapter.luid, |_| wgpu::Features::empty());
    assert!(
        !device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
    );
    let picture = surface(decoder.decode(access_units(TINY)[0]).expect("a picture"));
    let opened = LayerOpened::default();
    let error = opened.import(&device, &queue, picture.as_ref()).err();
    assert_eq!(error, Some(ImportError::NoNv12));
    assert_eq!(opened.dx12().counts(), (0, 0), "nothing kept");
}

/// Task 8.3 on the streams of task 8.1 (ignored without them, as the
/// decoder's stream test): every picture of every `.264` file in
/// `ONE_ONE_H264_STREAMS`, imported and converted, is pixel for pixel what
/// its download converts to; each picture is dropped after its read, so the
/// pool's textures are used again and again, at sizes up to 3840x2160 and
/// with coded sizes above the visible ones (1366x768, 1428x1296).
#[test]
#[ignore = "needs a hardware H.264 decoder and H.264 streams"]
fn every_imported_picture_of_the_streams_is_its_download() {
    let directory = std::env::var("ONE_ONE_H264_STREAMS").expect("ONE_ONE_H264_STREAMS");
    let mut streams: Vec<_> = std::fs::read_dir(&directory)
        .expect("the stream directory")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "264"))
        .collect();
    streams.sort();
    assert!(!streams.is_empty(), "no stream in {directory}");
    let (adapter, _) = hardware_decoder_or_skip().expect("a hardware H.264 decoder");
    let mut layer = Layer::on(adapter.luid);
    for path in streams {
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let stream = std::fs::read(&path).expect("a readable stream");
        let units = access_units(&stream);
        let (_, mut decoder) = hardware_decoder_or_skip().expect("a hardware H.264 decoder");
        let mut size = None;
        for (index, unit) in units.iter().enumerate() {
            let picture = surface(decoder.decode(unit).expect("a picture"));
            let visible = picture.visible_size();
            let (imported, _) = layer.imported(picture.as_ref());
            let downloaded = layer.downloaded(picture.as_ref());
            assert_same_pixels(&imported, &downloaded, visible, &format!("{name} #{index}"));
            size = Some(visible);
        }
        eprintln!(
            "{name}: {} pictures imported equal to their downloads, {size:?}, pool {:?}, open {:?}",
            units.len(),
            decoder.pool_counts(),
            layer.opened(),
        );
    }
}

/// Only a texture as the decoder makes it is wrapped: each field wrong on
/// its own is refused. No GPU needed.
#[test]
fn only_a_shareable_nv12_texture_of_the_announced_size_is_wrapped() {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_DIMENSION_TEXTURE3D, D3D12_RESOURCE_FLAG_NONE,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC};

    let size = TINY_SIZE;
    let made = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size.width),
        Height: size.height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
        ..Default::default()
    };
    assert!(is_shared_nv12(&made, size), "as the decoder makes it");
    for (wrong, description) in [
        (
            "width",
            D3D12_RESOURCE_DESC {
                Width: made.Width + 2,
                ..made
            },
        ),
        (
            "height",
            D3D12_RESOURCE_DESC {
                Height: made.Height + 2,
                ..made
            },
        ),
        (
            "format",
            D3D12_RESOURCE_DESC {
                Format: DXGI_FORMAT_R8_UNORM,
                ..made
            },
        ),
        (
            "dimension",
            D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE3D,
                ..made
            },
        ),
        (
            "array size",
            D3D12_RESOURCE_DESC {
                DepthOrArraySize: 2,
                ..made
            },
        ),
        (
            "mips",
            D3D12_RESOURCE_DESC {
                MipLevels: 2,
                ..made
            },
        ),
        (
            "samples",
            D3D12_RESOURCE_DESC {
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 4,
                    Quality: 0,
                },
                ..made
            },
        ),
        (
            "no simultaneous access",
            D3D12_RESOURCE_DESC {
                Flags: D3D12_RESOURCE_FLAG_NONE,
                ..made
            },
        ),
        (
            "shaders denied",
            D3D12_RESOURCE_DESC {
                Flags: D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS
                    | D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE,
                ..made
            },
        ),
    ] {
        assert!(!is_shared_nv12(&description, size), "wrong {wrong}");
    }
}

/// Task 8.3 review: a picture whose fence value never arrives (its decoder's
/// device removed after the flush, made here by waiting for a value the
/// decoder never signals) does not stop the layer. The submit that samples
/// it waits on the GPU; the passes that follow see the fence stand still,
/// and after the stall time and a second's wait on the CPU set it from the
/// CPU: the GPU goes on, the picture goes back to its pool, a later picture
/// of that decoder is not imported any more (so the session moves to
/// planes), and the device is dropped without a hang. Bounded: a hang ends
/// the test as a failure (`within`).
#[test]
fn a_picture_whose_fence_value_never_arrives_does_not_hold_the_layer() {
    within(Duration::from_secs(40), || {
        let Some((adapter, mut decoder)) = hardware_decoder_or_skip() else {
            return;
        };
        let layer = Layer::on(adapter.luid);
        let units = access_units(TINY);
        let first = surface(decoder.decode(units[0]).expect("a picture"));
        let second = surface(decoder.decode(units[1]).expect("a picture"));
        let stalled = FakeSurface::new(checked_download(first.as_ref()).expect("downloads"))
            .with_handle(delayed(shared(first.as_ref()), 1000));
        let stalled = Arc::new(Picture::Surface(Box::new(stalled)));
        let Picture::Surface(stalled_surface) = &*stalled else {
            unreachable!("made a surface just above");
        };
        let target = layer.target(TINY_SIZE);
        let planes = layer
            .importer
            .import(&layer.device, &layer.queue, stalled_surface.as_ref())
            .expect("imported: the fence has not stalled yet");
        layer.converter.convert_views(
            &layer.device,
            &layer.queue,
            &planes.views(stalled_surface.matrix()),
            &[whole(TINY_SIZE)],
            OutputPoint { x: 0, y: 0 },
            &target,
        );
        layer
            .importer
            .hold_until_read(&layer.queue, Arc::clone(&stalled));
        let watched = Arc::downgrade(&stalled);
        drop((planes, stalled));

        let started = Instant::now();
        while layer.importer.held() > 0 {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "the picture is still held"
            );
            std::thread::sleep(Duration::from_millis(50));
            layer
                .importer
                .release(&layer.device)
                .expect("the device is there");
        }
        let (stall, wait) = UNBLOCKED_AFTER;
        assert!(
            started.elapsed() >= stall + wait,
            "let go of after the stall time and the wait, not before: {:?}",
            started.elapsed()
        );
        assert!(watched.upgrade().is_none(), "back to its pool");
        assert_eq!(
            layer
                .importer
                .import(&layer.device, &layer.queue, second.as_ref())
                .err(),
            Some(ImportError::FenceStalled),
            "the decoder's pictures are not waited for any more"
        );
        drop(layer);
    });
}

/// Task 8.3 review: an import is refused while the decoder's fence reads
/// `u64::MAX`, the value D3D12 documents for a fence whose device was
/// removed (set here from the CPU), so no submit waits for it.
#[test]
fn a_fence_at_its_end_value_is_not_waited_for() {
    let Some((adapter, mut decoder)) = hardware_decoder_or_skip() else {
        return;
    };
    let layer = Layer::on(adapter.luid);
    let units = access_units(TINY);
    let first = surface(decoder.decode(units[0]).expect("a picture"));
    let (imported, _) = layer.imported(first.as_ref());
    assert!(!imported.is_empty(), "the fence was fine");
    let second = surface(decoder.decode(units[1]).expect("a picture"));
    let fence: ID3D12Fence = open_shared(
        &raw_device(&layer.device).expect("a DX12 device"),
        &shared(second.as_ref()).ready.fence.handle,
    )
    .expect("the decoder's fence opens");
    // SAFETY: sets a live fence from the CPU, as a removed device leaves it;
    // every value is reached then, so nothing waits on it.
    unsafe { fence.Signal(u64::MAX) }.expect("the fence is set");
    assert_eq!(
        layer
            .importer
            .import(&layer.device, &layer.queue, second.as_ref())
            .err(),
        Some(ImportError::DecoderRemoved)
    );
}

/// Stand-ins for a decoder's objects, for the cache's rules alone.
fn object() -> (SharedId, Arc<u32>) {
    (SharedId::next(), Arc::new(0))
}

/// The textures' bound: past it, the entry used longest ago goes; a lookup
/// counts as a use; an entry whose object is gone goes before any other.
#[test]
fn kept_textures_past_the_bound_lose_the_one_used_longest_ago() {
    let mut kept: Kept<u32, &str> = Kept::new(Bound::LeastRecentlyUsedPast(2));
    let (a, b, c) = (object(), object(), object());
    let open = |name| move || Ok::<_, ()>(name);
    assert_eq!(kept.get_or_open(a.0, &a.1, open("a")).copied(), Ok("a"));
    assert_eq!(kept.get_or_open(b.0, &b.1, open("b")).copied(), Ok("b"));
    assert_eq!(
        kept.get_or_open(a.0, &a.1, || -> Result<&str, ()> { panic!("a is kept") })
            .copied(),
        Ok("a")
    );
    assert_eq!(kept.get_or_open(c.0, &c.1, open("c")).copied(), Ok("c"));
    assert_eq!(kept.len(), 2);
    assert_eq!(
        kept.get_or_open(a.0, &a.1, || -> Result<&str, ()> { panic!("a is kept") })
            .copied(),
        Ok("a"),
        "b went, used longest ago"
    );
    assert_eq!(
        kept.get_or_open(b.0, &b.1, open("b again")).copied(),
        Ok("b again")
    );

    let mut kept: Kept<u32, &str> = Kept::new(Bound::LeastRecentlyUsedPast(2));
    let (d, e) = (object(), object());
    kept.get_or_open(a.0, &a.1, open("a")).expect("opens");
    kept.get_or_open(d.0, &d.1, open("d")).expect("opens");
    drop(d);
    kept.get_or_open(e.0, &e.1, open("e")).expect("opens");
    assert_eq!(
        kept.get_or_open(a.0, &a.1, || -> Result<&str, ()> { panic!("a is kept") })
            .copied(),
        Ok("a"),
        "the gone one went, not the older one"
    );
}

/// The fences' bound: none goes while its object lives, however many; each
/// goes once its object is gone. A failed open keeps nothing.
#[test]
fn kept_fences_go_only_with_their_object() {
    let mut kept: Kept<u32, u32> = Kept::new(Bound::WhileAlive);
    let objects: Vec<_> = (0..100).map(|_| object()).collect();
    for (n, (id, shared)) in (0..).zip(&objects) {
        kept.get_or_open(*id, shared, || Ok::<_, ()>(n))
            .expect("opens");
    }
    assert_eq!(kept.len(), 100, "all alive, all kept");
    let failed = object();
    assert_eq!(
        kept.get_or_open(failed.0, &failed.1, || Err::<u32, _>("refused"))
            .copied(),
        Err("refused")
    );
    assert_eq!(kept.len(), 100, "nothing kept for a failed open");
    drop(objects);
    kept.forget_gone();
    assert_eq!(kept.len(), 0);
}

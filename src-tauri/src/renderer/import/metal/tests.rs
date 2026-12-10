//! The macOS import (task 9.3).
//!
//! The tests that need the hardware decoder make it through the macOS
//! decoder's own testing module, which makes it wherever the app runs
//! (VideoToolbox is part of the system and picks its GPU itself); the
//! layer's device is any Metal one — an IOSurface is not bound to an
//! adapter, so the default adapter serves.

use super::*;
use crate::rdp::h264::connection::tests::access_units;
use crate::rdp::h264::video_toolbox::testing::{
    SMALL, SMALL_SIZE, TINY, TINY_SIZE, hardware_decoder_or_skip,
};
use crate::renderer::import::{Importer, Opened as LayerOpened};
use crate::renderer::picture::{
    DecoderSurface, OutputPoint, Picture, PictureSize, checked_download,
};
use crate::renderer::session_picture::FORMAT;
use crate::renderer::session_picture::testing::{gpu, read_back, surface_rect};
use crate::renderer::yuv::YuvConverter;

/// The layer's side: a device made as the layer makes its own, the
/// converter, and the import. The importer holds each imported picture
/// until its release, as the render thread does.
struct Layer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    converter: YuvConverter,
    importer: Importer,
}

impl Layer {
    /// On the default adapter, `None` where the machine has no GPU.
    fn on() -> Option<Self> {
        let (device, queue) = gpu()?;
        assert!(
            device
                .features()
                .contains(wgpu::Features::TEXTURE_FORMAT_NV12),
            "the layer's device has no NV12 textures, so no picture can be imported"
        );
        Some(Self {
            converter: YuvConverter::new(&device, FORMAT),
            importer: Importer::new(LayerOpened::import),
            device,
            queue,
        })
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

/// Task 9.3, done-when: the hardware decoder's pictures, imported on a
/// Metal device and converted, are pixel for pixel what their downloads
/// convert to — the wrapped IOSurface samples exactly the bytes the CPU
/// reads. Both fixtures: 136x88 cropped from 144x96 (its coded size above
/// the visible one) and 96x64; the first stream keeps every surface, so
/// each picture's IOSurface stays alive beside the next one's.
#[test]
fn imported_pictures_convert_to_what_their_downloads_convert_to() {
    let Some(mut decoder) = hardware_decoder_or_skip() else {
        return;
    };
    eprintln!("decoder: {}", decoder.name());
    let Some(mut layer) = Layer::on() else {
        eprintln!("skipped: no GPU adapter or device");
        return;
    };
    let mut kept = Vec::new();
    for (index, unit) in access_units(TINY).iter().enumerate() {
        let picture = surface(decoder.decode(unit).expect("a picture"));
        assert_eq!(picture.visible_size(), TINY_SIZE);
        let (imported, _) = layer.imported(picture.as_ref());
        let downloaded = layer.downloaded(picture.as_ref());
        assert_same_pixels(&imported, &downloaded, TINY_SIZE, &format!("#{index}"));
        kept.push(picture);
    }
    // Every picture still held: its IOSurface, alive beside the others,
    // still samples what it downloaded.
    for (index, picture) in kept.iter().enumerate() {
        let (imported, _) = layer.imported(picture.as_ref());
        let downloaded = layer.downloaded(picture.as_ref());
        assert_same_pixels(&imported, &downloaded, TINY_SIZE, &format!("held #{index}"));
    }
    drop(kept);

    for (index, unit) in access_units(SMALL).iter().enumerate() {
        let picture = surface(decoder.decode(unit).expect("a picture"));
        assert_eq!(picture.visible_size(), SMALL_SIZE);
        let (imported, _) = layer.imported(picture.as_ref());
        let downloaded = layer.downloaded(picture.as_ref());
        assert_same_pixels(
            &imported,
            &downloaded,
            SMALL_SIZE,
            &format!("96x64 #{index}"),
        );
    }
}

/// A device made without NV12 textures imports nothing and keeps nothing;
/// the picture's download still stands, as the render thread's fallback
/// converts it.
#[test]
fn a_device_without_nv12_textures_refuses_the_picture_and_the_download_stands() {
    let Some(mut decoder) = hardware_decoder_or_skip() else {
        return;
    };
    let instance = wgpu::Instance::new(crate::renderer::display_path::instance_descriptor(
        crate::renderer::display_path::layer_backends(),
    ));
    let adapter =
        pollster::block_on(instance.request_adapter(&Default::default())).expect("a GPU adapter");
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: wgpu::Features::empty(),
        ..Default::default()
    }))
    .expect("a device");
    assert!(
        !device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
    );
    let picture = surface(decoder.decode(access_units(TINY)[0]).expect("a picture"));
    let opened = LayerOpened::default();
    assert_eq!(
        opened.import(&device, &queue, picture.as_ref()).err(),
        Some(ImportError::NoNv12)
    );
    assert!(
        checked_download(picture.as_ref()).is_ok(),
        "the fallback's input still downloads"
    );
}

/// The macOS import's own reasons.
#[test]
fn the_macos_reasons_read_as_the_details_will_show_them() {
    for (error, text) in [
        (
            ImportError::NoNv12,
            "the layer's GPU device was made without NV12 textures",
        ),
        (
            ImportError::NotMetal,
            "the layer's GPU device does not run on Metal",
        ),
        (
            ImportError::NotWrapped,
            "the decoder's picture did not wrap as Metal planes (the log has its reason)",
        ),
    ] {
        assert_eq!(error.to_string(), text);
    }
}

//! A decoder's picture on Metal (macOS): the handle the VideoToolbox
//! decoder hands over (task 9.2) and its import (task 9.3): the two NV12
//! planes of the IOSurface wrapped as Metal textures — plane 0 `R8Unorm`,
//! plane 1 `RG8Unorm` — handed to wgpu as one NV12 texture with two plane
//! views. The route is the probe of task 9.1's, which sampled what it
//! wrapped bit for bit (`probes/macos-vt-h264/results-2026-12-10.md`).
//!
//! Metal records no barriers, and the decoder wrote the whole picture
//! before the decode call returned (the probe: one picture per access
//! unit, within the call), so the wrapped texture claims no driver state
//! (`TextureUses::UNINITIALIZED`) and nothing is staged on the queue that
//! will sample the views. The handle keeps the IOSurface retained for as
//! long as the views live: the importer holds the picture until the GPU
//! has done the submit that read it (its doc), so no drop callback is
//! needed — the last reference goes, the IOSurface is released with it.
//!
//! `objc2-metal` makes the plane textures; the descriptors' values are the
//! probe's: Type2D, one depth, one mip level, `ShaderRead`, `Shared`
//! storage, each plane its own size on the IOSurface.

use objc2::rc::Retained;
use objc2_io_surface::{IOSurface, IOSurfaceRef};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};

use super::{ImportError, ImportedPlanes};
use crate::renderer::picture::PictureSize;

#[cfg(test)]
mod tests;

/// A picture of the macOS decoder: the NV12 IOSurface behind its pixel
/// buffer, retained until dropped. The IOSurface knows its size, which is
/// at least the surface's visible size. The decoder's surface (task 9.2)
/// keeps the pixel buffer alive besides.
#[derive(Debug)]
pub struct IoSurfaceNv12 {
    surface: Retained<IOSurface>,
}

impl IoSurfaceNv12 {
    pub fn new(surface: Retained<IOSurface>) -> Self {
        Self { surface }
    }
}

/// The planes of `io_surface` as views on `device`, for a picture of
/// `visible` size: the IOSurface's two NV12 planes as Metal textures,
/// wrapped as one NV12 texture of wgpu whose plane views are handed over.
/// The queue is not used: Metal records no barriers, and the decoder's
/// picture is complete when it is handed over, so no wait is staged on it
/// (the Windows import stages its fence wait there).
///
/// # Errors
///
/// [`ImportError::NoNv12`] for a device made without NV12 textures;
/// [`ImportError::NotMetal`] for a device on another backend;
/// [`ImportError::NotWrapped`] when Metal makes no texture of a plane or
/// wgpu refuses the wrapped picture (the reason is logged);
/// [`ImportError::TooSmall`] when the IOSurface's luma plane is smaller
/// than the picture ([`ImportedPlanes::new`]).
pub(super) fn import(
    device: &wgpu::Device,
    _queue: &wgpu::Queue,
    io_surface: &IoSurfaceNv12,
    visible: PictureSize,
) -> Result<ImportedPlanes, ImportError> {
    if !device
        .features()
        .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
    {
        return Err(ImportError::NoNv12);
    }
    let surface = &io_surface.surface;
    // SAFETY: the C API's `IOSurfaceRef` and the class are the same
    // object; the reference is borrowed from the handle's retained one,
    // which keeps it alive for as long as the import runs.
    let surface: &IOSurfaceRef = unsafe { &*std::ptr::from_ref(&**surface).cast::<IOSurfaceRef>() };
    // SAFETY: `as_hal` answers the Metal device this wgpu device wraps,
    // with no preconditions; the reference lives as long as the device.
    let Some(hal) = (unsafe { device.as_hal::<wgpu::hal::api::Metal>() }) else {
        return Err(ImportError::NotMetal);
    };
    let metal = hal.raw_device();
    let plane = |index: usize| {
        (
            surface.width_of_plane(index),
            surface.height_of_plane(index),
        )
    };
    let (luma_size, chroma_size) = (plane(0), plane(1));
    let descriptor = |format: MTLPixelFormat, (width, height): (usize, usize)| {
        let descriptor = MTLTextureDescriptor::new();
        descriptor.setTextureType(MTLTextureType::Type2D);
        descriptor.setPixelFormat(format);
        // SAFETY: the descriptor is a live object made above; the values
        // are the plane's own size on the IOSurface, one depth, one mip
        // level.
        unsafe {
            descriptor.setWidth(width);
            descriptor.setHeight(height);
            descriptor.setDepth(1);
            descriptor.setMipmapLevelCount(1);
        }
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        descriptor.setStorageMode(MTLStorageMode::Shared);
        descriptor
    };
    let texture = |plane: usize, format: MTLPixelFormat, size: (usize, usize)| {
        // SAFETY (the method's contract): the Metal device is the
        // layer's own; the descriptor matches the plane it names — its
        // pixel format and its size on the IOSurface — and the IOSurface
        // is retained by the handle for as long as the texture is.
        let texture = metal.newTextureWithDescriptor_iosurface_plane(
            &descriptor(format, size),
            surface,
            plane,
        );
        if texture.is_none() {
            log::warn!("Metal made no texture of the IOSurface's plane {plane}");
        }
        texture
    };
    let luma_texture =
        texture(0, MTLPixelFormat::R8Unorm, luma_size).ok_or(ImportError::NotWrapped)?;
    let chroma_texture =
        texture(1, MTLPixelFormat::RG8Unorm, chroma_size).ok_or(ImportError::NotWrapped)?;
    let extent = wgpu::Extent3d {
        width: luma_size.0 as u32,
        height: luma_size.1 as u32,
        depth_or_array_layers: 1,
    };
    // SAFETY: the two textures are this Metal device's own, of the NV12
    // planes of one IOSurface, in the order `texture_from_raw_planar`
    // names; the copy size is the luma plane's extent; no drop callback:
    // the handle keeps the IOSurface alive until both go.
    let hal_texture = unsafe {
        wgpu::hal::metal::Device::texture_from_raw_planar(
            [luma_texture, chroma_texture],
            wgpu::TextureFormat::NV12,
            MTLTextureType::Type2D,
            1,
            1,
            wgpu::hal::CopyExtent {
                width: extent.width,
                height: extent.height,
                depth: 1,
            },
            None,
        )
    };
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    // SAFETY: the hal texture was made from this device's own Metal
    // textures and matches the descriptor below: one layer, one mip level,
    // NV12, bound for sampling. Its contents are defined: the decoder
    // wrote the whole picture before the decode call returned, so
    // `cleared: true` exposes no undefined memory; `UNINITIALIZED` claims
    // no driver state, as Metal records no barriers.
    let texture = unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Metal>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("picture-nv12"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::NV12,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            },
            wgpu::TextureUses::UNINITIALIZED,
            true,
        )
    };
    let view = |label: &str, format: wgpu::TextureFormat, aspect: wgpu::TextureAspect| {
        texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some(label),
            format: Some(format),
            aspect,
            ..Default::default()
        })
    };
    let luma = view(
        "picture-luma",
        wgpu::TextureFormat::R8Unorm,
        wgpu::TextureAspect::Plane0,
    );
    let chroma = view(
        "picture-chroma",
        wgpu::TextureFormat::Rg8Unorm,
        wgpu::TextureAspect::Plane1,
    );
    if let Some(error) = pollster::block_on(scope.pop()) {
        log::warn!("wgpu refused the wrapped picture: {error}");
        return Err(ImportError::NotWrapped);
    }
    ImportedPlanes::new(luma, chroma, visible)
}

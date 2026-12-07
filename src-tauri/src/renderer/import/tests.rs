//! The import's shared part on a real GPU (skipped with a note without one):
//! surfaces without a handle, the platforms' stubs, and the size check of
//! the planes every import builds.

use super::*;
use crate::renderer::session_picture::testing::{FakeSurface, gpu, i420, nv12};

fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
    let found = gpu();
    if found.is_none() {
        eprintln!("skipped: no GPU adapter or device");
    }
    found
}

#[test]
fn a_surface_without_a_handle_is_not_imported() {
    let Some((device, queue)) = device() else {
        return;
    };
    let surface = FakeSurface::new(nv12(&i420(6, 4, 1)));
    assert_eq!(
        import(&device, &queue, &surface).err(),
        Some(ImportError::NoHandle)
    );
    assert_eq!(
        surface
            .downloads()
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the import does not download"
    );
}

/// The platforms whose tests can make a handle without a decoder; macOS
/// would need an IOSurface.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn a_platform_handle_is_not_imported_yet() {
    #[cfg(windows)]
    use super::dx12::test_handle;
    #[cfg(target_os = "linux")]
    use super::vulkan::test_handle;

    let Some((device, queue)) = device() else {
        return;
    };
    let surface = FakeSurface::new(nv12(&i420(18, 14, 1))).with_handle(test_handle());
    assert_eq!(
        import(&device, &queue, &surface).err(),
        Some(ImportError::NotSupported)
    );
}

fn plane(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    size: (u32, u32),
) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("plane"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
        .create_view(&Default::default())
}

/// Luma at least the visible size, chroma at least half of it rounded up;
/// larger textures (a coded size) are fine.
#[test]
fn imported_planes_are_at_least_the_pictures_size() {
    let Some((device, _queue)) = device() else {
        return;
    };
    let visible = PictureSize {
        width: 17,
        height: 9,
    };
    let planes = |luma, chroma| {
        ImportedPlanes::new(
            plane(&device, wgpu::TextureFormat::R8Unorm, luma),
            plane(&device, wgpu::TextureFormat::Rg8Unorm, chroma),
            visible,
        )
        .map(|_| ())
    };
    assert_eq!(planes((17, 9), (9, 5)), Ok(()), "exact");
    assert_eq!(planes((32, 16), (16, 8)), Ok(()), "a coded size");
    assert_eq!(
        planes((16, 9), (9, 5)),
        Err(ImportError::TooSmall {
            plane: "luma",
            texture: (16, 9),
            needed: (17, 9),
        })
    );
    assert_eq!(
        planes((17, 8), (9, 5)),
        Err(ImportError::TooSmall {
            plane: "luma",
            texture: (17, 8),
            needed: (17, 9),
        })
    );
    assert_eq!(
        planes((18, 10), (8, 5)),
        Err(ImportError::TooSmall {
            plane: "chroma",
            texture: (8, 5),
            needed: (9, 5),
        })
    );
    assert_eq!(
        planes((18, 10), (9, 4)),
        Err(ImportError::TooSmall {
            plane: "chroma",
            texture: (9, 4),
            needed: (9, 5),
        })
    );
}

#[test]
fn the_reasons_read_as_the_details_will_show_them() {
    assert_eq!(
        ImportError::NotSupported.to_string(),
        "the layer cannot import decoder pictures on this platform yet"
    );
    assert_eq!(
        ImportError::TooSmall {
            plane: "chroma",
            texture: (8, 5),
            needed: (9, 5),
        }
        .to_string(),
        "the decoder's chroma texture is 8x5 texels, the picture needs 9x5"
    );
}

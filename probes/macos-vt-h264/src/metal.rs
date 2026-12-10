//! The IOSurface behind a decoded picture as Metal textures, wrapped
//! through wgpu's Metal backend — the route of task 9.3 — and sampled:
//! what wgpu samples through the two plane views, against the bytes the
//! same picture downloads to. The report also says which descriptors the
//! plane textures took and which IOSurface the picture lived on.

use anyhow::{Context, Result, anyhow, bail};
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};

use crate::vt::PixelBuffer;

/// The layer's GPU, as the app's renderer makes it: a wgpu device on the
/// Metal adapter, with NV12 textures asked for (the import of task 9.3
/// wraps a decoder's picture as one).
pub struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
}

/// The plane textures' descriptors, for the report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneDescriptor {
    pub plane: usize,
    pub pixel_format: &'static str,
    pub width: usize,
    pub height: usize,
}

/// What one picture's import found, for the report.
#[derive(Clone, Copy, Debug, Default)]
pub struct ImportReport {
    pub io_surface_id: Option<u32>,
    pub planes: Option<[PlaneDescriptor; 2]>,
    pub storage_mode: &'static str,
}

/// One imported picture: the wgpu texture that keeps the two Metal plane
/// textures alive, and its two plane views.
pub struct Imported {
    /// Kept so the wrap stays alive as long as the views: the views hold
    /// the texture too, this names the ownership.
    #[expect(dead_code, reason = "the views keep the texture; this names the wrap")]
    pub texture: wgpu::Texture,
    pub luma: wgpu::TextureView,
    pub chroma: wgpu::TextureView,
}

/// The GPU on this machine.
///
/// # Errors
///
/// When no Metal adapter or device can be made.
pub fn gpu() -> Result<Gpu> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::METAL;
    let instance = wgpu::Instance::new(descriptor);
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .map_err(|error| anyhow!("no Metal adapter: {error}"))?;
    println!(
        "GPU: {} ({})",
        adapter.get_info().name,
        adapter.get_info().backend
    );
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("probe"),
        // NV12 textures, which the import of a decoder's picture wraps;
        // Metal reports them always.
        required_features: wgpu::Features::TEXTURE_FORMAT_NV12,
        ..Default::default()
    }))
    .map_err(|error| anyhow!("no Metal device: {error}"))?;
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("plane-sample"),
        source: wgpu::ShaderSource::Wgsl(SAMPLE_SHADER.into()),
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("plane-sample"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
        ],
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("plane-sample"),
        layout: Some(
            &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("plane-sample"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            }),
        ),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Rgba8Unorm,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });
    Ok(Gpu {
        device,
        queue,
        layout,
        pipeline,
    })
}

/// The shader: luma in red, Cb in green, Cr in blue, of every pixel. With
/// `textureLoad` at whole pixels the samples are the plane's bytes, so
/// the read-back compares exactly.
const SAMPLE_SHADER: &str = r"
@group(0) @binding(0) var luma: texture_2d<f32>;
@group(0) @binding(1) var chroma: texture_2d<f32>;

struct VertexOut {
    @builtin(position) position: vec4f,
    @location(0) pixel: vec2f,
}

@vertex
fn vs(@builtin(vertex_index) index: u32) -> VertexOut {
    var corners = array<vec2f, 3>(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    let corner = corners[index];
    var out: VertexOut;
    out.position = vec4f(corner, 0.0, 1.0);
    out.pixel = vec2f((corner.x + 1.0) * 0.5, 1.0 - (corner.y + 1.0) * 0.5);
    return out;
}

@fragment
fn fs(in: VertexOut) -> @location(0) vec4f {
    let size = vec2f(textureDimensions(luma));
    let at = vec2u(in.pixel * size);
    let y = textureLoad(luma, at, 0).r;
    let chroma_size = vec2f(textureDimensions(chroma));
    let chroma_at = vec2u(in.pixel * chroma_size);
    let cb_cr = textureLoad(chroma, chroma_at, 0).rg;
    return vec4f(y, cb_cr.x, cb_cr.y, 1.0);
}
";

impl Gpu {
    /// `picture`'s IOSurface as a wgpu NV12 texture with its two plane
    /// views, made the way task 9.3 will make them: one Metal texture per
    /// plane, both wrapped as one wgpu texture.
    ///
    /// # Errors
    ///
    /// When the picture is not IOSurface-backed, its surface is not the
    /// two NV12 planes, or wgpu refuses the wrapped texture.
    pub fn import(
        &self,
        picture: &PixelBuffer,
        visible: (usize, usize),
    ) -> Result<(Imported, ImportReport)> {
        let surface = picture
            .io_surface()
            .context("the picture is not IOSurface-backed (a software decode?)")?;
        if surface.plane_count() != 2 {
            bail!(
                "the IOSurface has {} planes, not the two of NV12",
                surface.plane_count()
            );
        }
        let io_surface_id = surface.id();
        let plane = |index: usize| {
            (
                surface.width_of_plane(index),
                surface.height_of_plane(index),
            )
        };
        let (luma_size, chroma_size) = (plane(0), plane(1));
        let (width, height) = visible;
        if luma_size.0 < width || luma_size.1 < height {
            bail!(
                "the IOSurface's luma plane is {}x{}, below the picture's {}x{}",
                luma_size.0,
                luma_size.1,
                width,
                height
            );
        }
        if chroma_size.0 < width.div_ceil(2) || chroma_size.1 < height.div_ceil(2) {
            bail!(
                "the IOSurface's chroma plane is {}x{}, below the picture's {}x{}",
                chroma_size.0,
                chroma_size.1,
                width.div_ceil(2),
                height.div_ceil(2)
            );
        }
        // SAFETY: the device is this wgpu device's own Metal device; the
        // descriptor matches the plane it names (its pixel format and its
        // size on the IOSurface), and the IOSurface is alive through the
        // retained pixel buffer for as long as the textures are.
        let hal = unsafe { self.device.as_hal::<wgpu::hal::api::Metal>() }
            .context("the device is not on Metal")?;
        let metal = hal.raw_device();
        let descriptor = |format: MTLPixelFormat, (width, height): (usize, usize)| {
            let descriptor = MTLTextureDescriptor::new();
            descriptor.setTextureType(MTLTextureType::Type2D);
            descriptor.setPixelFormat(format);
            // SAFETY: the descriptor is a live object made above, and the
            // values are the plane's own size, one depth, one mip level.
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
        let luma_texture = metal
            .newTextureWithDescriptor_iosurface_plane(
                &descriptor(MTLPixelFormat::R8Unorm, luma_size),
                surface,
                0,
            )
            .context("plane 0 as a Metal texture")?;
        let chroma_texture = metal
            .newTextureWithDescriptor_iosurface_plane(
                &descriptor(MTLPixelFormat::RG8Unorm, chroma_size),
                surface,
                1,
            )
            .context("plane 1 as a Metal texture")?;
        let extent = wgpu::Extent3d {
            width: luma_size.0 as u32,
            height: luma_size.1 as u32,
            depth_or_array_layers: 1,
        };
        // SAFETY: the two textures are this Metal device's own, of the
        // NV12 planes of one IOSurface, in the order `texture_from_raw_planar`
        // names; the copy size is the luma plane's extent; no drop callback:
        // the pixel buffer keeps the IOSurface alive until both are dropped
        // together.
        let hal_texture = unsafe {
            wgpu::hal::metal::Device::texture_from_raw_planar(
                [luma_texture.clone(), chroma_texture.clone()],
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
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        // SAFETY: the hal texture was made from this device's own Metal
        // textures and matches the descriptor below: one layer, one mip
        // level, NV12, bound for sampling. Its contents are defined: the
        // decoder wrote the whole picture before the decode call returned,
        // so `cleared: true` exposes no undefined memory; `UNINITIALIZED`
        // claims no driver state, as Metal records no barriers.
        let texture = unsafe {
            self.device
                .create_texture_from_hal::<wgpu::hal::api::Metal>(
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
            bail!("wgpu refused the wrapped picture: {error}");
        }
        let report = ImportReport {
            io_surface_id: Some(io_surface_id),
            planes: Some([
                PlaneDescriptor {
                    plane: 0,
                    pixel_format: "R8Unorm",
                    width: luma_size.0,
                    height: luma_size.1,
                },
                PlaneDescriptor {
                    plane: 1,
                    pixel_format: "RG8Unorm",
                    width: chroma_size.0,
                    height: chroma_size.1,
                },
            ]),
            storage_mode: "Shared",
        };
        Ok((
            Imported {
                texture,
                luma,
                chroma,
            },
            report,
        ))
    }

    /// Samples both planes of `imported` and returns the pixels: luma in
    /// red, Cb in green, Cr in blue, of the visible size.
    ///
    /// # Errors
    ///
    /// When the pass or its read-back fail.
    pub fn sample(&self, imported: &Imported, visible: (usize, usize)) -> Result<Vec<u8>> {
        let (width, height) = (visible.0 as u32, visible.1 as u32);
        let target = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("sample-target"),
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
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("plane-sample"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&imported.luma),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&imported.chroma),
                },
            ],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("plane-sample"),
            });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("plane-sample"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sample-read"),
            size: u64::from(stride * height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);
        // The read-back: the map's callback runs in the poll that waits for
        // the submit that copied the samples.
        let (sender, receiver) = std::sync::mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|error| anyhow!("waiting for the samples: {error}"))?;
        receiver
            .recv()
            .map_err(|_| anyhow!("the samples never arrived"))?
            .map_err(|error| anyhow!("reading the samples: {error}"))?;
        let mapped = buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|error| anyhow!("the samples: {error}"))?;
        let bytes = mapped
            .chunks_exact(stride as usize)
            .take(height as usize)
            .flat_map(|row| row[..(width * 4) as usize].to_vec())
            .collect();
        drop(mapped);
        buffer.unmap();
        Ok(bytes)
    }

    /// Waits for the GPU to finish what was submitted.
    pub fn finish(&self) {
        self.queue.submit([]);
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

/// The luma of `sampled` against the downloaded luma, and its CbCr against
/// the downloaded chroma: differences with a first example. The sampled
/// pixels are RGBA: luma in red, Cb in green, Cr in blue.
pub fn sampled_against_downloaded(
    sampled: &[u8],
    downloaded: &crate::stream::Nv12,
) -> (crate::compare::PlaneDiff, crate::compare::PlaneDiff) {
    use crate::compare::plane;
    let (width, height) = (downloaded.width, downloaded.height);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let pixel = |x: usize, y: usize| y * width * 4 + x * 4;
    let mut luma = vec![0u8; width * height];
    for y in 0..height {
        for x in 0..width {
            luma[y * width + x] = sampled[pixel(x, y)];
        }
    }
    let mut chroma = vec![0u8; chroma_width * chroma_height * 2];
    for y in 0..chroma_height {
        for x in 0..chroma_width {
            let at = (y * chroma_width + x) * 2;
            chroma[at] = sampled[pixel(x * 2, y * 2) + 1];
            chroma[at + 1] = sampled[pixel(x * 2, y * 2) + 2];
        }
    }
    (
        plane(
            "luma through wgpu",
            (&luma, width),
            (&downloaded.y, width),
            (width, height),
        ),
        plane(
            "CbCr through wgpu",
            (&chroma, chroma_width * 2),
            (&downloaded.uv, chroma_width * 2),
            (chroma_width * 2, chroma_height),
        ),
    )
}

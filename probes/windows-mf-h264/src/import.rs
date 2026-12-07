//! The wgpu side: a D3D12 device on the decoder's adapter, the shared NV12
//! texture opened on it and wrapped as a `wgpu::Texture` with two plane
//! views, and a read-back of both planes through a render pass that loads
//! them with `textureLoad` (as the app's converter does).

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use wgpu::hal::api::Dx12;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAGS, D3D12_HEAP_PROPERTIES, D3D12_RESOURCE_DESC, ID3D12CommandQueue, ID3D12Device,
    ID3D12Fence, ID3D12Resource,
};

use crate::dxgi::Luid;
use crate::stream::Nv12;

/// wgpu on DX12, on one adapter, with `TEXTURE_FORMAT_NV12`.
pub struct Gpu {
    pub info: wgpu::AdapterInfo,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    reader: PlaneReader,
}

/// An imported NV12 picture and its two plane views.
pub struct Imported {
    pub texture: wgpu::Texture,
    pub luma: wgpu::TextureView,
    pub chroma: wgpu::TextureView,
    pub size: (u32, u32),
}

fn adapter_luid(adapter: &wgpu::Adapter) -> Option<Luid> {
    // SAFETY: the guard is only used to read the DXGI adapter description;
    // nothing is destroyed through it.
    let hal = unsafe { adapter.as_hal::<Dx12>() }?;
    // SAFETY: GetDesc2 only fills a struct.
    let desc = unsafe { hal.raw_adapter().GetDesc2() }.ok()?;
    Some(desc.AdapterLuid.into())
}

impl Gpu {
    /// A device on the DX12 adapter with this LUID.
    pub fn on_adapter(luid: Luid) -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::DX12));
        let listed: Vec<String> = adapters
            .iter()
            .map(|adapter| format!("{} ({:?})", adapter.get_info().name, adapter_luid(adapter)))
            .collect();
        let adapter = adapters
            .into_iter()
            .find(|adapter| adapter_luid(adapter) == Some(luid))
            .with_context(|| {
                format!("no wgpu DX12 adapter with LUID {luid}; wgpu lists {listed:?}")
            })?;
        let info = adapter.get_info();
        if !adapter
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
        {
            bail!("{} does not report TEXTURE_FORMAT_NV12", info.name);
        }
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("probe"),
            required_features: wgpu::Features::TEXTURE_FORMAT_NV12,
            ..Default::default()
        }))
        .context("request_device")?;
        device.on_uncaptured_error(Arc::new(|error: wgpu::Error| {
            eprintln!("wgpu uncaptured error: {error}");
        }));
        let reader = PlaneReader::new(&device);
        Ok(Self {
            info,
            device,
            queue,
            reader,
        })
    }

    /// wgpu's own `ID3D12Device` (a new reference).
    pub fn raw_device(&self) -> Result<ID3D12Device> {
        // SAFETY: the guard is only used to clone (AddRef) the device; wgpu
        // keeps owning its own reference.
        let hal = unsafe { self.device.as_hal::<Dx12>() }.context("not a DX12 device")?;
        Ok(hal.raw_device().clone())
    }

    /// wgpu's own `ID3D12CommandQueue` (a new reference).
    pub fn raw_queue(&self) -> Result<ID3D12CommandQueue> {
        // SAFETY: the guard is only used to clone (AddRef) the queue; wgpu
        // keeps owning its own reference.
        let hal = unsafe { self.queue.as_hal::<Dx12>() }.context("not a DX12 queue")?;
        Ok(hal.as_raw().clone())
    }

    /// `ID3D12Device::OpenSharedHandle` for a texture.
    pub fn open_resource(&self, handle: HANDLE) -> Result<ID3D12Resource> {
        let device = self.raw_device()?;
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: `handle` is a live shared handle; OpenSharedHandle writes
        // a new reference on success.
        unsafe { device.OpenSharedHandle(handle, &mut resource) }
            .map_err(|error| anyhow!("OpenSharedHandle: {}", crate::com::error_name(&error)))?;
        resource.context("OpenSharedHandle gave no resource")
    }

    /// `ID3D12Device::OpenSharedHandle` for a fence.
    pub fn open_fence(&self, handle: HANDLE) -> Result<ID3D12Fence> {
        let device = self.raw_device()?;
        let mut fence: Option<ID3D12Fence> = None;
        // SAFETY: `handle` is a live shared fence handle.
        unsafe { device.OpenSharedHandle(handle, &mut fence) }.map_err(|error| {
            anyhow!(
                "OpenSharedHandle(fence): {}",
                crate::com::error_name(&error)
            )
        })?;
        fence.context("OpenSharedHandle gave no fence")
    }

    /// Wraps an opened NV12 resource as one `wgpu::Texture` of format NV12
    /// and makes the luma (`R8Unorm`, `Plane0`) and chroma (`Rg8Unorm`,
    /// `Plane1`) views. Validation errors come back as `Err`.
    pub fn wrap_nv12(&self, resource: ID3D12Resource, size: (u32, u32)) -> Result<Imported> {
        // SAFETY: reads the description of a live resource.
        let desc = unsafe { resource.GetDesc() };
        check_nv12(&desc, size)?;
        let extent = wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        };
        // SAFETY: `resource` is a 2D NV12 texture of exactly `extent`, one
        // mip level, one sample (checked above); no drop callback.
        let hal_texture = unsafe {
            wgpu::hal::dx12::Device::texture_from_raw(
                resource,
                wgpu::TextureFormat::NV12,
                wgpu::TextureDimension::D2,
                extent,
                1,
                1,
                None,
            )
        };
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        // SAFETY: the resource was opened on this device's own ID3D12Device,
        // matches the descriptor, holds a decoded picture (so `cleared` is
        // true) and is in D3D12_RESOURCE_STATE_COMMON, which UNINITIALIZED
        // maps to on DX12.
        let texture = unsafe {
            self.device.create_texture_from_hal::<Dx12>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("imported NV12"),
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
        let luma = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("luma"),
            format: Some(wgpu::TextureFormat::R8Unorm),
            aspect: wgpu::TextureAspect::Plane0,
            ..Default::default()
        });
        let chroma = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("chroma"),
            format: Some(wgpu::TextureFormat::Rg8Unorm),
            aspect: wgpu::TextureAspect::Plane1,
            ..Default::default()
        });
        if let Some(error) = pollster::block_on(scope.pop()) {
            bail!("wgpu validation: {error}");
        }
        Ok(Imported {
            texture,
            luma,
            chroma,
            size,
        })
    }

    /// The alternative of research.md: the same resource wrapped twice as
    /// single-plane textures through `Texture::with_plane_slice`.
    pub fn wrap_planes_separately(
        &self,
        resource: ID3D12Resource,
        size: (u32, u32),
    ) -> Result<(wgpu::Texture, wgpu::Texture, Imported)> {
        // SAFETY: reads the description of a live resource.
        let desc = unsafe { resource.GetDesc() };
        check_nv12(&desc, size)?;
        let plane = |format: wgpu::TextureFormat, slice: u32, (width, height): (u32, u32)| {
            let extent = wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            };
            // SAFETY: plane `slice` of an NV12 resource of `size` is a 2D
            // texture of `extent` in `format`, one mip, one sample.
            let hal_texture = unsafe {
                wgpu::hal::dx12::Device::texture_from_raw(
                    resource.clone(),
                    format,
                    wgpu::TextureDimension::D2,
                    extent,
                    1,
                    1,
                    None,
                )
            }
            .with_plane_slice(slice);
            // SAFETY: as in `wrap_nv12`; the two wrappers alias one resource,
            // which wgpu's tracker does not know (both are only read here).
            unsafe {
                self.device.create_texture_from_hal::<Dx12>(
                    hal_texture,
                    &wgpu::TextureDescriptor {
                        label: Some("imported plane"),
                        size: extent,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                        texture_binding_view_dimension: None,
                    },
                    wgpu::TextureUses::UNINITIALIZED,
                    true,
                )
            }
        };
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let luma_texture = plane(wgpu::TextureFormat::R8Unorm, 0, size);
        let chroma_texture = plane(wgpu::TextureFormat::Rg8Unorm, 1, (size.0 / 2, size.1 / 2));
        let luma = luma_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let chroma = chroma_texture.create_view(&wgpu::TextureViewDescriptor::default());
        if let Some(error) = pollster::block_on(scope.pop()) {
            bail!("wgpu validation: {error}");
        }
        let imported = Imported {
            texture: luma_texture.clone(),
            luma,
            chroma,
            size,
        };
        Ok((luma_texture, chroma_texture, imported))
    }

    /// Makes the next `Queue::submit` wait on the GPU for `fence` to reach
    /// `value` (`wgpu::hal::dx12::Queue::add_wait_fence`).
    pub fn wait_on_next_submit(&self, fence: &ID3D12Fence, value: u64) -> Result<()> {
        // SAFETY: the guard is only used to stage a wait; nothing is
        // destroyed through it.
        let queue = unsafe { self.queue.as_hal::<Dx12>() }.context("not a DX12 queue")?;
        queue.add_wait_fence(fence.clone(), value);
        Ok(())
    }

    /// Both planes as wgpu samples them, read back to memory.
    pub fn read_planes(&self, imported: &Imported) -> Result<Nv12> {
        self.reader.read(&self.device, &self.queue, imported)
    }
}

fn check_nv12(desc: &D3D12_RESOURCE_DESC, (width, height): (u32, u32)) -> Result<()> {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || desc.Format != DXGI_FORMAT_NV12
        || desc.Width != u64::from(width)
        || desc.Height != height
        || desc.MipLevels != 1
        || desc.SampleDesc.Count != 1
    {
        bail!(
            "not a {width}x{height} NV12 texture: {}",
            describe_resource(desc)
        );
    }
    Ok(())
}

/// A D3D12 resource description for the report.
pub fn describe_resource(desc: &D3D12_RESOURCE_DESC) -> String {
    format!(
        "dimension {}, {}x{}, array {}, mips {}, format {}, samples {}, layout {}, flags {:#x}",
        desc.Dimension.0,
        desc.Width,
        desc.Height,
        desc.DepthOrArraySize,
        desc.MipLevels,
        desc.Format.0,
        desc.SampleDesc.Count,
        desc.Layout.0,
        desc.Flags.0
    )
}

/// Heap type and flags of a placed or committed resource.
pub fn heap_of(resource: &ID3D12Resource) -> Option<String> {
    let mut properties = D3D12_HEAP_PROPERTIES::default();
    let mut flags = D3D12_HEAP_FLAGS::default();
    // SAFETY: both out pointers are valid.
    unsafe { resource.GetHeapProperties(Some(&mut properties), Some(&mut flags)) }.ok()?;
    Some(format!(
        "heap type {}, CPU page {}, memory pool {}, heap flags {:#x}",
        properties.Type.0, properties.CPUPageProperty.0, properties.MemoryPoolPreference.0, flags.0
    ))
}

const SHADER: &str = r"
@group(0) @binding(0) var luma: texture_2d<f32>;
@group(0) @binding(1) var chroma: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_luma(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let value = textureLoad(luma, vec2<i32>(position.xy), 0).r;
    return vec4<f32>(value, 0.0, 0.0, 1.0);
}

@fragment
fn fs_chroma(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let value = textureLoad(chroma, vec2<i32>(position.xy), 0).rg;
    return vec4<f32>(value, 0.0, 1.0);
}
";

struct PlaneReader {
    layout: wgpu::BindGroupLayout,
    luma: wgpu::RenderPipeline,
    chroma: wgpu::RenderPipeline,
}

impl PlaneReader {
    fn new(device: &wgpu::Device) -> Self {
        let entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("planes"),
            entries: &[entry(0), entry(1)],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("planes"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("planes"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = |entry: &str, format| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            luma: pipeline("fs_luma", wgpu::TextureFormat::R8Unorm),
            chroma: pipeline("fs_chroma", wgpu::TextureFormat::Rg8Unorm),
            layout,
        }
    }

    fn read(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        imported: &Imported,
    ) -> Result<Nv12> {
        let (width, height) = imported.size;
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("planes"),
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
        let target = |format, (w, h): (u32, u32)| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("plane target"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let luma_size = (width, height);
        let chroma_size = (width / 2, height / 2);
        let luma_target = target(wgpu::TextureFormat::R8Unorm, luma_size);
        let chroma_target = target(wgpu::TextureFormat::Rg8Unorm, chroma_size);
        let luma_buffer = Readback::new(device, luma_size, 1);
        let chroma_buffer = Readback::new(device, chroma_size, 2);

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("read planes"),
        });
        for (pipeline, texture) in [(&self.luma, &luma_target), (&self.chroma, &chroma_target)] {
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("plane"),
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
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        luma_buffer.record(&mut encoder, &luma_target);
        chroma_buffer.record(&mut encoder, &chroma_target);
        queue.submit([encoder.finish()]);
        let y = luma_buffer.take(device)?;
        let uv = chroma_buffer.take(device)?;
        Ok(Nv12 {
            width: width as usize,
            height: height as usize,
            y,
            uv,
        })
    }
}

struct Readback {
    buffer: wgpu::Buffer,
    size: (u32, u32),
    row_bytes: u32,
    padded: u32,
}

impl Readback {
    fn new(device: &wgpu::Device, size: (u32, u32), texel_bytes: u32) -> Self {
        let row_bytes = size.0 * texel_bytes;
        let padded = row_bytes.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("plane read-back"),
            size: u64::from(padded) * u64::from(size.1),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            buffer,
            size,
            row_bytes,
            padded,
        }
    }

    fn record(&self, encoder: &mut wgpu::CommandEncoder, texture: &wgpu::Texture) {
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded),
                    rows_per_image: Some(self.size.1),
                },
            },
            wgpu::Extent3d {
                width: self.size.0,
                height: self.size.1,
                depth_or_array_layers: 1,
            },
        );
    }

    fn take(&self, device: &wgpu::Device) -> Result<Vec<u8>> {
        let (sender, receiver) = std::sync::mpsc::channel();
        self.buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|error| anyhow!("poll: {error}"))?;
        receiver
            .recv()
            .context("map callback")?
            .map_err(|error| anyhow!("map: {error}"))?;
        let mut out = Vec::with_capacity((self.row_bytes * self.size.1) as usize);
        {
            let view = self
                .buffer
                .slice(..)
                .get_mapped_range()
                .map_err(|error| anyhow!("mapped range: {error}"))?;
            for row in 0..self.size.1 as usize {
                let start = row * self.padded as usize;
                out.extend_from_slice(&view[start..start + self.row_bytes as usize]);
            }
        }
        self.buffer.unmap();
        Ok(out)
    }
}

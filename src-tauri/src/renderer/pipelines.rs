//! The setup the renderer's passes share (spec gpu-pipeline-setup): the
//! bindings of a picture's planes and of its uniforms, and a pass of one
//! shader over the whole target.

/// A plane of a picture at `binding`: a texture the fragment shader reads.
pub fn plane_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

/// The pass's uniforms at `binding`, read by the fragment shader.
pub fn uniforms_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

/// A pass over one bind group layout, with no blending, whose vertex stage is
/// `shader`'s `vs_main` and whose fragment stage is its `entry_point`. `label`
/// names the pipeline layout and the pipeline for graphics debuggers.
#[allow(clippy::too_many_arguments)]
pub fn full_screen_pass(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::BindGroupLayout,
    label: &str,
    entry_point: &str,
    format: wgpu::TextureFormat,
    write_mask: wgpu::ColorWrites,
    primitive: wgpu::PrimitiveState,
) -> wgpu::RenderPipeline {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(entry_point),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask,
            })],
            compilation_options: Default::default(),
        }),
        primitive,
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

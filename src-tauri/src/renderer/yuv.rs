//! YUV 4:2:0 pictures converted to RGBA on the GPU (spec rdp-native-renderer,
//! task 8.1; spec rdp-h264-zero-copy, task 3.2).
//!
//! The converter's core takes the picture's planes as texture views, so a
//! hardware decoder's surface (imported as views) and planes in main memory
//! (uploaded by the converter) take the same call. It writes only the
//! rectangles it is given; the rest of the target keeps its pixels.

use std::ops::Range;

use super::picture::{OutputPoint, OutputRect, PictureSize, SurfaceRect};

/// How YUV maps to RGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    /// Full-range BT.709 in MS-RDPEGFX's fixed-point form (AVC420 streams,
    /// [MS-RDPEGFX] 3.3.8.3.1), rounding down like `ironrdp-egfx`.
    Bt709FullRdpegfx,
    /// Limited-range BT.601 (MS-RDPEVOR video), rounding to nearest.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "no decoder yields BT.601 yet; the shader and its tests keep it"
        )
    )]
    Bt601Limited,
}

/// The chroma planes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chroma {
    /// I420: separate U and V planes.
    Planar { u: Vec<u8>, v: Vec<u8> },
    /// NV12: U and V interleaved in one plane.
    #[cfg_attr(
        all(not(test), all(target_os = "linux", not(feature = "vaapi"))),
        expect(
            dead_code,
            reason = "the Windows (task 8.2), macOS (task 9.2) and VA-API (task 10.1) \
                      decoders hand NV12; without the `vaapi` feature none does"
        )
    )]
    Interleaved(Vec<u8>),
}

/// A decoded 4:2:0 picture; chroma is half the luma size, rounded up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YuvFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub y_stride: u32,
    pub chroma: Chroma,
    /// Bytes per chroma row (both U and V together for NV12).
    pub chroma_stride: u32,
    pub matrix: YuvMatrix,
}

/// The shader's parameters for a matrix: offsets, scales, rounding and the
/// rows of the 3x3 matrix. Shared by the GPU and the CPU reference.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coefficients {
    pub luma_offset: f32,
    pub chroma_offset: f32,
    pub rounding: f32,
    pub luma_scale: f32,
    pub chroma_scale: f32,
    pub rows: [[f32; 3]; 3],
}

impl YuvMatrix {
    pub fn coefficients(self) -> Coefficients {
        match self {
            // R = (256Y + 403V) >> 8, G = (256Y - 48U - 120V) >> 8,
            // B = (256Y + 475U) >> 8; all exact in binary floating point.
            Self::Bt709FullRdpegfx => Coefficients {
                luma_offset: 0.0,
                chroma_offset: 128.0,
                rounding: 0.0,
                luma_scale: 1.0,
                chroma_scale: 1.0,
                rows: [
                    [1.0, 0.0, 403.0 / 256.0],
                    [1.0, -48.0 / 256.0, -120.0 / 256.0],
                    [1.0, 475.0 / 256.0, 0.0],
                ],
            },
            Self::Bt601Limited => Coefficients {
                luma_offset: 16.0,
                chroma_offset: 128.0,
                rounding: 0.5,
                luma_scale: 255.0 / 219.0,
                chroma_scale: 255.0 / 224.0,
                rows: [
                    [1.0, 0.0, 1.402],
                    [1.0, -0.344_136, -0.714_136],
                    [1.0, 1.772, 0.0],
                ],
            },
        }
    }

    /// The uniform buffer for `yuv_convert.wgsl`: the matrix, the chroma
    /// layout and the target pixel of the picture's top-left pixel.
    fn uniform_bytes(self, chroma: ChromaLayout, origin: OutputPoint) -> [u8; 96] {
        let c = self.coefficients();
        let mut floats = [0f32; 20];
        floats[0..4].copy_from_slice(&[c.luma_offset, c.chroma_offset, c.rounding, 0.0]);
        floats[4..8].copy_from_slice(&[c.luma_scale, c.chroma_scale, 0.0, 0.0]);
        for (row, values) in c.rows.iter().enumerate() {
            floats[8 + row * 4..11 + row * 4].copy_from_slice(values);
        }
        let mut out = [0u8; 96];
        for (i, value) in floats.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        let interleaved = match chroma {
            ChromaLayout::Planar => 0u32,
            ChromaLayout::Interleaved => 1,
        };
        out[80..84].copy_from_slice(&interleaved.to_le_bytes());
        out[84..88].copy_from_slice(&origin.x.to_le_bytes());
        out[88..92].copy_from_slice(&origin.y.to_le_bytes());
        out
    }
}

/// How U and V are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChromaLayout {
    /// Two planes (I420).
    Planar,
    /// One plane, U and V alternating (NV12).
    Interleaved,
}

impl YuvFrame {
    pub fn chroma_size(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }

    /// The pixels that are shown. The planes' rows may be longer and more
    /// numerous (a coded size); nothing beyond the visible picture is read.
    pub fn visible(&self) -> PictureSize {
        PictureSize {
            width: self.width,
            height: self.height,
        }
    }

    fn layout(&self) -> ChromaLayout {
        match self.chroma {
            Chroma::Planar { .. } => ChromaLayout::Planar,
            Chroma::Interleaved(_) => ChromaLayout::Interleaved,
        }
    }

    #[cfg(test)]
    fn sample(&self, x: u32, y: u32) -> (u8, u8, u8) {
        let luma = self.y[(y * self.y_stride + x) as usize];
        let (cx, cy) = (x / 2, y / 2);
        let (u, v) = match &self.chroma {
            Chroma::Planar { u, v } => {
                let at = (cy * self.chroma_stride + cx) as usize;
                (u[at], v[at])
            }
            Chroma::Interleaved(uv) => {
                let at = (cy * self.chroma_stride + cx * 2) as usize;
                (uv[at], uv[at + 1])
            }
        };
        (luma, u, v)
    }

    /// The conversion the shader performs, on the CPU, as tight RGBA.
    #[cfg(test)]
    pub fn reference_rgba(&self) -> Vec<u8> {
        let c = self.matrix.coefficients();
        let mut out = Vec::with_capacity((self.width * self.height * 4) as usize);
        for y in 0..self.height {
            for x in 0..self.width {
                let (luma, u, v) = self.sample(x, y);
                let yuv = [
                    (f32::from(luma) - c.luma_offset) * c.luma_scale,
                    (f32::from(u) - c.chroma_offset) * c.chroma_scale,
                    (f32::from(v) - c.chroma_offset) * c.chroma_scale,
                ];
                for row in c.rows {
                    let value = row[0] * yuv[0] + row[1] * yuv[1] + row[2] * yuv[2];
                    out.push((value + c.rounding).floor().clamp(0.0, 255.0) as u8);
                }
                out.push(255);
            }
        }
        out
    }
}

/// Why planes in main memory cannot be converted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PlaneError {
    /// The picture does not fit the GPU's largest texture.
    #[error("a {width}x{height} picture exceeds the GPU's largest texture ({max})")]
    TooLarge { width: u32, height: u32, max: u32 },
    /// A plane's stride is narrower than its visible row, or its data ends
    /// before its last visible row does.
    #[error("the {plane} plane does not hold the picture's rows")]
    Malformed { plane: &'static str },
}

/// Whether `frame`'s planes hold its visible rows and fit textures of at
/// most `max` texels per side. Every visible row but the last is taken at
/// its stride; the last needs only the visible width.
fn check_planes(frame: &YuvFrame, max: u32) -> Result<(), PlaneError> {
    if frame.width > max || frame.height > max {
        return Err(PlaneError::TooLarge {
            width: frame.width,
            height: frame.height,
            max,
        });
    }
    let check = |plane, data: &[u8], row_bytes: u32, stride: u32, rows: u32| {
        let needed = u64::from(stride)
            .checked_mul(u64::from(rows.saturating_sub(1)))
            .and_then(|before_last| before_last.checked_add(u64::from(row_bytes)));
        let holds = row_bytes <= stride
            && (rows == 0
                || needed.is_some_and(|needed| {
                    u64::try_from(data.len()).is_ok_and(|length| needed <= length)
                }));
        if holds {
            Ok(())
        } else {
            Err(PlaneError::Malformed { plane })
        }
    };
    check("Y", &frame.y, frame.width, frame.y_stride, frame.height)?;
    let (chroma_width, chroma_height) = frame.chroma_size();
    let stride = frame.chroma_stride;
    match &frame.chroma {
        Chroma::Planar { u, v } => {
            check("U", u, chroma_width, stride, chroma_height)?;
            check("V", v, chroma_width, stride, chroma_height)
        }
        Chroma::Interleaved(uv) => check(
            "UV",
            uv,
            chroma_width.saturating_mul(2),
            stride,
            chroma_height,
        ),
    }
}

/// A picture's planes on the GPU: uploaded by the converter, or a hardware
/// decoder's surface imported as views.
pub struct PlaneViews<'a> {
    /// `R8Unorm`, one texel per pixel, at least `visible` in size.
    pub luma: &'a wgpu::TextureView,
    pub chroma: ChromaViews<'a>,
    pub matrix: YuvMatrix,
    /// The pixels that are shown. The textures may be larger (a coded size,
    /// such as 1088 rows for 1080); texels beyond the visible picture are
    /// never read.
    pub visible: PictureSize,
}

/// A picture's chroma on the GPU: one texel per 2x2 pixels, at least the
/// visible size halved and rounded up.
pub enum ChromaViews<'a> {
    /// I420 (the software decoder): U and V in two `R8Unorm` views.
    Planar {
        u: &'a wgpu::TextureView,
        v: &'a wgpu::TextureView,
    },
    /// NV12 (hardware decoders): U in red and V in green of one `Rg8Unorm`
    /// view.
    Interleaved(&'a wgpu::TextureView),
}

impl ChromaViews<'_> {
    fn layout(&self) -> ChromaLayout {
        match self {
            Self::Planar { .. } => ChromaLayout::Planar,
            Self::Interleaved(_) => ChromaLayout::Interleaved,
        }
    }

    /// The views for the shader's U and V bindings; NV12 binds its one view
    /// to both.
    pub(super) fn bindings(&self) -> (&wgpu::TextureView, &wgpu::TextureView) {
        match self {
            Self::Planar { u, v } => (u, v),
            Self::Interleaved(uv) => (uv, uv),
        }
    }
}

/// A rectangle of the target in pixels, as a render pass's scissor takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Scissor {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// The target pixels the converter draws for `rects` of a picture of
/// `visible` size whose top-left pixel sits at `origin` of a target of
/// `target` size ([`YuvConverter::convert_views`]): each rectangle clipped
/// to the visible picture and to the target, those left without a pixel
/// dropped. Empty when a conversion would draw nothing.
pub fn drawn_rects(
    rects: &[SurfaceRect],
    visible: PictureSize,
    origin: OutputPoint,
    target: wgpu::Extent3d,
) -> Vec<OutputRect> {
    scissors(rects, visible, origin, target)
        .into_iter()
        .filter_map(|scissor| {
            OutputRect::new(
                scissor.x,
                scissor.y,
                scissor.x + scissor.width,
                scissor.y + scissor.height,
            )
        })
        .collect()
}

/// Where `rects` of a picture of `visible` size land in a target of
/// `target` size when the picture's top-left pixel sits at `origin` of the
/// target. Each rectangle is clipped to the visible picture, moved by
/// `origin` and clipped to the target; a rectangle left without a pixel is
/// dropped. So every scissor has a pixel, lies inside the target, and covers
/// only target pixels whose picture pixel (target pixel minus `origin`) is
/// visible. Positions beyond `u32` lie outside every target.
fn scissors(
    rects: &[SurfaceRect],
    visible: PictureSize,
    origin: OutputPoint,
    target: wgpu::Extent3d,
) -> Vec<Scissor> {
    rects
        .iter()
        .filter_map(|rect| {
            let right = u32::from(rect.right()).min(visible.width);
            let bottom = u32::from(rect.bottom()).min(visible.height);
            let x = origin.x.checked_add(u32::from(rect.left()))?;
            let y = origin.y.checked_add(u32::from(rect.top()))?;
            let width = origin
                .x
                .saturating_add(right)
                .min(target.width)
                .checked_sub(x)
                .filter(|width| *width > 0)?;
            let height = origin
                .y
                .saturating_add(bottom)
                .min(target.height)
                .checked_sub(y)
                .filter(|height| *height > 0)?;
            Some(Scissor {
                x,
                y,
                width,
                height,
            })
        })
        .collect()
}

/// The texel format of a plane texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaneFormat {
    /// One byte per texel: luma, or U or V of I420.
    R8,
    /// Two bytes per texel: U and V of NV12.
    Rg8,
}

impl PlaneFormat {
    fn texture_format(self) -> wgpu::TextureFormat {
        match self {
            Self::R8 => wgpu::TextureFormat::R8Unorm,
            Self::Rg8 => wgpu::TextureFormat::Rg8Unorm,
        }
    }

    fn texel_bytes(self) -> u32 {
        match self {
            Self::R8 => 1,
            Self::Rg8 => 2,
        }
    }
}

/// A texture the converter uploads one plane into.
struct Plane {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    format: PlaneFormat,
}

impl Plane {
    fn new(
        device: &wgpu::Device,
        label: &str,
        format: PlaneFormat,
        (width, height): (u32, u32),
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: format.texture_format(),
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&Default::default());
        Self {
            texture,
            view,
            format,
        }
    }

    /// Writes the texture's size from `data`, whose rows are `stride` bytes
    /// apart; bytes beyond each row and rows beyond the last are not read,
    /// and the last row may end at the texture's width (see `row_uploads`,
    /// which every upload of this module goes through).
    fn write(&self, queue: &wgpu::Queue, data: &[u8], stride: u32) {
        let size = self.texture.size();
        let row_bytes = size.width.saturating_mul(self.format.texel_bytes());
        for upload in row_uploads(data.len(), row_bytes, stride, size.height) {
            let Some(bytes) = data.get(upload.bytes) else {
                continue;
            };
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: upload.first_row,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(upload.bytes_per_row),
                    rows_per_image: Some(upload.rows),
                },
                wgpu::Extent3d {
                    width: size.width,
                    height: upload.rows,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

/// One `write_texture` of a plane: the bytes handed to wgpu, the texture
/// rows they fill, and the distance between their rows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RowUpload {
    bytes: Range<usize>,
    first_row: u32,
    rows: u32,
    bytes_per_row: u32,
}

/// How a plane of `rows` rows of `row_bytes` bytes, `stride` bytes apart in
/// `len` bytes, is handed to wgpu, so that wgpu cannot read past the plane.
///
/// wgpu-core 24.0.5's `Queue::write_texture` copies row by row whenever
/// `bytes_per_row` differs from its staging pitch (256 on DX12, 4 on Metal
/// and GL), and copies `min(staging pitch, bytes_per_row)` bytes of every
/// row, the last one included, without a bounds check. Its validation only
/// asks for `bytes_per_row * (rows - 1) + row_bytes` bytes. So every upload
/// gets exactly `bytes_per_row * rows` bytes: a plane whose last row is cut
/// at the visible width (as decoders may hand it) has that row uploaded on
/// its own, with `row_bytes` as its pitch.
///
/// wgpu-core 31.0.1 copies only `row_bytes` of each row (`write_texture_inner`
/// in `device/queue.rs`), so one upload of the whole plane would do now; the
/// split is kept so that the upgrade to 31 changes nothing here, and can go
/// together with `session_picture::piece_uploads`.
///
/// `len` must hold the rows and `stride` must be at least `row_bytes` (see
/// `check_planes`); otherwise the rows that are missing get no upload.
fn row_uploads(len: usize, row_bytes: u32, stride: u32, rows: u32) -> Vec<RowUpload> {
    let (row_bytes_n, stride_n) = (row_bytes as usize, stride as usize);
    if row_bytes > stride {
        return Vec::new();
    }
    let Some(last) = rows.checked_sub(1) else {
        return Vec::new();
    };
    if let Some(full) = stride_n
        .checked_mul(rows as usize)
        .filter(|full| *full <= len)
    {
        return vec![RowUpload {
            bytes: 0..full,
            first_row: 0,
            rows,
            bytes_per_row: stride,
        }];
    }
    let Some(before_last) = stride_n
        .checked_mul(last as usize)
        .filter(|before_last| *before_last <= len)
    else {
        return Vec::new();
    };
    let mut uploads = Vec::with_capacity(2);
    if last > 0 {
        uploads.push(RowUpload {
            bytes: 0..before_last,
            first_row: 0,
            rows: last,
            bytes_per_row: stride,
        });
    }
    if let Some(end) = before_last
        .checked_add(row_bytes_n)
        .filter(|end| *end <= len)
    {
        uploads.push(RowUpload {
            bytes: before_last..end,
            first_row: last,
            rows: 1,
            bytes_per_row: row_bytes,
        });
    }
    uploads
}

/// The chroma textures of uploaded planes.
enum ChromaPlanes {
    Planar { u: Plane, v: Plane },
    Interleaved(Plane),
}

/// A picture's planes uploaded from main memory, in textures of its visible
/// size. The AVC444 converter (`super::avc444`) keeps one per view.
pub(super) struct UploadedPlanes {
    visible: PictureSize,
    luma: Plane,
    chroma: ChromaPlanes,
}

impl UploadedPlanes {
    /// Writes `frame`'s visible planes into textures: into `reuse` when it
    /// was made for the same size and chroma layout, into new ones
    /// otherwise.
    pub(super) fn upload(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &YuvFrame,
        reuse: Option<Self>,
    ) -> Result<Self, PlaneError> {
        check_planes(frame, device.limits().max_texture_dimension_2d)?;
        let planes = reuse
            .filter(|planes| planes.visible == frame.visible() && planes.layout() == frame.layout())
            .unwrap_or_else(|| Self::new(device, frame));
        planes.luma.write(queue, &frame.y, frame.y_stride);
        match (&planes.chroma, &frame.chroma) {
            (
                ChromaPlanes::Planar { u, v },
                Chroma::Planar {
                    u: u_data,
                    v: v_data,
                },
            ) => {
                u.write(queue, u_data, frame.chroma_stride);
                v.write(queue, v_data, frame.chroma_stride);
            }
            (ChromaPlanes::Interleaved(uv), Chroma::Interleaved(data)) => {
                uv.write(queue, data, frame.chroma_stride);
            }
            // Ruled out above: the layouts are equal.
            (ChromaPlanes::Planar { .. }, Chroma::Interleaved(_))
            | (ChromaPlanes::Interleaved(_), Chroma::Planar { .. }) => {}
        }
        Ok(planes)
    }

    fn new(device: &wgpu::Device, frame: &YuvFrame) -> Self {
        let chroma_size = frame.chroma_size();
        let chroma = match frame.layout() {
            ChromaLayout::Planar => ChromaPlanes::Planar {
                u: Plane::new(device, "yuv-u", PlaneFormat::R8, chroma_size),
                v: Plane::new(device, "yuv-v", PlaneFormat::R8, chroma_size),
            },
            ChromaLayout::Interleaved => ChromaPlanes::Interleaved(Plane::new(
                device,
                "yuv-uv",
                PlaneFormat::Rg8,
                chroma_size,
            )),
        };
        Self {
            visible: frame.visible(),
            luma: Plane::new(
                device,
                "yuv-y",
                PlaneFormat::R8,
                (frame.width, frame.height),
            ),
            chroma,
        }
    }

    fn layout(&self) -> ChromaLayout {
        match self.chroma {
            ChromaPlanes::Planar { .. } => ChromaLayout::Planar,
            ChromaPlanes::Interleaved(_) => ChromaLayout::Interleaved,
        }
    }

    pub(super) fn views(&self, matrix: YuvMatrix) -> PlaneViews<'_> {
        PlaneViews {
            luma: &self.luma.view,
            chroma: match &self.chroma {
                ChromaPlanes::Planar { u, v } => ChromaViews::Planar {
                    u: &u.view,
                    v: &v.view,
                },
                ChromaPlanes::Interleaved(uv) => ChromaViews::Interleaved(&uv.view),
            },
            matrix,
            visible: self.visible,
        }
    }
}

/// Converts YUV planes into an RGBA texture on the GPU.
pub struct YuvConverter {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    uniforms: wgpu::Buffer,
    /// The textures `convert_planes` uploaded the last picture into, reused
    /// while pictures keep their size and chroma layout.
    planes: Option<UploadedPlanes>,
}

impl YuvConverter {
    /// `target` is the format of the picture texture (RGBA8).
    pub fn new(device: &wgpu::Device, target: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv-convert"),
            source: wgpu::ShaderSource::Wgsl(include_str!("yuv_convert.wgsl").into()),
        });
        let plane = |binding| wgpu::BindGroupLayoutEntry {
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
            label: Some("yuv-convert"),
            entries: &[
                plane(0),
                plane(1),
                plane(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv-convert"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv-convert"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv-convert"),
            size: 96,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            layout,
            uniforms,
            planes: None,
        }
    }

    /// Converts the pixels of `rects` of the picture in `planes` into
    /// `target`, with the picture's top-left pixel at `origin` of the target.
    ///
    /// `rects` are in the picture's coordinates. Each is clipped to the
    /// visible picture and then, moved by `origin`, to the target; an empty
    /// or fully clipped rectangle draws nothing, and pixels covered by
    /// overlapping rectangles are drawn once per rectangle with the same
    /// value. Every other pixel of the target keeps its value. Pixel (x, y)
    /// reads luma texel (x, y) and chroma texel (x / 2, y / 2) with exact
    /// loads, so no texel beyond the visible picture is read and
    /// `Bt709FullRdpegfx` gives upstream's `Yuv420Frame::to_rgba` bit for
    /// bit.
    ///
    /// `target` must have the converter's format and allow rendering; the
    /// views must be at least as large as `planes.visible` (chroma: halved,
    /// rounded up). This call does not check the views' sizes (wgpu 24 gave
    /// no way to; since wgpu 26 `TextureView::texture` does): the caller
    /// that makes the views (the import of a decoder's surface) must check
    /// them against the textures it creates. The work is submitted before
    /// this returns, so the next call may change the converter's uniforms
    /// and the views' contents.
    pub fn convert_views(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        planes: &PlaneViews<'_>,
        rects: &[SurfaceRect],
        origin: OutputPoint,
        target: &wgpu::Texture,
    ) {
        let scissors = scissors(rects, planes.visible, origin, target.size());
        if scissors.is_empty() {
            return;
        }
        queue.write_buffer(
            &self.uniforms,
            0,
            &planes.matrix.uniform_bytes(planes.chroma.layout(), origin),
        );
        let (u, v) = planes.chroma.bindings();
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv-convert"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(planes.luma),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(u),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(v),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.uniforms.as_entire_binding(),
                },
            ],
        });
        let view = target.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            // One pass for every rectangle: the target is loaded, not
            // cleared, and each rectangle is a scissor over a triangle that
            // covers the target. Fragments outside the scissor are discarded
            // before shading, so a rectangle costs only its own pixels.
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("yuv-convert"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            for scissor in scissors {
                pass.set_scissor_rect(scissor.x, scissor.y, scissor.width, scissor.height);
                pass.draw(0..3, 0..1);
            }
        }
        queue.submit([encoder.finish()]);
    }

    /// Uploads `frame`'s visible planes and converts them as
    /// [`Self::convert_views`] does. The plane textures are kept and reused
    /// while pictures keep their size and chroma layout. Each plane's last
    /// visible row may end at the visible width; every other row is taken
    /// at the stride.
    ///
    /// When no rectangle keeps a pixel after clipping, returns `Ok(())`
    /// without checking the planes, uploading or drawing. Otherwise fails
    /// without uploading or drawing when the planes do not hold the
    /// picture's rows or the picture exceeds the GPU's largest texture.
    pub fn convert_planes(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &YuvFrame,
        rects: &[SurfaceRect],
        origin: OutputPoint,
        target: &wgpu::Texture,
    ) -> Result<(), PlaneError> {
        if scissors(rects, frame.visible(), origin, target.size()).is_empty() {
            return Ok(());
        }
        let planes = UploadedPlanes::upload(device, queue, frame, self.planes.take())?;
        self.convert_views(
            device,
            queue,
            &planes.views(frame.matrix),
            rects,
            origin,
            target,
        );
        self.planes = Some(planes);
        Ok(())
    }

    /// Converts the whole of `frame` into `target` at its top-left corner;
    /// `target` should be `frame`'s size. Uploads into new textures on every
    /// call. Planes that [`Self::convert_planes`] would refuse are logged and
    /// not drawn. Kept for the tests written before the rectangles existed.
    #[cfg(test)]
    pub fn convert(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &YuvFrame,
        target: &wgpu::Texture,
    ) {
        let side = |pixels: u32| u16::try_from(pixels).unwrap_or(u16::MAX);
        let Some(whole) = SurfaceRect::new(0, 0, side(frame.width), side(frame.height)) else {
            return;
        };
        let origin = OutputPoint { x: 0, y: 0 };
        if scissors(&[whole], frame.visible(), origin, target.size()).is_empty() {
            return;
        }
        match UploadedPlanes::upload(device, queue, frame, None) {
            Ok(planes) => self.convert_views(
                device,
                queue,
                &planes.views(frame.matrix),
                &[whole],
                origin,
                target,
            ),
            Err(error) => log::warn!("YUV picture not converted: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture with every luma value and a spread of chroma values.
    fn synthetic(width: u32, height: u32, matrix: YuvMatrix) -> YuvFrame {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let y = (0..width * height).map(|i| (i * 7 % 256) as u8).collect();
        let u = (0..cw * ch).map(|i| (i * 13 % 256) as u8).collect();
        let v = (0..cw * ch).map(|i| (255 - i * 29 % 256) as u8).collect();
        YuvFrame {
            width,
            height,
            y,
            y_stride: width,
            chroma: Chroma::Planar { u, v },
            chroma_stride: cw,
            matrix,
        }
    }

    #[test]
    fn the_reference_matches_ironrdp_egfx_exactly() {
        let frame = synthetic(37, 21, YuvMatrix::Bt709FullRdpegfx);
        let Chroma::Planar { u, v } = &frame.chroma else {
            unreachable!()
        };
        let upstream = ironrdp_egfx::decode::Yuv420Frame::new(
            37,
            21,
            frame.y.clone(),
            37,
            u.clone(),
            v.clone(),
            frame.chroma_stride as usize,
        )
        .unwrap()
        .to_rgba();
        assert_eq!(frame.reference_rgba(), upstream.data());
    }

    #[test]
    fn nv12_and_i420_give_the_same_picture() {
        let planar = synthetic(9, 5, YuvMatrix::Bt601Limited);
        let Chroma::Planar { u, v } = &planar.chroma else {
            unreachable!()
        };
        let uv = u.iter().zip(v).flat_map(|(u, v)| [*u, *v]).collect();
        let interleaved = YuvFrame {
            chroma: Chroma::Interleaved(uv),
            chroma_stride: planar.chroma_stride * 2,
            ..planar.clone()
        };
        assert_eq!(interleaved.reference_rgba(), planar.reference_rgba());
    }

    #[test]
    fn limited_range_maps_black_and_white() {
        let frame = |y| YuvFrame {
            width: 1,
            height: 1,
            y: vec![y],
            y_stride: 1,
            chroma: Chroma::Planar {
                u: vec![128],
                v: vec![128],
            },
            chroma_stride: 1,
            matrix: YuvMatrix::Bt601Limited,
        };
        assert_eq!(frame(16).reference_rgba(), vec![0, 0, 0, 255]);
        assert_eq!(frame(235).reference_rgba(), vec![255, 255, 255, 255]);
    }

    /// The shader against the reference, on a real GPU. Machines without one
    /// (CI) skip it with a note instead of failing.
    #[test]
    fn the_gpu_conversion_matches_the_reference() {
        let instance = wgpu::Instance::new(crate::renderer::display_path::instance_descriptor(
            wgpu::Backends::VULKAN
                | wgpu::Backends::GL
                | wgpu::Backends::METAL
                | wgpu::Backends::DX12,
        ));
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&Default::default())) else {
            eprintln!("skipped: no GPU adapter");
            return;
        };
        let Ok((device, queue)) = pollster::block_on(adapter.request_device(&Default::default()))
        else {
            eprintln!("skipped: no GPU device");
            return;
        };
        let converter = YuvConverter::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        for matrix in [YuvMatrix::Bt709FullRdpegfx, YuvMatrix::Bt601Limited] {
            // 64 pixels wide: rows are 256 bytes, as buffer copies require.
            let frame = synthetic(64, 9, matrix);
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: 64,
                    height: 9,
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
            converter.convert(&device, &queue, &frame, &target);
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 64 * 9 * 4,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                target.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(64 * 4),
                        rows_per_image: Some(9),
                    },
                },
                target.size(),
            );
            queue.submit([encoder.finish()]);
            readback.slice(..).map_async(wgpu::MapMode::Read, |_| {});
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(std::time::Duration::from_secs(60)),
                })
                .expect("the GPU finishes the copy");
            let gpu = readback
                .slice(..)
                .get_mapped_range()
                .expect("the read-back is mapped")
                .to_vec();
            let reference = frame.reference_rgba();
            let worst = gpu
                .iter()
                .zip(&reference)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap();
            match matrix {
                YuvMatrix::Bt709FullRdpegfx => {
                    assert_eq!(gpu, reference, "exact, like ironrdp-egfx")
                }
                // Float rounding may land on the other side of .5.
                YuvMatrix::Bt601Limited => assert!(worst <= 1, "off by {worst}"),
            }
        }
    }
}

// Tests written to protect this file before it is reduced live in a file of their own.
#[cfg(test)]
mod protect;

#[cfg(test)]
mod views_tests;

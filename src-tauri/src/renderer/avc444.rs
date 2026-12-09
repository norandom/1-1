//! AVC444 and AVC444v2 on the GPU (spec rdp-h264-zero-copy, task 4.1,
//! design "Avc444"): per surface a 4:4:4 picture that mirrors upstream's
//! `Yuv444Frame` (ironrdp-egfx 0.5.0, `avc444.rs`), the two views of an
//! update applied to it, and its rectangles converted into the session's
//! picture, pixel for pixel as upstream's `decode_avc444` paints them.
//!
//! The state ([`Avc444State`]) is one `Rgba8Uint` texture of the surface
//! padded to whole macroblocks, as upstream's planes are: Y, U and V in red,
//! green and blue, alpha unused. It is created as upstream creates its
//! frame (Y 0, U and V 128) and lives as long as the surface's frame lives
//! upstream; the caller follows upstream's points for that, as the tap's
//! CPU mode does (`rdp::egfx::tap::avc444::Releases`).
//!
//! One [`Avc444Converter::apply`] is one update, one submit and two render
//! passes over the update's rectangles only: the first writes the state
//! (the main view, then the auxiliary view), the second converts every
//! rectangle of both views into the target, after both views, as upstream
//! paints. Upstream's rectangle arithmetic is done on the CPU (`areas`) and
//! drawn through scissors; what depends on the pixel is the shader's
//! (`avc444.wgsl`), with integer arithmetic on loaded texels only.
//!
//! A view's planes are on the GPU (a hardware decoder's surface, imported)
//! or in main memory (the software decoder, uploaded here), each view on
//! its own. The decoder's colour matrix is not read: upstream converts
//! AVC444 with MS-RDPEGFX's fixed transform whatever the decoder says, and
//! so does the tap's CPU mode.
//!
//! The session's GPU picture keeps a state per AVC444 surface and applies
//! the tap's AVC444 operations with one converter per device (task 4.2,
//! `session_picture`); a state goes back to the CPU through a read-back of
//! its texels ([`Avc444State::read`], [`upstream_frame`]).

use std::fmt;

use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::decode::DecoderError;

use super::picture::{OutputPoint, OutputRect, PictureSize, SurfaceRect};
use super::session_picture::{GpuWait, ReadFailure, read_texture};
use super::shared_frame::Avc444Texels;
use super::yuv::{self, ChromaViews, PlaneError, PlaneViews, UploadedPlanes, YuvFrame};
use areas::StateRect;

mod areas;
mod hand_over;

/// The state's texel format: Y, U and V as integers, alpha unused.
const STATE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Uint;

/// Upstream pads its 4:4:4 planes to whole macroblocks of this side.
const MACROBLOCK: u32 = 16;

/// The bytes of the shader's parameters (`Params` in `avc444.wgsl`).
const UNIFORM_BYTES: usize = 48;

/// A surface's 4:4:4 picture on the GPU, as upstream's `Yuv444Frame` holds
/// it: the surface's size padded to whole macroblocks, Y in red, U in green,
/// V in blue, alpha 0. Its texture can be copied from, which hands the
/// picture back to upstream ([`Self::read`], [`upstream_frame`]).
#[derive(Debug)]
pub struct Avc444State {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// The surface's width and height, upstream's frame's.
    surface: (u16, u16),
}

/// A state cannot be made for a surface of this size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StateSizeError {
    /// A side of the surface is zero.
    #[error("a {width}x{height} surface has no pixel for a 4:4:4 picture")]
    Empty { width: u16, height: u16 },
    /// A padded side exceeds the GPU's largest texture.
    #[error(
        "a {width}x{height} surface's 4:4:4 picture exceeds the GPU's largest texture \
         (padded sides of at most {max} texels)"
    )]
    TooLarge { width: u16, height: u16, max: u32 },
}

/// Why texels do not make upstream's frame ([`upstream_frame`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HandOverError {
    /// The texels are not the padded picture's size.
    #[error("{got} bytes of 4:4:4 texels for a {width}x{height} surface, which needs {needed}")]
    Length {
        width: u16,
        height: u16,
        got: usize,
        needed: usize,
    },
    /// Upstream refuses the views made of them (not reachable for texels of
    /// the right length: their planes hold every row).
    #[error("upstream refuses the 4:4:4 picture's views: {0}")]
    Upstream(String),
}

impl Avc444State {
    /// A new surface's picture, as upstream's `Yuv444Frame::new`: Y 0, U and
    /// V 128 in every texel. The clear is submitted before this returns.
    ///
    /// # Errors
    ///
    /// When the surface has no pixel or its padded size exceeds the GPU's
    /// largest texture.
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u16,
        height: u16,
    ) -> Result<Self, StateSizeError> {
        let max = device.limits().max_texture_dimension_2d;
        let padded = |side: u16| u32::from(side).next_multiple_of(MACROBLOCK);
        let size = wgpu::Extent3d {
            width: padded(width),
            height: padded(height),
            depth_or_array_layers: 1,
        };
        if width == 0 || height == 0 {
            return Err(StateSizeError::Empty { width, height });
        }
        if size.width > max || size.height > max {
            return Err(StateSizeError::TooLarge { width, height, max });
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("avc444-state"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: STATE_FORMAT,
            // Written by the views' pass, read by the conversion, copied
            // from when the picture goes back to upstream.
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        // An integer format takes the clear colour as integers.
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("avc444-state-new"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.0,
                        g: 128.0,
                        b: 128.0,
                        a: 0.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        }));
        queue.submit([encoder.finish()]);
        Ok(Self {
            texture,
            view,
            surface: (width, height),
        })
    }

    /// The state's texture: `Rgba8Uint`, the surface's size rounded up to
    /// multiples of 16, `COPY_SRC`.
    #[cfg(test)]
    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// The surface's width and height.
    #[cfg(test)]
    pub fn surface(&self) -> (u16, u16) {
        self.surface
    }

    /// The state's texels as they are once the GPU has done the work
    /// submitted so far: the way from the GPU back to the CPU mode (task
    /// 4.2), which [`upstream_frame`] turns into upstream's frame. Blocks
    /// the calling (render) thread for one copy and one map, as a read-back
    /// of a session picture does (`SessionPicture::read`).
    ///
    /// # Errors
    ///
    /// As a session picture's read-back: refused by the GPU, or the device
    /// taken as lost while waiting, after which it must not be used again.
    pub(super) fn read(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        wait: GpuWait,
    ) -> Result<Avc444Texels, ReadFailure> {
        let size = self.texture.size();
        let whole = OutputRect::new(0, 0, size.width, size.height)
            .ok_or_else(|| ReadFailure::Refused("a 4:4:4 picture without texels".to_owned()))?;
        let mut pieces = read_texture(device, queue, &self.texture, &[whole], wait)?;
        let texels = pieces.pop().map(|piece| piece.rgba).unwrap_or_default();
        Ok(Avc444Texels {
            surface: self.surface,
            texels,
        })
    }
}

/// Upstream's frame holding the 4:4:4 picture `texels` read back from a
/// state ([`Avc444State::read`]): the way from the GPU back to the CPU mode.
/// The frame's views are built from the texels in the AVC444 layout and
/// applied over the whole surface, which writes every sample a view of
/// upstream can write; the others are never written on either side. The
/// way there is [`Avc444Converter::restore`].
///
/// # Errors
///
/// When the texels are not the padded picture's size.
pub fn upstream_frame(texels: &Avc444Texels) -> Result<Yuv444Frame, HandOverError> {
    hand_over::frame_from_texels(texels.surface, &texels.texels)
}

/// Where one view's planes are.
pub enum ViewPlanes<'a> {
    /// On the GPU: a hardware decoder's surface as imported
    /// (`import::ImportedPlanes::views`), or planes uploaded elsewhere.
    Gpu(PlaneViews<'a>),
    /// In main memory: the converter uploads them into textures it keeps
    /// for this view and reuses while the size and chroma layout stay.
    Memory(&'a YuvFrame),
}

impl fmt::Debug for ViewPlanes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gpu(views) => f.debug_tuple("Gpu").field(&views.visible).finish(),
            Self::Memory(frame) => f.debug_tuple("Memory").field(&frame.visible()).finish(),
        }
    }
}

/// One view of an update: its picture and the update's region rectangles
/// for it, in surface coordinates, as the wire has them (empty ones kept:
/// upstream widens even those to chroma blocks).
#[derive(Debug)]
pub struct ViewUpdate<'a> {
    pub planes: ViewPlanes<'a>,
    pub rects: &'a [SurfaceRect],
}

/// The auxiliary view of an update and its packing, which the update's
/// codec gives (AVC444: `V1`, AVC444v2: `V2`).
#[derive(Debug)]
pub struct AuxiliaryUpdate<'a> {
    pub layout: Avc444Layout,
    pub view: ViewUpdate<'a>,
}

/// One AVC444 update of a surface: the views upstream's `decode_avc444`
/// applies, each present when the update carries it and it decoded (both,
/// the main view alone for luma-only, the auxiliary view alone for
/// chroma-only).
#[derive(Debug)]
pub struct Avc444Update<'a> {
    pub main: Option<ViewUpdate<'a>>,
    pub auxiliary: Option<AuxiliaryUpdate<'a>>,
}

/// Why a state cannot be restored from upstream's frame.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    /// The frame belongs to a surface of another size.
    #[error("a {frame:?} picture cannot restore the 4:4:4 picture of a {state:?} surface")]
    Size {
        frame: (u16, u16),
        state: (u16, u16),
    },
    /// Upstream does not split the frame into views.
    #[error("upstream's 4:4:4 picture was not split: {0}")]
    Split(#[from] DecoderError),
    /// The views' planes were not uploaded.
    #[error(transparent)]
    Planes(#[from] PlaneError),
}

/// Applies AVC444 updates to surfaces' states and converts their
/// rectangles into a session's picture. One converter serves every surface
/// and session of a device.
pub struct Avc444Converter {
    passes: Passes,
    /// The textures the main view's planes from memory were uploaded into.
    main_planes: Option<UploadedPlanes>,
    /// The same for the auxiliary view, which the same update can carry.
    auxiliary_planes: Option<UploadedPlanes>,
}

impl fmt::Debug for Avc444Converter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Avc444Converter")
            .field("main_planes", &self.main_planes.is_some())
            .field("auxiliary_planes", &self.auxiliary_planes.is_some())
            .finish_non_exhaustive()
    }
}

impl Avc444Converter {
    /// `target` is the format of the session picture (RGBA8 unorm).
    pub fn new(device: &wgpu::Device, target: wgpu::TextureFormat) -> Self {
        Self {
            passes: Passes::new(device, target),
            main_planes: None,
            auxiliary_planes: None,
        }
    }

    /// Applies `update` to `state` as upstream's `decode_avc444` applies it
    /// to the surface's frame, then converts the rectangles upstream paints
    /// into `target`, with the surface's first pixel at `origin` of it.
    ///
    /// The main view goes first, then the auxiliary view in its layout;
    /// then each rectangle of the main view and of the auxiliary view,
    /// clipped to the surface, moved by `origin` and clipped to `target`, is
    /// converted with the reverse filter and upstream's transform. Every
    /// other pixel of `target` keeps its value; the state changes only where
    /// upstream's frame changes. The work is submitted before this returns,
    /// also when it draws nothing, so what an import staged on the queue
    /// rides on that submit, and the next call may change the uniforms and
    /// the uploaded planes.
    ///
    /// `target` must have the converter's format and allow rendering; the
    /// views of a [`ViewPlanes::Gpu`] must be at least their visible size
    /// (chroma halved, rounded up), as `import::ImportedPlanes` checks.
    ///
    /// # Errors
    ///
    /// When planes in memory do not hold their rows or exceed the GPU's
    /// largest texture; nothing is drawn then, and neither `state` nor
    /// `target` changes.
    pub fn apply(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        state: &mut Avc444State,
        update: Avc444Update<'_>,
        origin: OutputPoint,
        target: &wgpu::Texture,
    ) -> Result<(), PlaneError> {
        let Self {
            passes,
            main_planes,
            auxiliary_planes,
        } = self;
        let slots = Slots {
            main: main_planes,
            auxiliary: auxiliary_planes,
        };
        record(
            passes,
            device,
            queue,
            state,
            update,
            slots,
            Some(Paint { origin, target }),
        )
    }

    /// Makes `state` hold `frame`'s picture, the CPU's (upstream's) picture
    /// of the same surface, without painting: the frame is split into two
    /// views (`Yuv444Frame::split`, the AVC444 layout) and both are applied
    /// over the whole surface, which writes every sample a view of upstream
    /// can write. The way back is [`Avc444State::read`] and
    /// [`upstream_frame`]. The views, of the padded size, go through
    /// textures of their own, so the next update's planes from memory still
    /// find theirs.
    ///
    /// # Errors
    ///
    /// When `frame` is of another size than `state`'s surface, or upstream
    /// cannot split it; `state` does not change then.
    pub fn restore(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        state: &mut Avc444State,
        frame: &Yuv444Frame,
    ) -> Result<(), RestoreError> {
        let size = (frame.width(), frame.height());
        if size != state.surface {
            return Err(RestoreError::Size {
                frame: size,
                state: state.surface,
            });
        }
        let (main, auxiliary) = hand_over::views_of(frame)?;
        let whole = [hand_over::whole()];
        let update = Avc444Update {
            main: Some(ViewUpdate {
                planes: ViewPlanes::Memory(&main),
                rects: &whole,
            }),
            auxiliary: Some(AuxiliaryUpdate {
                layout: Avc444Layout::V1,
                view: ViewUpdate {
                    planes: ViewPlanes::Memory(&auxiliary),
                    rects: &whole,
                },
            }),
        };
        let (mut main_slot, mut auxiliary_slot) = (None, None);
        let slots = Slots {
            main: &mut main_slot,
            auxiliary: &mut auxiliary_slot,
        };
        Ok(record(
            &self.passes,
            device,
            queue,
            state,
            update,
            slots,
            None,
        )?)
    }
}

/// Where an update's planes from memory are uploaded.
struct Slots<'s> {
    main: &'s mut Option<UploadedPlanes>,
    auxiliary: &'s mut Option<UploadedPlanes>,
}

/// Uploads `update`'s planes from memory into `slots`, then records and
/// submits the views' pass and, with `paint`, the conversion's.
fn record(
    passes: &Passes,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    state: &mut Avc444State,
    update: Avc444Update<'_>,
    slots: Slots<'_>,
    paint: Option<Paint<'_>>,
) -> Result<(), PlaneError> {
    let Avc444Update { main, auxiliary } = update;
    let surface = state.surface;
    // Planes in memory are uploaded before anything is recorded, so a
    // refusal draws nothing.
    let main = match main {
        Some(view) => {
            let planes = on_gpu(device, queue, view.planes, slots.main)?;
            Some(MainDraw::new(planes, view.rects, surface))
        }
        None => None,
    };
    let auxiliary = match auxiliary {
        Some(AuxiliaryUpdate { layout, view }) => {
            let planes = on_gpu(device, queue, view.planes, slots.auxiliary)?;
            Some(AuxiliaryDraw::new(layout, planes, view.rects, surface))
        }
        None => None,
    };
    passes.encode(
        device,
        queue,
        state,
        main.as_ref(),
        auxiliary.as_ref(),
        paint,
    );
    Ok(())
}

/// `planes` as views on the GPU: themselves, or uploaded into `slot`;
/// `None` for a picture without a pixel, from which upstream takes nothing
/// (its rows are missing) and which no texture can hold.
fn on_gpu<'a>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    planes: ViewPlanes<'a>,
    slot: &'a mut Option<UploadedPlanes>,
) -> Result<Option<PlaneViews<'a>>, PlaneError> {
    let views = match planes {
        ViewPlanes::Gpu(views) => views,
        ViewPlanes::Memory(frame) if frame.width == 0 || frame.height == 0 => return Ok(None),
        ViewPlanes::Memory(frame) => {
            let uploaded = UploadedPlanes::upload(device, queue, frame, slot.take())?;
            slot.insert(uploaded).views(frame.matrix)
        }
    };
    Ok((views.visible.width > 0 && views.visible.height > 0).then_some(views))
}

/// Where an update's rectangles are painted.
struct Paint<'a> {
    origin: OutputPoint,
    target: &'a wgpu::Texture,
}

/// The main view of an update and what it writes.
struct MainDraw<'a> {
    /// `None` for a picture without a pixel, which writes nothing.
    planes: Option<PlaneViews<'a>>,
    /// Painted after both views, whatever the view wrote.
    rects: &'a [SurfaceRect],
    /// Luma and chroma.
    full: Vec<StateRect>,
    /// Chroma alone: the rest of each rectangle's block area.
    chroma_only: Vec<StateRect>,
}

impl<'a> MainDraw<'a> {
    fn new(planes: Option<PlaneViews<'a>>, rects: &'a [SurfaceRect], surface: (u16, u16)) -> Self {
        let (mut full, mut chroma_only) = (Vec::new(), Vec::new());
        if let Some(planes) = &planes {
            for rect in rects {
                if let Some(areas) = areas::main_areas(*rect, surface, planes.visible) {
                    full.extend(areas.luma);
                    chroma_only.extend(areas.chroma_only());
                }
            }
        }
        Self {
            planes,
            rects,
            full,
            chroma_only,
        }
    }
}

/// The auxiliary view of an update and the block areas it may write.
struct AuxiliaryDraw<'a> {
    layout: Avc444Layout,
    /// `None` for a picture without a pixel, which writes nothing.
    planes: Option<PlaneViews<'a>>,
    /// Painted after both views, whatever the view wrote.
    rects: &'a [SurfaceRect],
    areas: Vec<StateRect>,
}

impl<'a> AuxiliaryDraw<'a> {
    fn new(
        layout: Avc444Layout,
        planes: Option<PlaneViews<'a>>,
        rects: &'a [SurfaceRect],
        surface: (u16, u16),
    ) -> Self {
        let areas = match planes {
            Some(_) => rects
                .iter()
                .filter_map(|rect| areas::block_area(*rect, surface))
                .collect(),
            None => Vec::new(),
        };
        Self {
            layout,
            planes,
            rects,
            areas,
        }
    }
}

/// The pipelines, their layouts and the uniforms of the two passes.
struct Passes {
    /// The main view over a luma area: every channel.
    main_full: wgpu::RenderPipeline,
    /// The main view over the rest of a block area: chroma alone.
    main_chroma: wgpu::RenderPipeline,
    auxiliary_v1: wgpu::RenderPipeline,
    auxiliary_v2: wgpu::RenderPipeline,
    convert: wgpu::RenderPipeline,
    view_layout: wgpu::BindGroupLayout,
    state_layout: wgpu::BindGroupLayout,
    uniforms: wgpu::Buffer,
}

impl Passes {
    fn new(device: &wgpu::Device, target: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("avc444"),
            source: wgpu::ShaderSource::Wgsl(include_str!("avc444.wgsl").into()),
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
        let uniforms_entry = wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let view_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("avc444-view"),
            entries: &[plane(0), plane(1), plane(2), uniforms_entry],
        });
        let state_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("avc444-state"),
            entries: &[
                uniforms_entry,
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let pipeline = |layout: &wgpu::BindGroupLayout,
                        entry_point: &str,
                        format: wgpu::TextureFormat,
                        write_mask: wgpu::ColorWrites| {
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry_point),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry_point),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry_point),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let chroma = wgpu::ColorWrites::GREEN | wgpu::ColorWrites::BLUE;
        Self {
            main_full: pipeline(
                &view_layout,
                "fs_main",
                STATE_FORMAT,
                wgpu::ColorWrites::ALL,
            ),
            main_chroma: pipeline(&view_layout, "fs_main", STATE_FORMAT, chroma),
            auxiliary_v1: pipeline(&view_layout, "fs_auxiliary_v1", STATE_FORMAT, chroma),
            auxiliary_v2: pipeline(&view_layout, "fs_auxiliary_v2", STATE_FORMAT, chroma),
            convert: pipeline(&state_layout, "fs_convert", target, wgpu::ColorWrites::ALL),
            view_layout,
            state_layout,
            uniforms: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("avc444"),
                size: UNIFORM_BYTES as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
        }
    }

    /// Records the views' pass into `state` and the conversion's pass into
    /// the paint's target, and submits them.
    fn encode(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        state: &Avc444State,
        main: Option<&MainDraw<'_>>,
        auxiliary: Option<&AuxiliaryDraw<'_>>,
        paint: Option<Paint<'_>>,
    ) {
        let painted = paint
            .map(|paint| {
                let rects: Vec<SurfaceRect> = main
                    .map(|main| main.rects)
                    .into_iter()
                    .chain(auxiliary.map(|auxiliary| auxiliary.rects))
                    .flatten()
                    .copied()
                    .collect();
                let (width, height) = state.surface;
                let surface = PictureSize {
                    width: u32::from(width),
                    height: u32::from(height),
                };
                let scissors = yuv::drawn_rects(&rects, surface, paint.origin, paint.target.size());
                (paint, scissors)
            })
            .filter(|(_, scissors)| !scissors.is_empty());
        queue.write_buffer(
            &self.uniforms,
            0,
            &uniform_bytes(
                main.and_then(|main| main.planes.as_ref()),
                auxiliary.and_then(|auxiliary| auxiliary.planes.as_ref()),
                painted
                    .as_ref()
                    .map_or(OutputPoint { x: 0, y: 0 }, |(paint, _)| paint.origin),
            ),
        );
        // Each view with something to write, with its planes.
        let main = main
            .filter(|main| !(main.full.is_empty() && main.chroma_only.is_empty()))
            .and_then(|main| Some((main, main.planes.as_ref()?)));
        let auxiliary = auxiliary
            .filter(|auxiliary| !auxiliary.areas.is_empty())
            .and_then(|auxiliary| Some((auxiliary, auxiliary.planes.as_ref()?)));
        let mut encoder = device.create_command_encoder(&Default::default());
        if main.is_some() || auxiliary.is_some() {
            let mut pass = begin_pass(&mut encoder, "avc444-views", &state.view);
            if let Some((main, planes)) = main {
                pass.set_bind_group(0, &self.view_group(device, planes), &[]);
                pass.set_pipeline(&self.main_full);
                draw_each(&mut pass, &main.full);
                pass.set_pipeline(&self.main_chroma);
                draw_each(&mut pass, &main.chroma_only);
            }
            if let Some((auxiliary, planes)) = auxiliary {
                pass.set_bind_group(0, &self.view_group(device, planes), &[]);
                pass.set_pipeline(match auxiliary.layout {
                    Avc444Layout::V1 => &self.auxiliary_v1,
                    Avc444Layout::V2 => &self.auxiliary_v2,
                });
                draw_each(&mut pass, &auxiliary.areas);
            }
        }
        if let Some((paint, scissors)) = painted {
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("avc444-state"),
                layout: &self.state_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: self.uniforms.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(&state.view),
                    },
                ],
            });
            let view = paint.target.create_view(&Default::default());
            let mut pass = begin_pass(&mut encoder, "avc444-convert", &view);
            pass.set_pipeline(&self.convert);
            pass.set_bind_group(0, &group, &[]);
            for scissor in scissors {
                set_scissor(&mut pass, scissor);
                pass.draw(0..3, 0..1);
            }
        }
        queue.submit([encoder.finish()]);
    }

    fn view_group(&self, device: &wgpu::Device, planes: &PlaneViews<'_>) -> wgpu::BindGroup {
        let (u, v) = planes.chroma.bindings();
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("avc444-view"),
            layout: &self.view_layout,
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
        })
    }
}

/// A render pass that keeps what `view` holds outside the draws.
fn begin_pass<'e>(
    encoder: &'e mut wgpu::CommandEncoder,
    label: &str,
    view: &wgpu::TextureView,
) -> wgpu::RenderPass<'e> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    })
}

/// One triangle over the attachment per rectangle, cut to it by a scissor.
fn draw_each(pass: &mut wgpu::RenderPass<'_>, rects: &[StateRect]) {
    for rect in rects {
        pass.set_scissor_rect(rect.left, rect.top, rect.width(), rect.height());
        pass.draw(0..3, 0..1);
    }
}

fn set_scissor(pass: &mut wgpu::RenderPass<'_>, rect: OutputRect) {
    pass.set_scissor_rect(rect.left(), rect.top(), rect.width(), rect.height());
}

/// `Params` of `avc444.wgsl`: each view's visible size and chroma layout,
/// AVC444v2's half view width, the target pixel of the state's first pixel.
fn uniform_bytes(
    main: Option<&PlaneViews<'_>>,
    auxiliary: Option<&PlaneViews<'_>>,
    origin: OutputPoint,
) -> [u8; UNIFORM_BYTES] {
    let view = |planes: Option<&PlaneViews<'_>>| {
        planes.map_or([0; 4], |planes| {
            let interleaved = u32::from(matches!(planes.chroma, ChromaViews::Interleaved(_)));
            [
                planes.visible.width,
                planes.visible.height,
                interleaved,
                v2_view_width(planes.visible) / 2,
            ]
        })
    };
    let words = [view(main), view(auxiliary), [origin.x, origin.y, 0, 0]];
    let mut bytes = [0; UNIFORM_BYTES];
    let (chunks, _) = bytes.as_chunks_mut::<4>();
    for (chunk, word) in chunks.iter_mut().zip(words.iter().flatten()) {
        *chunk = word.to_le_bytes();
    }
    bytes
}

/// Upstream's `v2_view_width`: the view width W of MS-RDPEGFX 3.3.8.3.3,
/// the decoded width rounded up to a whole macroblock, which places V after
/// U in AVC444v2's auxiliary rows.
fn v2_view_width(visible: PictureSize) -> u32 {
    visible.width.next_multiple_of(MACROBLOCK)
}

#[cfg(test)]
pub(crate) mod reference;

#[cfg(test)]
mod tests;

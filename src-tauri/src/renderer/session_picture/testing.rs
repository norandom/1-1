//! Helpers for the tests of session pictures and of the render thread: a GPU
//! without a window, texture read-back, pictures, and a writer that keeps
//! the frame store's contracts as the tap will (task 3.7).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::renderer::import::{ImportError, ImportedPlanes, Opened};
use ironrdp_egfx::avc444::Avc444Layout;

use crate::renderer::picture::{
    Avc420Op, Avc444Op, Avc444Start, Avc444View, DecoderSurface, OutputPoint, OutputRect, Picture,
    PictureError, PictureOp, PictureSize, SurfaceHandle, SurfaceId, SurfaceRect,
};
use crate::renderer::region::{OutputRegion, Region};
use crate::renderer::shared_frame::{RectPixels, SharedFrame};
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

/// A device and its queue on a real GPU, without a surface, on the backends
/// the layer renders with (DX12 on Windows, Vulkan or GL on Linux); `None`
/// on a machine without one, where GPU tests skip with a note.
pub(crate) fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    device(&adapter()?)
}

/// [`gpu`] for tests that build the layer's present pipeline, which
/// `Frames::new` does: `None`, with the reason printed, without a GPU and on
/// wgpu's GL backend too.
///
/// The present shader samples one texture with two samplers (nearest and
/// linear), which wgpu's GL backend (24 to 31) cannot express ("A image was used
/// with multiple samplers"), and a Linux container offers only a software GL
/// adapter (llvmpipe). The shader and the pipeline stay as they are; tests
/// that only convert, upload or read back use [`gpu`] and keep running on
/// GL.
pub(crate) fn present_gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let Some(adapter) = adapter() else {
        eprintln!("skipped: no GPU adapter");
        return None;
    };
    let info = adapter.get_info();
    if info.backend == wgpu::Backend::Gl {
        eprintln!(
            "skipped: {} ({:?}) cannot build the layer's present pipeline: wgpu's GL backend \
             cannot sample one texture with two samplers",
            info.name, info.backend
        );
        return None;
    }
    let found = device(&adapter);
    if found.is_none() {
        eprintln!("skipped: no GPU device");
    }
    found
}

/// The first adapter of the layer's backends, named on stderr.
fn adapter() -> Option<wgpu::Adapter> {
    use crate::renderer::display_path::{instance_descriptor, layer_backends};
    let instance = wgpu::Instance::new(instance_descriptor(layer_backends()));
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).ok()?;
    let info = adapter.get_info();
    eprintln!("GPU: {} ({:?})", info.name, info.backend);
    Some(adapter)
}

/// A device on `adapter` with the features the layer's device asks for
/// (`import::features`).
fn device(adapter: &wgpu::Adapter) -> Option<(wgpu::Device, wgpu::Queue)> {
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: crate::renderer::import::features(adapter),
        ..Default::default()
    }))
    .ok()
}

/// Windows: a device made as the layer makes its own, on the DX12 adapter
/// whose LUID is `luid`, such as the adapter a hardware decoder was made on
/// (task 8.3: a decoder's picture opens only on its own adapter). Chosen by
/// LUID, never the default adapter, which a parallel run can make the
/// software one (tasks.md, "GPU tests under a parallel run"). While other
/// tests make their devices, wgpu was seen to list the software adapter
/// alone, the AMD one missing: the adapters are listed and the device asked
/// for up to [`GPU_ON_ATTEMPTS`] times, 200 ms apart.
///
/// # Panics
///
/// When wgpu lists no DX12 adapter of that LUID, or makes no device on it.
#[cfg(windows)]
pub(crate) fn gpu_on(
    luid: crate::renderer::display_path::AdapterLuid,
) -> (wgpu::Device, wgpu::Queue) {
    gpu_with(luid, crate::renderer::import::features)
}

/// [`gpu_on`] with the features `features` gives for the adapter.
#[cfg(windows)]
pub(crate) fn gpu_with(
    luid: crate::renderer::display_path::AdapterLuid,
    features: fn(&wgpu::Adapter) -> wgpu::Features,
) -> (wgpu::Device, wgpu::Queue) {
    use crate::renderer::display_path::instance_descriptor;
    use crate::renderer::import::dx12::adapter_luid;

    let mut refusals = Vec::new();
    for _ in 0..GPU_ON_ATTEMPTS {
        let instance = wgpu::Instance::new(instance_descriptor(wgpu::Backends::DX12));
        let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::DX12));
        let listed: Vec<String> = adapters
            .iter()
            .map(|adapter| format!("{} ({:?})", adapter.get_info().name, adapter_luid(adapter)))
            .collect();
        match adapters
            .into_iter()
            .find(|adapter| adapter_luid(adapter) == Some(luid))
        {
            Some(adapter) => {
                let info = adapter.get_info();
                match pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    required_features: features(&adapter),
                    ..Default::default()
                })) {
                    Ok(made) => {
                        eprintln!("GPU: {} ({:?}), chosen by LUID", info.name, info.backend);
                        return made;
                    }
                    Err(error) => refusals.push(format!("{}: {error}", info.name)),
                }
            }
            None => refusals.push(format!("not listed, wgpu lists {listed:?}")),
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    panic!("no device on the DX12 adapter with LUID {luid:?}: {refusals:?}")
}

/// Runs `scenario` on a thread of its own and waits for it at most `limit`.
/// A scenario that does not end in time (a GPU wait that never ends, say)
/// ends the test process at once, as a failure: a hang would stop the test
/// run, and an ordinary exit could wait for the hung GPU work.
///
/// # Panics
///
/// As `scenario` panics.
#[cfg(windows)]
pub(crate) fn within(limit: std::time::Duration, scenario: impl FnOnce() + Send + 'static) {
    use std::sync::mpsc::{RecvTimeoutError, channel};

    let (done, ended) = channel();
    let thread = std::thread::spawn(move || {
        scenario();
        let _ = done.send(());
    });
    match ended.recv_timeout(limit) {
        Ok(()) => thread.join().expect("the scenario ended"),
        Err(RecvTimeoutError::Disconnected) => {
            if let Err(panic) = thread.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(RecvTimeoutError::Timeout) => {
            eprintln!("FAILED: the scenario did not end within {limit:?}: it hangs");
            std::process::abort();
        }
    }
}

/// How often [`gpu_on`] lists the adapters and asks for the device.
#[cfg(windows)]
const GPU_ON_ATTEMPTS: usize = 10;

/// An RGBA8 texture read back as tight rows. The texture must allow
/// `COPY_SRC`.
pub(crate) fn read_back(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
) -> Vec<u8> {
    let (width, height) = (texture.width(), texture.height());
    let row = width * 4;
    let pitch =
        row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("read-back"),
        size: u64::from(pitch) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: Some(height),
            },
        },
        texture.size(),
    );
    queue.submit([encoder.finish()]);
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(std::time::Duration::from_secs(60)),
        })
        .expect("the GPU finishes the copy");
    let mapped = buffer
        .slice(..)
        .get_mapped_range()
        .expect("the read-back is mapped");
    mapped
        .chunks(pitch as usize)
        .flat_map(|line| &line[..row as usize])
        .copied()
        .collect()
}

/// An I420 picture of tight planes whose values depend on the pixel and
/// `seed`, so two pictures differ everywhere that matters.
pub(crate) fn i420(width: u32, height: u32, seed: u32) -> YuvFrame {
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let plane = |plane_width: u32, plane_height: u32, value: &dyn Fn(u32, u32) -> u8| {
        (0..plane_height)
            .flat_map(|y| (0..plane_width).map(move |x| (x, y)))
            .map(|(x, y)| value(x, y))
            .collect()
    };
    YuvFrame {
        width,
        height,
        y: plane(width, height, &|x, y| {
            ((x * 7 + y * 31 + seed * 5) % 256) as u8
        }),
        y_stride: width,
        chroma: Chroma::Planar {
            u: plane(chroma_width, chroma_height, &|x, y| {
                ((x * 13 + y * 3 + seed * 11) % 256) as u8
            }),
            v: plane(chroma_width, chroma_height, &|x, y| {
                (255 - (x * 29 + y * 17 + seed * 7) % 256) as u8
            }),
        },
        chroma_stride: chroma_width,
        matrix: YuvMatrix::Bt709FullRdpegfx,
    }
}

/// The same picture as NV12: U and V interleaved.
pub(crate) fn nv12(planar: &YuvFrame) -> YuvFrame {
    let Chroma::Planar { u, v } = &planar.chroma else {
        panic!("an I420 picture");
    };
    YuvFrame {
        chroma: Chroma::Interleaved(u.iter().zip(v).flat_map(|(u, v)| [*u, *v]).collect()),
        chroma_stride: planar.chroma_stride * 2,
        ..planar.clone()
    }
}

pub(crate) fn surface_rect(left: u16, top: u16, right: u16, bottom: u16) -> SurfaceRect {
    SurfaceRect::new(left, top, right, bottom).expect("a valid rectangle")
}

pub(crate) fn output_rect(left: u32, top: u32, right: u32, bottom: u32) -> OutputRect {
    OutputRect::new(left, top, right, bottom).expect("a valid rectangle")
}

/// An AVC420 operation drawing `frame` with its top-left pixel at `origin`.
pub(crate) fn op(frame: YuvFrame, origin: (u32, u32), rects: &[SurfaceRect]) -> PictureOp {
    PictureOp::Avc420(Avc420Op {
        picture: Arc::new(Picture::Planes(frame)),
        surface_origin: OutputPoint {
            x: origin.0,
            y: origin.1,
        },
        rects: rects.to_vec(),
    })
}

/// The AVC420 operation `op` is; panics for another.
pub(crate) fn avc420(op: &PictureOp) -> &Avc420Op {
    match op {
        PictureOp::Avc420(op) => op,
        other => panic!("an AVC420 operation expected: {other:?}"),
    }
}

/// What a [`FakeSurface`]'s download does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Download {
    /// Gives the surface's planes.
    Works,
    /// Fails, as a decoder whose device was lost.
    Fails,
    /// Gives these planes instead, of another size or matrix than the
    /// surface announced: a download that breaks its contract.
    Gives(YuvFrame),
}

/// A decoder's surface without a decoder (task 7.1). It has no handle unless
/// given one, so every import fails; its download gives its planes, or
/// fails. It counts its downloads.
#[derive(Debug)]
pub(crate) struct FakeSurface {
    frame: YuvFrame,
    handle: Option<SurfaceHandle>,
    download: Download,
    downloads: Arc<AtomicUsize>,
}

impl FakeSurface {
    /// A surface whose download gives `frame`.
    pub(crate) fn new(frame: YuvFrame) -> Self {
        Self {
            frame,
            handle: None,
            download: Download::Works,
            downloads: Arc::default(),
        }
    }

    pub(crate) fn with_download(self, download: Download) -> Self {
        Self { download, ..self }
    }

    /// Only Windows and Linux tests can make a handle without a decoder.
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn with_handle(self, handle: SurfaceHandle) -> Self {
        Self {
            handle: Some(handle),
            ..self
        }
    }

    /// The count of its downloads, which outlives the surface.
    pub(crate) fn downloads(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.downloads)
    }
}

impl DecoderSurface for FakeSurface {
    fn handle(&self) -> Option<&SurfaceHandle> {
        self.handle.as_ref()
    }

    fn visible_size(&self) -> PictureSize {
        self.frame.visible()
    }

    fn matrix(&self) -> YuvMatrix {
        self.frame.matrix
    }

    fn download(&self) -> Result<YuvFrame, PictureError> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        match &self.download {
            Download::Works => Ok(self.frame.clone()),
            Download::Fails => Err(PictureError::Download("failure forced by a test".into())),
            Download::Gives(other) => Ok(other.clone()),
        }
    }
}

/// An AVC444 view of `picture` with region rectangles `rects` (task 4.2).
pub(crate) fn avc444_view(picture: Picture, rects: &[SurfaceRect]) -> Avc444View {
    Avc444View {
        picture: Arc::new(picture),
        rects: rects.to_vec(),
    }
}

/// An AVC444 update of surface `surface_id`, of `surface` size, sitting at
/// `origin` of the output, whose 4:4:4 picture starts as `start` (task 4.2).
pub(crate) fn avc444_op(
    surface_id: u16,
    surface: (u16, u16),
    origin: (u32, u32),
    start: Avc444Start,
    main: Option<Avc444View>,
    auxiliary: Option<(Avc444Layout, Avc444View)>,
) -> PictureOp {
    PictureOp::Avc444(Avc444Op {
        surface_id: SurfaceId(surface_id),
        surface,
        surface_origin: OutputPoint {
            x: origin.0,
            y: origin.1,
        },
        start,
        main,
        auxiliary,
    })
}

/// An AVC420 operation drawing `surface` with its top-left pixel at
/// `origin`.
pub(crate) fn surface_op(
    surface: FakeSurface,
    origin: (u32, u32),
    rects: &[SurfaceRect],
) -> PictureOp {
    PictureOp::Avc420(Avc420Op {
        picture: Arc::new(Picture::Surface(Box::new(surface))),
        surface_origin: OutputPoint {
            x: origin.0,
            y: origin.1,
        },
        rects: rects.to_vec(),
    })
}

/// A stand-in for a platform's import where none works: the surface's
/// download, which must be NV12, uploaded into an `R8Unorm` and an
/// `Rg8Unorm` texture of the even size above its visible size, as a
/// decoder's NV12 texture is. The extra column or row stays zero; nothing
/// reads it. Nothing is opened or kept.
pub(crate) fn import_by_upload(
    _opened: &Opened,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    surface: &dyn DecoderSurface,
) -> Result<ImportedPlanes, ImportError> {
    let frame = surface.download().expect("a stand-in surface downloads");
    let Chroma::Interleaved(uv) = &frame.chroma else {
        panic!("a decoder's picture is NV12");
    };
    let even = |side: u32| side + side % 2;
    let size = (even(frame.width), even(frame.height));
    let luma = plane_texture(
        device,
        queue,
        (wgpu::TextureFormat::R8Unorm, size),
        (&frame.y, frame.y_stride),
        (frame.width, frame.height),
    );
    let chroma = plane_texture(
        device,
        queue,
        (wgpu::TextureFormat::Rg8Unorm, (size.0 / 2, size.1 / 2)),
        (uv, frame.chroma_stride),
        frame.chroma_size(),
    );
    ImportedPlanes::new(
        luma.create_view(&Default::default()),
        chroma.create_view(&Default::default()),
        frame.visible(),
    )
}

/// A plane texture of `format` and `size` with `written` texels at its
/// corner from `data`, whose rows are `stride` bytes apart.
fn plane_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    (format, size): (wgpu::TextureFormat, (u32, u32)),
    (data, stride): (&[u8], u32),
    written: (u32, u32),
) -> wgpu::Texture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("stand-in-import"),
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    queue.write_texture(
        texture.as_image_copy(),
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: Some(written.1),
        },
        wgpu::Extent3d {
            width: written.0,
            height: written.1,
            depth_or_array_layers: 1,
        },
    );
    texture
}

/// The RGBA a writer puts at output pixel (`x`, `y`) for `seed`; alpha is
/// 255, so it never equals a texture's first zeros.
pub(crate) fn pattern_pixel(x: u32, y: u32, seed: u32) -> [u8; 4] {
    [
        ((x * 5 + seed * 17) % 256) as u8,
        ((y * 11 + seed * 3) % 256) as u8,
        (((x + y) * 7 + seed) % 256) as u8,
        255,
    ]
}

fn pattern(rect: OutputRect, seed: u32) -> Vec<u8> {
    (rect.top()..rect.bottom())
        .flat_map(|y| (rect.left()..rect.right()).map(move |x| (x, y)))
        .flat_map(|(x, y)| pattern_pixel(x, y, seed))
        .collect()
}

/// Where an operation's surface sits and the rectangles it paints: an
/// AVC420 picture's own, an AVC444 update's views' rectangles clipped to the
/// surface (as upstream paints them), none for the end of 4:4:4 pictures.
pub(crate) fn painted(op: &PictureOp) -> (OutputPoint, Vec<SurfaceRect>) {
    match op {
        PictureOp::Avc420(op) => (op.surface_origin, op.rects.clone()),
        PictureOp::Avc444(op) => {
            let (width, height) = op.surface;
            let rects = op
                .main
                .iter()
                .chain(op.auxiliary.iter().map(|(_, view)| view))
                .flat_map(|view| view.rects.iter())
                .filter_map(|rect| {
                    SurfaceRect::new(
                        rect.left(),
                        rect.top(),
                        rect.right().min(width),
                        rect.bottom().min(height),
                    )
                    .filter(|rect| !rect.is_empty())
                })
                .collect();
            (op.surface_origin, rects)
        }
        PictureOp::Avc444Dropped(_) => (OutputPoint { x: 0, y: 0 }, Vec::new()),
    }
}

/// One write of a section, in the order the graphics frame has them.
pub(crate) enum Step {
    /// RGBA written by the CPU at these output pixels, with this seed.
    Rgba(OutputRect, u32),
    /// A picture drawn on the GPU.
    Picture(PictureOp),
}

/// Writes sections into frame stores as the tap will: RGBA takes its pixels
/// back from the held region, pictures add their rectangles, and each
/// section pushes the held region as it leaves it, with its damage and
/// pictures in one locked section. Several stores get the same sections, so
/// one can feed the render thread and another the model.
pub(crate) struct Writer {
    width: u32,
    height: u32,
    /// Output pixels whose newest content is a picture.
    held: Region,
}

impl Writer {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            held: Region::default(),
        }
    }

    pub(crate) fn section(&mut self, stores: &[&SharedFrame], steps: Vec<Step>) {
        self.write(stores, steps, None);
    }

    /// [`Self::section`] for data received at `received`.
    pub(crate) fn section_received(
        &mut self,
        stores: &[&SharedFrame],
        steps: Vec<Step>,
        received: Instant,
    ) {
        self.write(stores, steps, Some(received));
    }

    fn write(&mut self, stores: &[&SharedFrame], steps: Vec<Step>, received: Option<Instant>) {
        let mut ops = Vec::new();
        let mut rgba = Vec::new();
        for step in steps {
            match step {
                Step::Rgba(rect, seed) => {
                    self.held.subtract(as_region_rect(rect));
                    rgba.push((rect, pattern(rect, seed)));
                }
                Step::Picture(op) => {
                    let (origin, rects) = painted(&op);
                    for rect in &rects {
                        let placed = surface_rect(
                            rect.left() + small(origin.x),
                            rect.top() + small(origin.y),
                            rect.right() + small(origin.x),
                            rect.bottom() + small(origin.y),
                        );
                        self.held.add(placed);
                    }
                    ops.push(op);
                }
            }
        }
        let held = self.output_held();
        for store in stores {
            let mut guard = store.begin_write();
            for (rect, data) in &rgba {
                guard.update_rect(
                    small(rect.left()),
                    small(rect.top()),
                    small(rect.width()),
                    small(rect.height()),
                    data,
                    rect.width() as usize * 4,
                );
            }
            guard
                .push_pictures(ops.clone(), held.clone())
                .expect("the tests stay within the queue's bound");
            if let Some(at) = received {
                guard.note_received(at);
            }
            drop(guard);
            store.mark_dirty();
        }
    }

    /// A graphics reset: the whole frame at a new size, with an empty held
    /// region, in one section.
    pub(crate) fn resize(&mut self, stores: &[&SharedFrame], width: u32, height: u32, seed: u32) {
        self.width = width;
        self.height = height;
        self.held = Region::default();
        let data = pattern(output_rect(0, 0, width, height), seed);
        for store in stores {
            let mut guard = store.begin_write();
            assert!(guard.update_full(width, height, &data));
            guard
                .push_pictures(Vec::new(), OutputRegion::default())
                .expect("an empty push always fits");
            drop(guard);
            store.mark_dirty();
        }
    }

    fn output_held(&self) -> OutputRegion {
        OutputRegion::from_surfaces(
            output_rect(0, 0, self.width, self.height),
            [(OutputPoint { x: 0, y: 0 }, &self.held)],
        )
    }
}

/// The output region of `rects`, which may overlap, be empty or reach past
/// any frame: they are not clipped to one here.
pub(crate) fn output_region(rects: &[OutputRect]) -> OutputRegion {
    let mut region = Region::default();
    for &rect in rects {
        region.add(as_region_rect(rect));
    }
    let everything = output_rect(0, 0, u32::from(u16::MAX), u32::from(u16::MAX));
    OutputRegion::from_surfaces(everything, [(OutputPoint { x: 0, y: 0 }, &region)])
}

/// The answer of a read-back of `requested` from a `width` x `height`
/// frame covers every pixel of `requested` within the frame exactly once
/// and nothing else, each with its pixel in `shown` (the whole frame as
/// shown, tight RGBA rows).
pub(crate) fn assert_read_back(
    answer: &[RectPixels],
    requested: &[OutputRect],
    (width, height): (u32, u32),
    shown: &[u8],
    step: &str,
) {
    let index = |x: u32, y: u32| y as usize * width as usize + x as usize;
    let mut wanted = vec![false; width as usize * height as usize];
    for rect in requested {
        for y in rect.top()..rect.bottom().min(height) {
            for x in rect.left()..rect.right().min(width) {
                wanted[index(x, y)] = true;
            }
        }
    }
    let mut covered = vec![false; wanted.len()];
    for part in answer {
        let rect = part.rect;
        assert!(
            !rect.is_empty() && rect.right() <= width && rect.bottom() <= height,
            "{step}: {rect:?} within the {width}x{height} frame"
        );
        assert_eq!(
            part.rgba.len(),
            rect.width() as usize * rect.height() as usize * 4,
            "{step}: tight rows of {rect:?}"
        );
        for y in rect.top()..rect.bottom() {
            for x in rect.left()..rect.right() {
                let at = index(x, y);
                assert!(wanted[at], "{step}: ({x}, {y}) was not asked for");
                assert!(!covered[at], "{step}: ({x}, {y}) answered twice");
                covered[at] = true;
                let from = ((y - rect.top()) * rect.width() + (x - rect.left())) as usize * 4;
                assert_eq!(
                    &part.rgba[from..from + 4],
                    &shown[at * 4..at * 4 + 4],
                    "{step}: pixel ({x}, {y})"
                );
            }
        }
    }
    if let Some(at) = wanted.iter().zip(&covered).position(|(w, c)| w != c) {
        panic!(
            "{step}: ({}, {}) asked for but not answered",
            at as u32 % width,
            at as u32 / width
        );
    }
}

/// Whether every part of `answer` shows the pixels of `image`, a
/// `width`-wide frame of tight RGBA rows.
fn shows(answer: &[RectPixels], width: u32, image: &[u8]) -> bool {
    answer.iter().all(|part| {
        let rect = part.rect;
        let row = rect.width() as usize * 4;
        (rect.top()..rect.bottom()).all(|y| {
            let from = (y * width + rect.left()) as usize * 4;
            let at = (y - rect.top()) as usize * row;
            image.get(from..from + row) == part.rgba.get(at..at + row)
        })
    })
}

/// The frame of [`stress`]'s store.
pub(crate) const STRESS_SIZE: (u32, u32) = (24, 16);

/// Section `k` (from 1) of [`stress`], in one write section: the whole frame
/// as an AVC420 picture for odd `k`, as RGBA for even `k`. A push the full
/// queue refuses is tried again.
fn write_whole_section(store: &SharedFrame, (width, height): (u32, u32), k: u32) {
    let whole = output_rect(0, 0, width, height);
    let picture =
        (k % 2 == 1).then(|| op(i420(width, height, k), (0, 0), &[as_region_rect(whole)]));
    let held = match &picture {
        Some(_) => {
            let mut all = Region::default();
            all.add(as_region_rect(whole));
            OutputRegion::from_surfaces(whole, [(OutputPoint { x: 0, y: 0 }, &all)])
        }
        None => OutputRegion::default(),
    };
    let rgba = pattern(whole, k);
    loop {
        let mut guard = store.begin_write();
        if picture.is_none() {
            guard.update_rect(0, 0, small(width), small(height), &rgba, width as usize * 4);
        }
        let pushed = guard.push_pictures(picture.iter().cloned().collect(), held.clone());
        drop(guard);
        if pushed.is_ok() {
            store.mark_dirty();
            return;
        }
        std::thread::yield_now();
    }
}

/// A writer thread pushes `sections` sections into `store` (section 1 is
/// written before the threads start) while a reader thread reads two
/// rectangles back `reads` times; `serve` runs on the calling thread until
/// the function it is given says both threads are done. The store is
/// [`STRESS_SIZE`] and has its read-backs served (or `serve` serves them).
///
/// Asserted: no read-back fails, nothing deadlocks (each read waits at most
/// three seconds, and the first failure ends the reads),
/// and each answer is exactly the image after `g` sections, the same `g` for
/// both rectangles, for a `g` no smaller than the sections done before the
/// call and no larger than the sections begun when it returned: the answer
/// shows every section pushed before the call, at one point of the writer's
/// sections. Returns the number of read-backs made.
pub(crate) fn stress(
    store: &Arc<SharedFrame>,
    sections: u32,
    reads: u32,
    serve: impl FnOnce(&dyn Fn() -> bool),
) -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;
    use std::time::Duration;

    let size = STRESS_SIZE;
    let images = {
        let store = SharedFrame::new(size.0, size.1);
        let mut model = super::model::ModelSession::default();
        let mut images = vec![Vec::new()];
        for k in 1..=sections {
            write_whole_section(&store, size, k);
            model.take(&store).expect("an AVC420 picture or RGBA");
            images.push(model.picture().expect("started").rgba().to_vec());
        }
        images
    };
    // Sections whose write began, and sections written and announced.
    let started = Arc::new(AtomicU32::new(1));
    let done = Arc::new(AtomicU32::new(0));
    write_whole_section(store, size, 1);
    done.store(1, Ordering::SeqCst);
    let writer = {
        let (store, started, done) = (Arc::clone(store), Arc::clone(&started), Arc::clone(&done));
        thread::spawn(move || {
            for k in 2..=sections {
                started.store(k, Ordering::SeqCst);
                write_whole_section(&store, size, k);
                done.store(k, Ordering::SeqCst);
            }
        })
    };
    let asked = [output_rect(0, 0, 5, 3), output_rect(10, 4, 24, 16)];
    // A read takes milliseconds; a broken serve path fails the test after
    // one such wait, as the reader stops at its first failure.
    let wait = Duration::from_secs(3);
    let reader = {
        let (store, started, done) = (Arc::clone(store), Arc::clone(&started), Arc::clone(&done));
        thread::spawn(move || {
            let mut answers = Vec::new();
            for _ in 0..reads {
                let before = done.load(Ordering::SeqCst);
                let answer = store.read_back(&output_region(&asked), wait);
                let failed = answer.is_err();
                answers.push((before, answer, started.load(Ordering::SeqCst)));
                if failed {
                    break;
                }
            }
            answers
        })
    };
    serve(&|| writer.is_finished() && reader.is_finished());
    writer.join().expect("the writer does not panic");
    let answers = reader.join().expect("the reader does not panic");
    for (call, (before, answer, after)) in answers.iter().enumerate() {
        let answer = answer
            .as_ref()
            .unwrap_or_else(|error| panic!("read-back {call}: {error}"));
        let Some(shown) = (*before..=*after).find(|&g| shows(answer, size.0, &images[g as usize]))
        else {
            panic!("read-back {call} shows none of sections {before} to {after}");
        };
        assert_read_back(
            answer,
            &asked,
            size,
            &images[shown as usize],
            &format!("read-back {call}"),
        );
    }
    u32::try_from(answers.len()).expect("few")
}

/// Test frames are small: output pixels fit the 16-bit edges of a region.
fn small(value: u32) -> u16 {
    u16::try_from(value).expect("a small test frame")
}

fn as_region_rect(rect: OutputRect) -> SurfaceRect {
    surface_rect(
        small(rect.left()),
        small(rect.top()),
        small(rect.right()),
        small(rect.bottom()),
    )
}

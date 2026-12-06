//! Helpers for the tests of session pictures and of the render thread: a GPU
//! without a window, texture read-back, pictures, and a writer that keeps
//! the frame store's contracts as the tap will (task 3.7).

use std::sync::Arc;
use std::time::Instant;

use crate::renderer::picture::{OutputPoint, OutputRect, Picture, PictureOp, SurfaceRect, View};
use crate::renderer::region::{OutputRegion, Region};
use crate::renderer::shared_frame::SharedFrame;
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

/// A device and its queue on a real GPU, without a surface, on the backends
/// the layer renders with (DX12 on Windows); `None` on a machine without
/// one, where GPU tests skip with a note.
pub(crate) fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: crate::renderer::display_path::layer_backends(),
        ..Default::default()
    });
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    eprintln!(
        "GPU: {} ({:?})",
        adapter.get_info().name,
        adapter.get_info().backend
    );
    pollster::block_on(adapter.request_device(&Default::default(), None)).ok()
}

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
    device.poll(wgpu::Maintain::Wait);
    let mapped = buffer.slice(..).get_mapped_range();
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
    PictureOp {
        picture: Arc::new(Picture::Planes(frame)),
        view: View::Avc420,
        surface_origin: OutputPoint {
            x: origin.0,
            y: origin.1,
        },
        rects: rects.to_vec(),
    }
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
                    for rect in &op.rects {
                        let placed = surface_rect(
                            rect.left() + small(op.surface_origin.x),
                            rect.top() + small(op.surface_origin.y),
                            rect.right() + small(op.surface_origin.x),
                            rect.bottom() + small(op.surface_origin.y),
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

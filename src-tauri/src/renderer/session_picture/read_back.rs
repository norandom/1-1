//! Copying rectangles of a session picture back into main memory (spec
//! rdp-h264-zero-copy, task 3.5): the render thread's half of
//! `SharedFrame::read_back`.

use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::time::Duration;

use super::SessionPicture;
use crate::renderer::picture::OutputRect;
use crate::renderer::shared_frame::RectPixels;

/// Where a copy may start in the buffer: D3D12's placement alignment
/// (wgpu-hal's `buffer_copy_offset` on DX12), a multiple of what the other
/// backends need.
const COPY_OFFSET_ALIGNMENT: u64 = 512;

/// Why [`SessionPicture::read`] gave no pixels.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(in crate::renderer) enum ReadFailure {
    /// The GPU did not give these pixels: a rectangle beyond the picture, a
    /// buffer beyond the device's largest, a copy or map it refused. The
    /// read-back fails; the device goes on.
    #[error("{0}")]
    Refused(String),
    /// Waiting for the GPU panicked ([`contained`]): the device must not be
    /// used again, and the layer ends.
    #[error("{0}")]
    DeviceLost(String),
}

/// Waits until the GPU has done the work submitted so far. The render
/// thread keeps it as a seam (`wait_for_gpu` in production): a test makes it
/// panic as a lost device does.
pub(in crate::renderer) type GpuWait = fn(&wgpu::Device);

/// The longest [`wait_for_gpu`] waits: wgpu 24 waited this long for a
/// submission on every wait; wgpu 31 waits as long as it is told.
const GPU_WAIT: Duration = Duration::from_secs(60);

/// `Device::poll` until every submission is done, or [`GPU_WAIT`] has passed.
pub(in crate::renderer) fn wait_for_gpu(device: &wgpu::Device) {
    // A wait that times out leaves the map's callback uncalled, which
    // `map` answers as an unfinished copy. (wgpu 24 called it after its
    // 60 s although the copy might not be done, and the read-back then
    // returned pixels that were perhaps not written yet.) The other
    // `PollError`s cannot happen here: no submission index is named, and a
    // native backend can wait.
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(GPU_WAIT),
    });
}

/// Runs `poll`, a wait on the GPU (`Device::poll`), and turns a panic of it
/// into [`ReadFailure::DeviceLost`].
///
/// Why a catch: `Device::poll` hands an error of the device (a lost device)
/// to wgpu's fatal error handler, which panics. That holds for wgpu 24.0.x
/// and still for 31.0.1: `poll` returns a `Result` since wgpu 25, but its
/// `PollError` has no variant for a device error (only a timeout, a wrong
/// submission index, a backend that cannot wait), so wgpu still panics on
/// one. A device-lost callback runs but does not stop that panic. Uncaught,
/// it would end the render thread without its failure path, and the window
/// would keep its last picture.
///
/// What follows: the device is taken as lost, also because a panic from
/// elsewhere inside `poll` could leave wgpu's state half updated. Nothing
/// more is asked of it: the read-back is answered, the pass fails with
/// `SessionPictureError::DeviceLost` (`Frames::serve`), `run` returns the
/// error, and the layer's failure path moves every session to the canvas
/// and ends every other read-back. The catch covers the poll and nothing
/// else.
fn contained(poll: impl FnOnce()) -> Result<(), ReadFailure> {
    panic::catch_unwind(AssertUnwindSafe(poll)).map_err(|panic| {
        let message = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("no message");
        ReadFailure::DeviceLost(format!(
            "waiting for the GPU panicked, the device is taken as lost: {message}"
        ))
    })
}

impl SessionPicture {
    /// The pixels of `rects` as the picture holds them now: one
    /// [`RectPixels`] per rectangle, in the order of `rects`, tight RGBA
    /// rows, top row first. Everything drawn into the picture before the
    /// call is in them (one queue, in order).
    ///
    /// All rectangles go into one buffer with one submission and one map:
    /// each on its own, or their bounding box once when that takes fewer
    /// bytes (a narrow rectangle pads each row to 256 bytes). So the buffer
    /// is never larger than the bounding box, at most the frame.
    ///
    /// Blocks the calling (render) thread until the GPU has finished the
    /// copy (`wait`, [`wait_for_gpu`] in production), at most [`GPU_WAIT`]
    /// (60 s); a map that never completes is an error, not a hang.
    ///
    /// # Errors
    ///
    /// [`ReadFailure::Refused`]: a rectangle beyond the picture, a buffer
    /// beyond the device's largest, a copy or map the GPU refused; nothing
    /// is left mapped. [`ReadFailure::DeviceLost`]: `wait` panicked; nothing
    /// more was asked of the device, and the caller must not use it again.
    pub(in crate::renderer) fn read(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        rects: &[OutputRect],
        wait: GpuWait,
    ) -> Result<Vec<RectPixels>, ReadFailure> {
        read_texture(device, queue, &self.texture, rects, wait)
    }
}

/// [`SessionPicture::read`] of any texture of four bytes a texel: a session
/// picture, or an AVC444 surface's 4:4:4 picture (task 4.2,
/// `avc444::Avc444State::read`), whose texels come back as they are.
///
/// # Errors
///
/// As [`SessionPicture::read`].
pub(in crate::renderer) fn read_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    rects: &[OutputRect],
    wait: GpuWait,
) -> Result<Vec<RectPixels>, ReadFailure> {
    let (width, height) = (texture.width(), texture.height());
    if let Some(rect) = rects
        .iter()
        .find(|rect| rect.right() > width || rect.bottom() > height)
    {
        return Err(ReadFailure::Refused(format!(
            "{rect:?} reaches beyond the {width}x{height} picture"
        )));
    }
    let plan = CopyPlan::new(rects);
    if plan.copies.is_empty() {
        return Ok(plan.crop(&[], rects));
    }
    let largest = device.limits().max_buffer_size;
    if plan.size > largest {
        return Err(ReadFailure::Refused(format!(
            "a read-back of {} bytes exceeds the GPU's largest buffer of {largest} bytes",
            plan.size
        )));
    }
    let buffer = copy_to_buffer(device, queue, texture, &plan)?;
    map(device, &buffer, wait)?;
    // The mapped view ends inside the closure, before the unmap.
    let pixels = buffer
        .slice(..)
        .get_mapped_range()
        .map(|mapped| plan.crop(&mapped, rects));
    buffer.unmap();
    pixels.map_err(|error| ReadFailure::Refused(error.to_string()))
}

/// Records and submits the copies of `plan` into a new buffer; the GPU's
/// validation and memory errors are caught, not left to the device's
/// handler.
fn copy_to_buffer(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    plan: &CopyPlan,
) -> Result<wgpu::Buffer, ReadFailure> {
    // Error scopes belong to the thread since wgpu 28; every call below runs
    // on this one.
    let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("read-back"),
        size: plan.size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("read-back"),
    });
    for copy in &plan.copies {
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: copy.area.left(),
                    y: copy.area.top(),
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: copy.offset,
                    bytes_per_row: Some(copy.pitch),
                    rows_per_image: Some(copy.area.height()),
                },
            },
            wgpu::Extent3d {
                width: copy.area.width(),
                height: copy.area.height(),
                depth_or_array_layers: 1,
            },
        );
    }
    queue.submit([encoder.finish()]);
    let validation = pollster::block_on(validation.pop());
    let memory = pollster::block_on(memory.pop());
    match validation.or(memory) {
        Some(error) => Err(ReadFailure::Refused(error.to_string())),
        None => Ok(buffer),
    }
}

/// Maps `buffer` for reading and waits (`wait`) until the GPU has written
/// it. After a [`ReadFailure::DeviceLost`] nothing more is asked of the
/// device.
fn map(device: &wgpu::Device, buffer: &wgpu::Buffer, wait: GpuWait) -> Result<(), ReadFailure> {
    let (sender, mapped) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            // The receiver is gone only after an earlier failure.
            let _ = sender.send(result);
        });
    contained(|| wait(device))?;
    match mapped.try_recv() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(ReadFailure::Refused(error.to_string())),
        Err(_) => Err(ReadFailure::Refused(
            "the GPU did not finish the copy".into(),
        )),
    }
}

/// One copy of a picture area into the buffer: its rows `pitch` bytes
/// apart, the first at `offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AreaCopy {
    area: OutputRect,
    offset: u64,
    pitch: u32,
}

/// How a read-back's rectangles reach one buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CopyPlan {
    copies: Vec<AreaCopy>,
    /// For each requested rectangle, the copy that holds it; `None` for an
    /// empty one.
    sources: Vec<Option<usize>>,
    /// The buffer's size in bytes.
    size: u64,
}

impl CopyPlan {
    /// Each non-empty rectangle on its own, or their bounding box once when
    /// that is smaller.
    fn new(rects: &[OutputRect]) -> Self {
        let mut each = Self {
            copies: Vec::new(),
            sources: Vec::with_capacity(rects.len()),
            size: 0,
        };
        for &rect in rects {
            let source = (!rect.is_empty()).then(|| each.add(rect));
            each.sources.push(source);
        }
        let Some(bounds) = bounding_box(rects) else {
            return each;
        };
        let mut boxed = Self {
            copies: Vec::new(),
            sources: Vec::new(),
            size: 0,
        };
        let whole = boxed.add(bounds);
        if boxed.size >= each.size {
            return each;
        }
        boxed.sources = rects
            .iter()
            .map(|rect| (!rect.is_empty()).then_some(whole))
            .collect();
        boxed
    }

    /// Places a copy of `area` after the others; its index.
    fn add(&mut self, area: OutputRect) -> usize {
        let pitch = (area.width() * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let offset = self.size.next_multiple_of(COPY_OFFSET_ALIGNMENT);
        self.size = offset + u64::from(pitch) * u64::from(area.height());
        self.copies.push(AreaCopy {
            area,
            offset,
            pitch,
        });
        self.copies.len() - 1
    }

    /// The pixels of each of `rects` (those the plan was made for) from
    /// the mapped buffer: of each row, only the rectangle's own bytes.
    fn crop(&self, mapped: &[u8], rects: &[OutputRect]) -> Vec<RectPixels> {
        rects
            .iter()
            .zip(&self.sources)
            .map(|(&rect, source)| {
                let row = rect.width() as usize * 4;
                let mut rgba = Vec::with_capacity(row * rect.height() as usize);
                if let Some(copy) = source.map(|index| self.copies[index]) {
                    for y in rect.top()..rect.bottom() {
                        let start = copy.offset as usize
                            + (y - copy.area.top()) as usize * copy.pitch as usize
                            + (rect.left() - copy.area.left()) as usize * 4;
                        rgba.extend_from_slice(&mapped[start..start + row]);
                    }
                }
                RectPixels { rect, rgba }
            })
            .collect()
    }
}

/// The smallest rectangle around the non-empty ones of `rects`.
fn bounding_box(rects: &[OutputRect]) -> Option<OutputRect> {
    let mut drawn = rects.iter().filter(|rect| !rect.is_empty());
    let first = drawn.next()?;
    let (left, top, right, bottom) = drawn.fold(
        (first.left(), first.top(), first.right(), first.bottom()),
        |(left, top, right, bottom), rect| {
            (
                left.min(rect.left()),
                top.min(rect.top()),
                right.max(rect.right()),
                bottom.max(rect.bottom()),
            )
        },
    );
    OutputRect::new(left, top, right, bottom)
}

#[cfg(test)]
mod tests;

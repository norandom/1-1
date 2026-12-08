//! One GPU picture per H.264 session (spec rdp-h264-zero-copy, task 3.4,
//! design "SessionPicture").
//!
//! From its first H.264 picture on, a session's picture lives in a texture
//! of its own: the pictures are converted into it in arrival order, each
//! clipped to its rectangles, and the session's RGBA damage is uploaded into
//! it only outside the held region, the output pixels whose newest content
//! is a picture (design "Why the result is right"). The texture survives
//! switches of the visible session, because a picture's pixels exist only
//! there.
//!
//! A hardware decoder's surface (task 7.1) is imported and converted in one
//! pass: its plane views live for the conversion's call, which submits.
//! The importer then holds the picture until the GPU has done that submit
//! (task 8.3), since the decoder writes into a surface's memory again once
//! it is dropped; the update that carried it is dropped by the render
//! thread after the pass. When the import fails, the failure is recorded in
//! the session's frame store (`SharedFrame::record_import_failure`) and the
//! surface's download is converted instead; such a surface is let go of
//! with the update. When the download fails too, the picture is not drawn:
//! its area keeps the pixels it had, the store hears of the lost pixels
//! (`SharedFrame::note_lost_pixels`), and the session asks the host to draw
//! the picture again; the layer goes on for every session (requirement
//! 5.2). A surface none of whose rectangles lands in the picture is neither
//! imported nor downloaded.

use std::ops::Range;
use std::sync::Arc;

use super::import::{ImportError, Importer};
use super::picture::{
    DecoderSurface, OutputRect, Picture, PictureError, PictureOp, View, checked_download,
};
use super::region::OutputRegion;
use super::shared_frame::{Damage, Recorded, SharedFrame, Update};
use super::yuv::{self, PlaneError, YuvConverter};

/// The format of every session picture, and so the target format of the
/// converter that draws into it.
pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Why a session picture cannot take an update. The render thread ends the
/// native layer with it (design "Error Handling": a conversion that fails
/// takes the layer's failure path): the picture would otherwise show stale
/// pixels where the held region says a picture is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionPictureError {
    /// The frame cannot be a texture: no pixel, or a side beyond the GPU's
    /// largest texture.
    #[error("a {width}x{height} frame cannot be a GPU picture (sides of 1 to {max} pixels)")]
    Size { width: u32, height: u32, max: u32 },
    /// Damage of a frame of another size, without the whole frame. The
    /// frame store's writer resizes only with a full update, which the next
    /// take carries, so this is a broken contract upstream of the renderer.
    #[error(
        "damage of a {damage_width}x{damage_height} frame reached a {width}x{height} picture without the whole frame"
    )]
    PartialResize {
        width: u32,
        height: u32,
        damage_width: u32,
        damage_height: u32,
    },
    /// A view not drawn on the GPU yet: AVC444 comes with tasks 4.1 and 4.2,
    /// and the tap must not send it before.
    #[error("{0:?} pictures are not drawn on the GPU yet")]
    View(View),
    /// The planes of a picture cannot be converted.
    #[error("an H.264 picture was not converted: {0}")]
    Planes(#[from] PlaneError),
    /// The device failed while a read-back waited for it (task 3.5): it is
    /// not used again, and the layer ends.
    #[error("the GPU device failed during a read-back: {0}")]
    DeviceLost(String),
}

/// How an update's decoder surfaces are drawn, besides the converter (tasks
/// 7.1 and 8.3).
#[derive(Clone, Copy)]
pub(super) struct Imports<'a> {
    /// Opens a surface on the layer's device and holds what it imported
    /// until the GPU has read it: the layer's, whose import is the
    /// platform's or a test's stand-in.
    pub importer: &'a Importer,
    /// The session's frame store, told of every import that fails and of
    /// pixels lost.
    pub store: &'a SharedFrame,
}

/// The complete picture of one H.264 session on the GPU: RGBA at the
/// session's frame size. Its texture can be drawn, rendered into and copied
/// from (the read-back of task 3.5).
pub struct SessionPicture {
    texture: wgpu::Texture,
}

impl SessionPicture {
    /// The picture of a session whose first pictures arrived: `full` is the
    /// session's whole frame, taken ([`SharedFrame::take_full`]) right
    /// before `update` ([`SharedFrame::take_update`]) from the same store.
    ///
    /// The texture is made at the frame's size (the update's, when it
    /// carries a new whole frame), the update's pictures are drawn, then
    /// `full` and the update's damage are uploaded outside the update's held
    /// region, in that order. Drawing the pictures first is what makes the
    /// result right: a picture may cover pixels the CPU wrote again later,
    /// and that newer damage may already have been taken for the shared
    /// texture; `full` has those pixels, and nothing drawn after it touches
    /// them. Outside the held region `full` is current except where a
    /// section wrote after it was taken, and those pixels are in the
    /// update's damage, uploaded last. Inside it, every picture since the
    /// store began is in this first update, drawn in arrival order.
    ///
    /// # Errors
    ///
    /// As [`Self::apply`]; nothing is made then.
    ///
    /// [`SharedFrame::take_full`]: super::shared_frame::SharedFrame::take_full
    /// [`SharedFrame::take_update`]: super::shared_frame::SharedFrame::take_update
    pub(super) fn start(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        converter: &mut YuvConverter,
        imports: Imports<'_>,
        full: &Damage,
        update: &Update,
    ) -> Result<Self, SessionPictureError> {
        check_views(&update.pictures)?;
        let size = match &update.damage {
            Some(damage) if damage.full => frame_size(damage),
            _ => frame_size(full),
        };
        let mut picture = Self {
            texture: create_texture(device, size)?,
        };
        picture.apply_with(device, queue, converter, imports, update, Some(full))?;
        Ok(picture)
    }

    /// Applies the next take of the session's store: the pictures in
    /// arrival order, each clipped to its rectangles, then the damage
    /// outside the held region. Damage that carries the whole frame at a new
    /// size (a resize or a graphics reset) first replaces the texture; the
    /// writer pushes the new held region with it, so nothing of the old
    /// texture is needed.
    ///
    /// # Errors
    ///
    /// An AVC444 view, before anything is drawn; damage of another frame
    /// size without the whole frame, or a frame no texture can hold, before
    /// anything is drawn; planes the converter refuses, after the pictures
    /// before them were drawn. Each ends the native layer, which shows the
    /// session on the canvas instead. A decoder surface neither imported nor
    /// downloaded is no error: its pixels are lost and reported to the store.
    pub(super) fn apply(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        converter: &mut YuvConverter,
        imports: Imports<'_>,
        update: &Update,
    ) -> Result<(), SessionPictureError> {
        self.apply_with(device, queue, converter, imports, update, None)
    }

    /// The texture to present or read back.
    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// The frame size the picture holds.
    pub fn size(&self) -> (u32, u32) {
        (self.texture.width(), self.texture.height())
    }

    /// [`Self::apply`] with the whole frame `base` uploaded before the
    /// update's damage (see [`Self::start`]). A `base` of another size than
    /// the picture was replaced by the update's whole frame and is skipped.
    fn apply_with(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        converter: &mut YuvConverter,
        imports: Imports<'_>,
        update: &Update,
        base: Option<&Damage>,
    ) -> Result<(), SessionPictureError> {
        check_views(&update.pictures)?;
        if let Some(damage) = &update.damage {
            let size = frame_size(damage);
            if size != self.size() {
                if !damage.full {
                    let (width, height) = self.size();
                    return Err(SessionPictureError::PartialResize {
                        width,
                        height,
                        damage_width: size.0,
                        damage_height: size.1,
                    });
                }
                self.texture = create_texture(device, size)?;
            }
        }
        // Each conversion submits before the next one rewrites the
        // converter's uniforms and planes; the uploads below are queue
        // writes, ordered after those submissions.
        for op in &update.pictures {
            draw(device, queue, converter, imports, op, &self.texture)?;
        }
        for damage in base.into_iter().chain(&update.damage) {
            if frame_size(damage) == self.size() {
                self.upload_outside(queue, damage, &update.held);
            }
        }
        Ok(())
    }

    /// Uploads the pixels of `damage` that are not in `held`. Damage of
    /// another frame size, or reaching beyond the picture, is not uploaded:
    /// the frame store never makes such damage for a picture of its size.
    fn upload_outside(&self, queue: &wgpu::Queue, damage: &Damage, held: &OutputRegion) {
        let (width, height) = self.size();
        let area = damage
            .x
            .checked_add(damage.width)
            .zip(damage.y.checked_add(damage.height))
            .and_then(|(right, bottom)| OutputRect::new(damage.x, damage.y, right, bottom))
            .filter(|area| area.right() <= width && area.bottom() <= height);
        let Some(area) = area.filter(|_| frame_size(damage) == (width, height)) else {
            log::warn!("Session picture: damage outside the picture not uploaded");
            return;
        };
        for piece in held.outside(area) {
            for upload in piece_uploads(area, piece) {
                let Some(bytes) = damage.data.get(upload.bytes) else {
                    continue;
                };
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: upload.x,
                            y: upload.y,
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
                        width: upload.width,
                        height: upload.rows,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
    }
}

/// Fails on the first view the GPU does not draw yet.
fn check_views(ops: &[PictureOp]) -> Result<(), SessionPictureError> {
    ops.iter().try_for_each(|op| match op.view {
        View::Avc420 => Ok(()),
        view @ (View::Avc444Main | View::Avc444Auxiliary(_)) => {
            Err(SessionPictureError::View(view))
        }
    })
}

/// Draws `op` into `target` at the op's surface origin, clipped to its
/// rectangles; the conversion is submitted before this returns.
fn draw(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    converter: &mut YuvConverter,
    imports: Imports<'_>,
    op: &PictureOp,
    target: &wgpu::Texture,
) -> Result<(), SessionPictureError> {
    match &*op.picture {
        Picture::Planes(frame) => {
            converter.convert_planes(device, queue, frame, &op.rects, op.surface_origin, target)?
        }
        Picture::Surface(surface) => draw_surface(
            device,
            queue,
            converter,
            imports,
            surface.as_ref(),
            op,
            target,
        ),
    }
    Ok(())
}

/// Draws the decoder surface of `op` from its imported planes, whose views
/// are released when this returns; the importer holds the picture until the
/// GPU has done the conversion's submit (task 8.3). When the import fails,
/// the failure goes to the store and the surface's download is converted
/// instead (design "Error Handling", requirement 3.5); when no planes come
/// of that either, the picture's area is lost pixels for the store, and
/// nothing is drawn. A surface none of whose rectangles lands in `target` is
/// neither imported nor downloaded: an import stages work (a fence wait on
/// Windows) for the conversion's submit, which would then never come.
fn draw_surface(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    converter: &mut YuvConverter,
    imports: Imports<'_>,
    surface: &dyn DecoderSurface,
    op: &PictureOp,
    target: &wgpu::Texture,
) {
    let drawn = yuv::drawn_rects(
        &op.rects,
        surface.visible_size(),
        op.surface_origin,
        target.size(),
    );
    let Some(area) = around(&drawn) else {
        return;
    };
    let error = match imports.importer.import(device, queue, surface) {
        Ok(planes) => {
            let views = planes.views(surface.matrix());
            converter.convert_views(device, queue, &views, &op.rects, op.surface_origin, target);
            imports
                .importer
                .hold_until_read(queue, Arc::clone(&op.picture));
            return;
        }
        Err(error) => error,
    };
    record_import_failure(imports.store, error);
    let converted = checked_download(surface)
        .map_err(Undrawn::Download)
        .and_then(|frame| {
            converter
                .convert_planes(device, queue, &frame, &op.rects, op.surface_origin, target)
                .map_err(Undrawn::Planes)
        });
    if let Err(why) = converted
        && imports.store.note_lost_pixels(area) == Recorded::First
    {
        log::warn!(
            "Session picture: a decoder's picture was neither imported nor downloaded ({why}); \
             its pixels are lost until the host draws them again"
        );
    }
}

/// Why a decoder surface's download was not drawn.
#[derive(Debug, thiserror::Error)]
enum Undrawn {
    #[error("{0}")]
    Download(PictureError),
    #[error("its planes were refused: {0}")]
    Planes(PlaneError),
}

/// The rectangle around `rects`; `None` without any.
fn around(rects: &[OutputRect]) -> Option<OutputRect> {
    rects.iter().copied().reduce(OutputRect::around)
}

/// Records a failed import in the store; logged once per store, the only
/// one formatted.
fn record_import_failure(store: &SharedFrame, error: ImportError) {
    if store.record_import_failure(error) == Recorded::First
        && let Some(error) = store.import_failure()
    {
        log::warn!(
            "Session picture: a decoder's picture was not imported ({error}); \
             this session's decoder pictures are drawn from their downloads"
        );
    }
}

fn frame_size(damage: &Damage) -> (u32, u32) {
    (damage.frame_width, damage.frame_height)
}

/// A session picture's texture of `width` x `height`; its first contents
/// are zero, as wgpu clears a texture before its first use.
fn create_texture(
    device: &wgpu::Device,
    (width, height): (u32, u32),
) -> Result<wgpu::Texture, SessionPictureError> {
    let max = device.limits().max_texture_dimension_2d;
    if width == 0 || height == 0 || width > max || height > max {
        return Err(SessionPictureError::Size { width, height, max });
    }
    Ok(device.create_texture(&wgpu::TextureDescriptor {
        label: Some("session-picture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        // Drawn by the layer, rendered into by the converter, written by
        // damage uploads, copied from by the read-back (task 3.5).
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    }))
}

/// One `write_texture` of damage pixels: the bytes handed to wgpu, the
/// texture rectangle they fill, and the distance between their rows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TexelUpload {
    bytes: Range<usize>,
    x: u32,
    y: u32,
    width: u32,
    rows: u32,
    bytes_per_row: u32,
}

/// How the pixels of `piece` reach wgpu from the tight RGBA rows of `area`
/// (the damage's rectangle, which holds `piece`), so that wgpu cannot read
/// past the damage's data.
///
/// wgpu 24 copies `min(staging pitch, bytes_per_row)` bytes of every row,
/// the last one too, without a bounds check (see `yuv::row_uploads`, which
/// also says why the split stays with wgpu 31, which no longer needs it). A
/// piece narrower than the damage has rows `area.width() * 4` bytes apart,
/// so its last row alone is uploaded with its own width as the pitch, and
/// every upload gets exactly `bytes_per_row * rows` bytes.
fn piece_uploads(area: OutputRect, piece: OutputRect) -> Vec<TexelUpload> {
    if piece.is_empty() {
        return Vec::new();
    }
    let pitch = area.width() * 4;
    let at = |x: u32, y: u32| {
        (y - area.top()) as usize * pitch as usize + (x - area.left()) as usize * 4
    };
    let start = at(piece.left(), piece.top());
    if piece.width() == area.width() {
        return vec![TexelUpload {
            bytes: start..start + pitch as usize * piece.height() as usize,
            x: piece.left(),
            y: piece.top(),
            width: piece.width(),
            rows: piece.height(),
            bytes_per_row: pitch,
        }];
    }
    let last = piece.height() - 1;
    let mut uploads = Vec::with_capacity(2);
    if last > 0 {
        uploads.push(TexelUpload {
            bytes: start..start + pitch as usize * last as usize,
            x: piece.left(),
            y: piece.top(),
            width: piece.width(),
            rows: last,
            bytes_per_row: pitch,
        });
    }
    let last_start = at(piece.left(), piece.top() + last);
    uploads.push(TexelUpload {
        bytes: last_start..last_start + piece.width() as usize * 4,
        x: piece.left(),
        y: piece.top() + last,
        width: piece.width(),
        rows: 1,
        bytes_per_row: piece.width() * 4,
    });
    uploads
}

mod read_back;

pub(super) use read_back::{GpuWait, ReadFailure, wait_for_gpu};

#[cfg(test)]
pub(crate) mod model;

#[cfg(test)]
pub(crate) mod testing;

#[cfg(test)]
mod tests;

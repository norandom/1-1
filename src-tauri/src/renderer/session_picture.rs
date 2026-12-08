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
//!
//! AVC444 (task 4.2): the picture keeps a 4:4:4 picture per AVC444 surface
//! (`avc444::Avc444State`), made, restored from the CPU's and dropped by the
//! tap's operations in their order, and applies each AVC444 update's views
//! to it together before it paints the update's rectangles. A view that is
//! a decoder surface is imported, or drawn from its download; one that
//! gives no planes at all is left out, and the update's area is reported
//! as lost pixels.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use super::avc444::{
    AuxiliaryUpdate, Avc444Converter, Avc444State, Avc444Update, RestoreError, StateSizeError,
    ViewPlanes, ViewUpdate,
};
use super::import::{ImportError, ImportedPlanes, Importer};
use super::picture::{
    Avc420Op, Avc444Op, Avc444Release, Avc444Start, DecoderSurface, OutputRect, Picture,
    PictureError, PictureOp, PictureSize, SurfaceId, SurfaceRect, checked_download,
};
use super::region::OutputRegion;
use super::shared_frame::{Avc444Texels, Damage, Recorded, SharedFrame, Update};
use super::yuv::{self, PlaneError, YuvConverter, YuvFrame};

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
    /// An AVC444 surface's 4:4:4 picture cannot start as the tap's
    /// operation says (task 4.2): it cannot be made at the surface's size,
    /// the CPU's picture does not restore, or the surface has none to keep.
    /// The tap sends AVC444 to the GPU only for surfaces whose picture fits
    /// the session's, so this is a broken contract upstream of the renderer.
    #[error("the 4:4:4 picture of surface {surface} did not start: {why}")]
    Avc444 { surface: u16, why: String },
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

/// The converters of a device, shared by every session (each conversion
/// submits before the next one rewrites a converter's uniforms and
/// planes), each made on the first picture that needs it, so a layer
/// without H.264 never builds a shader and one without AVC444 never builds
/// the 4:4:4 passes.
#[derive(Default)]
pub(super) struct Converters {
    yuv: Option<YuvConverter>,
    avc444: Option<Avc444Converter>,
}

impl Converters {
    /// The converter of 4:2:0 pictures (AVC420).
    pub fn yuv(&mut self, device: &wgpu::Device) -> &mut YuvConverter {
        self.yuv
            .get_or_insert_with(|| YuvConverter::new(device, FORMAT))
    }

    /// The converter of AVC444 updates (task 4.2).
    pub fn avc444(&mut self, device: &wgpu::Device) -> &mut Avc444Converter {
        self.avc444
            .get_or_insert_with(|| Avc444Converter::new(device, FORMAT))
    }
}

/// The complete picture of one H.264 session on the GPU: RGBA at the
/// session's frame size. Its texture can be drawn, rendered into and copied
/// from (the read-back of task 3.5).
pub struct SessionPicture {
    texture: wgpu::Texture,
    /// The 4:4:4 picture of each AVC444 surface (task 4.2), as the tap's
    /// operations left it; independent of the session picture's size.
    states: HashMap<SurfaceId, Avc444State>,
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
        converters: &mut Converters,
        imports: Imports<'_>,
        full: &Damage,
        update: &Update,
    ) -> Result<Self, SessionPictureError> {
        let size = match &update.damage {
            Some(damage) if damage.full => frame_size(damage),
            _ => frame_size(full),
        };
        let mut picture = Self {
            texture: create_texture(device, size)?,
            states: HashMap::new(),
        };
        picture.apply_with(device, queue, converters, imports, update, Some(full))?;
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
    /// Damage of another frame size without the whole frame, or a frame no
    /// texture can hold, before anything is drawn; planes the converter
    /// refuses, or an AVC444 surface's 4:4:4 picture that cannot start as
    /// the operation says, after the operations before them were done. Each
    /// ends the native layer, which shows the session on the canvas instead.
    /// A decoder surface neither imported nor downloaded is no error: its
    /// pixels are lost and reported to the store.
    pub(super) fn apply(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        converters: &mut Converters,
        imports: Imports<'_>,
        update: &Update,
    ) -> Result<(), SessionPictureError> {
        self.apply_with(device, queue, converters, imports, update, None)
    }

    /// The texels of AVC444 surface `surface`'s 4:4:4 picture as it is
    /// now (task 4.2); `None` when the picture has none for it.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub(in crate::renderer) fn read_avc444(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: SurfaceId,
        wait: GpuWait,
    ) -> Result<Option<Avc444Texels>, ReadFailure> {
        self.states
            .get(&surface)
            .map(|state| state.read(device, queue, wait))
            .transpose()
    }

    /// The AVC444 surfaces with a 4:4:4 picture, for tests.
    #[cfg(test)]
    pub(super) fn avc444_surfaces(&self) -> Vec<SurfaceId> {
        let mut surfaces: Vec<SurfaceId> = self.states.keys().copied().collect();
        surfaces.sort_unstable();
        surfaces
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
        converters: &mut Converters,
        imports: Imports<'_>,
        update: &Update,
        base: Option<&Damage>,
    ) -> Result<(), SessionPictureError> {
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
            match op {
                PictureOp::Avc420(op) => {
                    draw(
                        device,
                        queue,
                        converters.yuv(device),
                        imports,
                        op,
                        &self.texture,
                    )?;
                }
                PictureOp::Avc444(op) => {
                    let state = start_avc444(device, queue, converters, &mut self.states, op)?;
                    draw_avc444(
                        device,
                        queue,
                        converters.avc444(device),
                        imports,
                        op,
                        state,
                        &self.texture,
                    )?;
                }
                PictureOp::Avc444Dropped(release) => match release {
                    Avc444Release::Every => self.states.clear(),
                    Avc444Release::Surfaces(surfaces) => {
                        for surface in surfaces {
                            self.states.remove(surface);
                        }
                    }
                },
            }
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

/// The 4:4:4 picture AVC444 update `op` applies to, as its start says
/// (task 4.2): a new one, upstream's frame restored, or the one the
/// surface's earlier operations left. A new or restored picture replaces
/// any the surface had. Each is made and submitted before the update's
/// pictures are imported, so an import's staged wait rides on the update's
/// own submit.
///
/// # Errors
///
/// The picture cannot be made at the surface's size, the frame does not
/// restore, or the surface has none to keep: the tap's contract is broken.
fn start_avc444<'s>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    converters: &mut Converters,
    states: &'s mut HashMap<SurfaceId, Avc444State>,
    op: &Avc444Op,
) -> Result<&'s mut Avc444State, SessionPictureError> {
    let failed = |why: String| SessionPictureError::Avc444 {
        surface: op.surface_id.0,
        why,
    };
    let (width, height) = op.surface;
    let fresh = || {
        Avc444State::new(device, queue, width, height)
            .map_err(|error: StateSizeError| failed(error.to_string()))
    };
    match &op.start {
        Avc444Start::Kept => states
            .get_mut(&op.surface_id)
            .ok_or_else(|| failed("the GPU holds no 4:4:4 picture to keep".to_owned())),
        Avc444Start::New => {
            let state = fresh()?;
            states.insert(op.surface_id, state);
            states
                .get_mut(&op.surface_id)
                .ok_or_else(|| failed("not kept".to_owned()))
        }
        Avc444Start::Restored(frame) => {
            let mut state = fresh()?;
            converters
                .avc444(device)
                .restore(device, queue, &mut state, frame)
                .map_err(|error: RestoreError| failed(error.to_string()))?;
            states.insert(op.surface_id, state);
            states
                .get_mut(&op.surface_id)
                .ok_or_else(|| failed("not kept".to_owned()))
        }
    }
}

/// The planes of one view of an AVC444 update, as the render thread got
/// them.
enum Got<'p> {
    /// Planes in main memory: the software decoder's, or a hardware
    /// decoder's handed over as planes.
    Planes(&'p YuvFrame),
    /// A decoder surface, imported.
    Imported(ImportedPlanes, &'p dyn DecoderSurface),
    /// A decoder surface that was not imported, drawn from its download.
    Downloaded(YuvFrame),
    /// A decoder surface neither imported nor downloaded: the view is left
    /// out of the update.
    Missing(Undrawn),
}

impl<'p> Got<'p> {
    /// `picture`'s planes: imported, or downloaded when the import fails
    /// (the failure goes to the store).
    fn of(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        imports: Imports<'_>,
        picture: &'p Picture,
    ) -> Self {
        let surface = match picture {
            Picture::Planes(frame) => return Self::Planes(frame),
            Picture::Surface(surface) => surface.as_ref(),
        };
        match imports.importer.import(device, queue, surface) {
            Ok(planes) => return Self::Imported(planes, surface),
            Err(error) => record_import_failure(imports.store, error),
        }
        match checked_download(surface) {
            Ok(frame) => Self::Downloaded(frame),
            Err(error) => Self::Missing(Undrawn::Download(error)),
        }
    }

    fn planes(&self) -> Option<ViewPlanes<'_>> {
        match self {
            Self::Planes(frame) => Some(ViewPlanes::Memory(frame)),
            Self::Imported(planes, surface) => {
                Some(ViewPlanes::Gpu(planes.views(surface.matrix())))
            }
            Self::Downloaded(frame) => Some(ViewPlanes::Memory(frame)),
            Self::Missing(_) => None,
        }
    }
}

/// Applies AVC444 update `op` to `state` and paints its rectangles into
/// `target` (task 4.2): both views' planes are got first (imported,
/// downloaded or in memory, in any mix), then one `Avc444Converter::apply`
/// takes both and submits, and the imported pictures are held until the GPU
/// has read them. A view without planes is left out, the other one is still
/// applied and the rectangles painted, and the update's area is reported as
/// lost pixels: the host is asked to draw it again.
///
/// # Errors
///
/// Planes in memory the converter refuses; nothing is drawn then.
fn draw_avc444(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    converter: &mut Avc444Converter,
    imports: Imports<'_>,
    op: &Avc444Op,
    state: &mut Avc444State,
    target: &wgpu::Texture,
) -> Result<(), SessionPictureError> {
    let main = op
        .main
        .as_ref()
        .map(|view| (view, Got::of(device, queue, imports, &view.picture)));
    let auxiliary = op.auxiliary.as_ref().map(|(layout, view)| {
        (
            *layout,
            view,
            Got::of(device, queue, imports, &view.picture),
        )
    });
    let update = Avc444Update {
        main: main.as_ref().and_then(|(view, got)| {
            Some(ViewUpdate {
                planes: got.planes()?,
                rects: &view.rects,
            })
        }),
        auxiliary: auxiliary.as_ref().and_then(|(layout, view, got)| {
            Some(AuxiliaryUpdate {
                layout: *layout,
                view: ViewUpdate {
                    planes: got.planes()?,
                    rects: &view.rects,
                },
            })
        }),
    };
    converter.apply(device, queue, state, update, op.surface_origin, target)?;
    let gots = main
        .iter()
        .map(|(view, got)| (*view, got))
        .chain(auxiliary.iter().map(|(_, view, got)| (*view, got)));
    let mut lost = None;
    for (view, got) in gots {
        match got {
            Got::Imported(..) => imports
                .importer
                .hold_until_read(queue, Arc::clone(&view.picture)),
            Got::Missing(why) => lost = Some(why),
            Got::Planes(_) | Got::Downloaded(_) => {}
        }
    }
    if let Some(why) = lost
        && let Some(area) = avc444_area(op, target)
        && imports.store.note_lost_pixels(area) == Recorded::First
    {
        log::warn!(
            "Session picture: a view of an AVC444 update was neither imported nor downloaded \
             ({why}); its pixels are lost until the host draws them again"
        );
    }
    Ok(())
}

/// The target pixels AVC444 update `op` paints: the rectangle around its
/// views' rectangles, clipped to the surface and to `target`.
fn avc444_area(op: &Avc444Op, target: &wgpu::Texture) -> Option<OutputRect> {
    let rects: Vec<SurfaceRect> = op
        .main
        .iter()
        .chain(op.auxiliary.iter().map(|(_, view)| view))
        .flat_map(|view| view.rects.iter().copied())
        .collect();
    let (width, height) = op.surface;
    let surface = PictureSize {
        width: u32::from(width),
        height: u32::from(height),
    };
    around(&yuv::drawn_rects(
        &rects,
        surface,
        op.surface_origin,
        target.size(),
    ))
}

/// Draws `op` into `target` at the op's surface origin, clipped to its
/// rectangles; the conversion is submitted before this returns.
fn draw(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    converter: &mut YuvConverter,
    imports: Imports<'_>,
    op: &Avc420Op,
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
    op: &Avc420Op,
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

pub(super) use read_back::{GpuWait, ReadFailure, read_texture, wait_for_gpu};

#[cfg(test)]
pub(crate) mod model;

#[cfg(test)]
pub(crate) mod testing;

#[cfg(test)]
mod tests;

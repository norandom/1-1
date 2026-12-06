//! The CPU model of a session picture (spec rdp-h264-zero-copy, task 3.4):
//! the drawing rules of [`super::SessionPicture`] on an RGBA buffer, pixel by
//! pixel, with each picture converted by upstream's own
//! `Yuv420Frame::to_rgba`. It is the reference of the GPU tests and the
//! render side of the tap's differential test (task 3.7), which asks it for
//! the pixels of a region as shown.
//!
//! Upstream converts every AVC420 picture with MS-RDPEGFX's full-range
//! BT.709 and ignores a frame's matrix; the GPU converts with the frame's
//! matrix. They agree for every picture the decoders make, whose matrix is
//! that one.

use std::fmt;

use ironrdp_egfx::decode::Yuv420Frame;

use crate::renderer::picture::{OutputRect, Picture, PictureOp, View};
use crate::renderer::region::OutputRegion;
use crate::renderer::shared_frame::{Damage, SharedFrame, Update};
use crate::renderer::yuv::{Chroma, YuvFrame};

/// Why the model refuses an update; the GPU picture refuses the same ones.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ModelError {
    #[error("{0:?} pictures are not drawn")]
    View(View),
    #[error("damage of another frame size without the whole frame")]
    PartialResize,
    #[error("upstream refuses the planes: {0}")]
    Planes(String),
}

/// A session's picture as shown, on the CPU: tight RGBA rows.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PictureModel {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl fmt::Debug for PictureModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PictureModel")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl PictureModel {
    /// A picture of zeros, as a new texture starts.
    fn blank(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            rgba: vec![0; width as usize * height as usize * 4],
        }
    }

    /// The picture of a session's first take: `full` taken right before
    /// `update` from the same store. Sized as the update's whole frame, or
    /// else as `full`; then the pictures, `full` outside the held region,
    /// and the update's damage outside it.
    pub(in crate::renderer) fn start(full: &Damage, update: &Update) -> Result<Self, ModelError> {
        let mut model = match &update.damage {
            Some(damage) if damage.full => Self::blank(damage.frame_width, damage.frame_height),
            _ => Self::blank(full.frame_width, full.frame_height),
        };
        model.apply_with(update, Some(full))?;
        Ok(model)
    }

    /// The next take: the pictures in arrival order, each clipped to its
    /// rectangles, then the damage outside the held region. A whole frame at
    /// a new size first replaces the picture.
    pub(in crate::renderer) fn apply(&mut self, update: &Update) -> Result<(), ModelError> {
        self.apply_with(update, None)
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The whole picture, tight RGBA rows.
    pub(crate) fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// The pixels of `rect` as shown, tight RGBA rows; `None` when `rect`
    /// reaches beyond the picture.
    pub(crate) fn pixels(&self, rect: OutputRect) -> Option<Vec<u8>> {
        if rect.right() > self.width || rect.bottom() > self.height {
            return None;
        }
        let mut out = Vec::with_capacity(rect.width() as usize * rect.height() as usize * 4);
        for y in rect.top()..rect.bottom() {
            let start = self.at(rect.left(), y);
            out.extend_from_slice(&self.rgba[start..start + rect.width() as usize * 4]);
        }
        Some(out)
    }

    /// The rules, with the whole frame `base` written outside the held
    /// region before the damage. Nothing changes when the update is refused,
    /// except for pictures before a refused picture's planes.
    fn apply_with(&mut self, update: &Update, base: Option<&Damage>) -> Result<(), ModelError> {
        for op in &update.pictures {
            match op.view {
                View::Avc420 => {}
                view @ (View::Avc444Main | View::Avc444Auxiliary(_)) => {
                    return Err(ModelError::View(view));
                }
            }
        }
        if let Some(damage) = &update.damage
            && (damage.frame_width, damage.frame_height) != self.size()
        {
            if !damage.full {
                return Err(ModelError::PartialResize);
            }
            *self = Self::blank(damage.frame_width, damage.frame_height);
        }
        for op in &update.pictures {
            self.paint_picture(op)?;
        }
        let held = self.held_pixels(&update.held);
        for damage in base.into_iter().chain(&update.damage) {
            if (damage.frame_width, damage.frame_height) == self.size() {
                self.paint_damage(damage, &held);
            }
        }
        Ok(())
    }

    /// Every pixel of `op`'s rectangles that lies in the visible picture
    /// and, moved to the surface origin, in the frame.
    fn paint_picture(&mut self, op: &PictureOp) -> Result<(), ModelError> {
        let Picture::Planes(frame) = &*op.picture;
        let rgba = upstream_rgba(frame)?;
        for rect in &op.rects {
            for y in u32::from(rect.top())..u32::from(rect.bottom()) {
                for x in u32::from(rect.left())..u32::from(rect.right()) {
                    let target_x = u64::from(op.surface_origin.x) + u64::from(x);
                    let target_y = u64::from(op.surface_origin.y) + u64::from(y);
                    if x >= frame.width
                        || y >= frame.height
                        || target_x >= u64::from(self.width)
                        || target_y >= u64::from(self.height)
                    {
                        continue;
                    }
                    let from = (y as usize * frame.width as usize + x as usize) * 4;
                    let to = self.at(target_x as u32, target_y as u32);
                    self.rgba[to..to + 4].copy_from_slice(&rgba[from..from + 4]);
                }
            }
        }
        Ok(())
    }

    /// Every pixel of `damage` that is in the frame and not held.
    fn paint_damage(&mut self, damage: &Damage, held: &[bool]) {
        for row in 0..damage.height {
            for column in 0..damage.width {
                let (x, y) = (
                    u64::from(damage.x) + u64::from(column),
                    u64::from(damage.y) + u64::from(row),
                );
                if x >= u64::from(self.width) || y >= u64::from(self.height) {
                    continue;
                }
                let (x, y) = (x as u32, y as u32);
                if held[y as usize * self.width as usize + x as usize] {
                    continue;
                }
                let from = (row as usize * damage.width as usize + column as usize) * 4;
                let Some(pixel) = damage.data.get(from..from + 4) else {
                    continue;
                };
                let to = self.at(x, y);
                self.rgba[to..to + 4].copy_from_slice(pixel);
            }
        }
    }

    /// Whether each pixel of the frame is held, row by row.
    fn held_pixels(&self, held: &OutputRegion) -> Vec<bool> {
        let mut pixels = vec![true; self.width as usize * self.height as usize];
        let Some(frame) = OutputRect::new(0, 0, self.width, self.height) else {
            return pixels;
        };
        for rect in held.outside(frame) {
            for y in rect.top()..rect.bottom() {
                for x in rect.left()..rect.right() {
                    pixels[y as usize * self.width as usize + x as usize] = false;
                }
            }
        }
        pixels
    }

    fn at(&self, x: u32, y: u32) -> usize {
        (y as usize * self.width as usize + x as usize) * 4
    }
}

/// The render thread's handling of one session's store, on the CPU: nothing
/// while the store has no pictures (its damage is left for the shared
/// texture), then a [`PictureModel`] started from the first take and kept
/// up to date by every later one.
#[derive(Debug, Default)]
pub(crate) struct ModelSession {
    picture: Option<PictureModel>,
}

impl ModelSession {
    /// Takes from `store` as one pass of the render thread does.
    pub(crate) fn take(&mut self, store: &SharedFrame) -> Result<(), ModelError> {
        match &mut self.picture {
            Some(picture) => picture.apply(&store.take_update()),
            None if store.has_queued_pictures() => {
                let full = store.take_full();
                let update = store.take_update();
                self.picture = Some(PictureModel::start(&full, &update)?);
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// The session's picture, once a picture arrived.
    pub(crate) fn picture(&self) -> Option<&PictureModel> {
        self.picture.as_ref()
    }
}

/// Upstream's conversion of `frame`'s visible picture, tight RGBA rows. NV12
/// chroma is split into its two planes, which changes no sample.
fn upstream_rgba(frame: &YuvFrame) -> Result<Vec<u8>, ModelError> {
    let refused = |error: &dyn fmt::Display| ModelError::Planes(error.to_string());
    let size = |value: u32| u16::try_from(value).map_err(|error| refused(&error));
    let (width, height) = (size(frame.width)?, size(frame.height)?);
    let (u, v, chroma_stride) = match &frame.chroma {
        Chroma::Planar { u, v } => (u.clone(), v.clone(), frame.chroma_stride as usize),
        Chroma::Interleaved(uv) => {
            let chroma_width = usize::from(width.div_ceil(2));
            let stride = frame.chroma_stride as usize;
            let (mut u, mut v) = (Vec::new(), Vec::new());
            for row in 0..usize::from(height.div_ceil(2)) {
                let line = uv
                    .get(row * stride..row * stride + chroma_width * 2)
                    .ok_or_else(|| ModelError::Planes("NV12 chroma row missing".into()))?;
                for [u_sample, v_sample] in line.as_chunks::<2>().0 {
                    u.push(*u_sample);
                    v.push(*v_sample);
                }
            }
            (u, v, chroma_width)
        }
    };
    let planes = Yuv420Frame::new(
        width,
        height,
        frame.y.clone(),
        frame.y_stride as usize,
        u,
        v,
        chroma_stride,
    )
    .map_err(|error| refused(&error))?;
    Ok(planes.to_rgba().into_data())
}

mod tests;

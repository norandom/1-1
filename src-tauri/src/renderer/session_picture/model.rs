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
//!
//! A decoder's surface (task 7.1) is drawn from its download, as the render
//! thread draws it when the import fails, and the failure is recorded in the
//! store as the render thread records it; a surface whose download fails is
//! lost pixels, reported to the store, and a surface that reaches no pixel
//! of the frame is left alone, as on the render thread. The model has no
//! device, so it opens nothing: an imported surface is drawn as its download
//! converts, which is what its import converts to (the done-when of tasks
//! 8.3, 9.3 and 10.2). As the platform ([`ModelImports::AsThePlatform`]) it
//! answers what the platform's import answers for a decoder's handle: on
//! Windows it imports (task 8.3; a handle that opens nowhere, which only
//! tests make, is for the render thread's tests alone), on macOS and Linux
//! it fails until tasks 9.3 and 10.2, and a surface without a handle fails
//! everywhere. Asked to ([`ModelImports::Working`], task 7.2), every import
//! works.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ironrdp_egfx::decode::Yuv420Frame;

use crate::renderer::import::ImportError;
use crate::renderer::native_layer::Wake;
use crate::renderer::picture::{
    DecoderSurface, OutputRect, Picture, PictureOp, PictureSize, SurfaceHandle, View,
    checked_download,
};
use crate::renderer::region::OutputRegion;
use crate::renderer::shared_frame::{
    Damage, ReadBackAnswer, ReadBackError, RectPixels, SharedFrame, Update,
};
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
    /// `update` from `store`. Sized as the update's whole frame, or else as
    /// `full`; then the pictures, `full` outside the held region, and the
    /// update's damage outside it. Failed imports are reported to `store`.
    pub(in crate::renderer) fn start(
        store: &SharedFrame,
        full: &Damage,
        update: &Update,
    ) -> Result<Self, ModelError> {
        Self::starting(store, full, update, ModelImports::AsThePlatform)
    }

    /// [`Self::start`] on a layer whose imports go as `imports` says.
    fn starting(
        store: &SharedFrame,
        full: &Damage,
        update: &Update,
        imports: ModelImports,
    ) -> Result<Self, ModelError> {
        let mut model = match &update.damage {
            Some(damage) if damage.full => Self::blank(damage.frame_width, damage.frame_height),
            _ => Self::blank(full.frame_width, full.frame_height),
        };
        model.apply_with(store, update, Some(full), imports)?;
        Ok(model)
    }

    /// The next take: the pictures in arrival order, each clipped to its
    /// rectangles, then the damage outside the held region. A whole frame at
    /// a new size first replaces the picture. Failed imports are reported to
    /// `store`, the store `update` was taken from.
    pub(in crate::renderer) fn apply(
        &mut self,
        store: &SharedFrame,
        update: &Update,
    ) -> Result<(), ModelError> {
        self.apply_with(store, update, None, ModelImports::AsThePlatform)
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

    /// A read-back of `rects` as the GPU picture answers it: the pixels of
    /// each, in order; a rectangle beyond the picture fails the whole
    /// answer.
    fn read(&self, rects: &[OutputRect]) -> ReadBackAnswer {
        rects
            .iter()
            .map(|&rect| {
                let rgba = self.pixels(rect).ok_or_else(|| {
                    ReadBackError::Gpu(format!(
                        "{rect:?} reaches beyond the {}x{} picture",
                        self.width, self.height
                    ))
                })?;
                Ok(RectPixels { rect, rgba })
            })
            .collect()
    }

    /// The rules, with the whole frame `base` written outside the held
    /// region before the damage. Nothing changes when the update is refused,
    /// except for pictures before a refused picture's planes.
    fn apply_with(
        &mut self,
        store: &SharedFrame,
        update: &Update,
        base: Option<&Damage>,
        imports: ModelImports,
    ) -> Result<(), ModelError> {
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
            self.paint_picture(store, op, imports)?;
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
    /// and, moved to the surface origin, in the frame. A decoder's surface
    /// that reaches no such pixel is neither imported nor downloaded; any
    /// other is painted from its download, recorded in `store` as not
    /// imported unless `imports` works, or, when the download fails or
    /// breaks its contract, or upstream refuses its planes, not painted: its
    /// area is reported to `store` as lost pixels.
    fn paint_picture(
        &mut self,
        store: &SharedFrame,
        op: &PictureOp,
        imports: ModelImports,
    ) -> Result<(), ModelError> {
        let (frame, rgba) = match &*op.picture {
            Picture::Planes(frame) => (Cow::Borrowed(frame), upstream_rgba(frame)?),
            Picture::Surface(surface) => {
                let Some(area) = self.reached(op, surface.visible_size()) else {
                    return Ok(());
                };
                match imports {
                    ModelImports::AsThePlatform => {
                        if let Some(failure) = import_failure(surface.as_ref()) {
                            store.record_import_failure(failure);
                        }
                    }
                    ModelImports::Working => {}
                }
                let downloaded = checked_download(surface.as_ref()).ok().and_then(|frame| {
                    let rgba = upstream_rgba(&frame).ok()?;
                    Some((frame, rgba))
                });
                let Some((frame, rgba)) = downloaded else {
                    store.note_lost_pixels(area);
                    return Ok(());
                };
                (Cow::Owned(frame), rgba)
            }
        };
        let frame = frame.as_ref();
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

    /// The rectangle around the frame pixels that `op`'s rectangles reach
    /// within a visible picture of `visible` size; `None` when they reach
    /// none.
    fn reached(&self, op: &PictureOp, visible: PictureSize) -> Option<OutputRect> {
        let (origin_x, origin_y) = (
            u64::from(op.surface_origin.x),
            u64::from(op.surface_origin.y),
        );
        op.rects
            .iter()
            .filter_map(|rect| {
                let right = u64::from(rect.right()).min(u64::from(visible.width));
                let bottom = u64::from(rect.bottom()).min(u64::from(visible.height));
                let left = origin_x + u64::from(rect.left());
                let top = origin_y + u64::from(rect.top());
                let right = (origin_x + right).min(u64::from(self.width));
                let bottom = (origin_y + bottom).min(u64::from(self.height));
                if left >= right || top >= bottom {
                    return None;
                }
                OutputRect::new(
                    u32::try_from(left).ok()?,
                    u32::try_from(top).ok()?,
                    u32::try_from(right).ok()?,
                    u32::try_from(bottom).ok()?,
                )
            })
            .reduce(OutputRect::around)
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
/// up to date by every later one. Read-backs are served as the render
/// thread serves them (task 3.5).
#[derive(Debug, Default)]
pub(crate) struct ModelSession {
    picture: Option<PictureModel>,
    read_backs: ReadBacks,
    imports: ModelImports,
}

/// How the model's layer imports a decoder's surface (tasks 7.2 and 8.3).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelImports {
    /// As the platform's import does ([`import_failure`]): a failure is
    /// recorded in the store; the surface is drawn from its download either
    /// way.
    #[default]
    AsThePlatform,
    /// As an import that works: nothing is recorded, and the surface is
    /// drawn as its download converts, which is what an imported surface
    /// converts to (the done-when of tasks 8.3, 9.3 and 10.2).
    Working,
}

/// How the model answers read-backs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ReadBacks {
    /// From the picture, as the render thread does.
    #[default]
    Served,
    /// Every one with [`ReadBackError::Gpu`], as a render thread whose GPU
    /// fails the copy (task 3.8 forces it).
    Failing,
}

impl ModelSession {
    /// A model that shows as usual but fails every read-back with
    /// [`ReadBackError::Gpu`].
    pub(crate) fn failing_read_backs() -> Self {
        Self {
            read_backs: ReadBacks::Failing,
            ..Self::default()
        }
    }

    /// A model whose layer imports decoder surfaces as `imports` says.
    pub(crate) fn importing(imports: ModelImports) -> Self {
        Self {
            imports,
            ..Self::default()
        }
    }

    /// Takes from `store` as one pass of the render thread does: a filed
    /// read-back is taken first, the store's update is applied, and the
    /// read-back is answered from the model (no picture:
    /// [`ReadBackError::NoPicture`]), unless its waiter gave up meanwhile.
    /// A refused update drops the read-back, which answers
    /// [`ReadBackError::NoRenderer`] as the failing layer's would.
    pub(crate) fn take(&mut self, store: &SharedFrame) -> Result<(), ModelError> {
        let read_back = store.take_read_back();
        match &mut self.picture {
            Some(picture) => {
                picture.apply_with(store, &store.take_update(), None, self.imports)?;
            }
            None if store.has_queued_pictures() => {
                let full = store.take_full();
                let update = store.take_update();
                self.picture = Some(PictureModel::starting(store, &full, &update, self.imports)?);
            }
            None => {}
        }
        if let Some(request) = read_back.filter(|request| request.is_awaited()) {
            let answer = match (&self.picture, self.read_backs) {
                (_, ReadBacks::Failing) => {
                    Err(ReadBackError::Gpu("failure forced by a test".into()))
                }
                (Some(picture), ReadBacks::Served) => picture.read(request.rects()),
                (None, ReadBacks::Served) => Err(ReadBackError::NoPicture),
            };
            request.answer(answer);
        }
        Ok(())
    }

    /// The session's picture, once a picture arrived.
    pub(crate) fn picture(&self) -> Option<&PictureModel> {
        self.picture.as_ref()
    }
}

/// The render thread's stand-in for one store, on a thread of its own: a
/// [`ModelSession`] that takes from the store on every ring of its wake (and
/// once a second), so read-backs ([`SharedFrame::read_back`]) are answered
/// as the render thread answers them, without a GPU. It ends when stopped or
/// dropped, as the render thread ends: the store's wake is ended and the
/// store let go of (`SharedFrame::let_go`), so a waiting read-back gets
/// [`ReadBackError::NoRenderer`] and queued pictures are dropped.
pub(crate) struct ModelServer {
    wake: Arc<Wake>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<ModelSession, ModelError>>>,
}

impl ModelServer {
    /// Serves `store` from now on. It uses the store's wake, or gives it
    /// one; a wake shared with other stores ends for them too.
    pub(crate) fn start(store: &Arc<SharedFrame>) -> Self {
        Self::serving(store, ModelSession::default())
    }

    /// [`Self::start`] with `session` as the model, such as one that fails
    /// read-backs ([`ModelSession::failing_read_backs`]).
    pub(crate) fn serving(store: &Arc<SharedFrame>, session: ModelSession) -> Self {
        let wake = store.wake().unwrap_or_else(|| {
            let wake = Arc::new(Wake::default());
            store.set_wake(Arc::clone(&wake));
            wake
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (store, wake, stop) = (Arc::clone(store), Arc::clone(&wake), Arc::clone(&stop));
            thread::spawn(move || {
                let mut session = session;
                let mut seen = 0;
                let served = loop {
                    // Read before the take: once a stop is seen, this take
                    // is the last, and it sees every write made before the
                    // stop, whenever this thread got to run.
                    let stopping = stop.load(Ordering::Acquire);
                    if let Err(error) = session.take(&store) {
                        break Err(error);
                    }
                    if stopping {
                        break Ok(());
                    }
                    seen = wake.wait(seen, Duration::from_secs(1));
                };
                wake.end();
                store.let_go();
                served.map(|()| session)
            })
        };
        Self {
            wake,
            stop,
            thread: Some(thread),
        }
    }

    /// Ends the stand-in as the render thread ends, and gives its model:
    /// what the session shows after the last take. The last take comes
    /// after the call, so the model shows everything written before it: a
    /// render thread takes within its next wake, while this thread may not
    /// have run at all since the last write when the machine is busy (one
    /// core, or every core taken by other tests).
    pub(crate) fn stop(mut self) -> Result<ModelSession, ModelError> {
        self.end().expect("the stand-in does not panic")
    }

    /// Stops the thread and joins it; `Err` when it panicked.
    fn end(&mut self) -> thread::Result<Result<ModelSession, ModelError>> {
        self.stop.store(true, Ordering::Release);
        self.wake.notify();
        let thread = self.thread.take().expect("ended once");
        thread.join()
    }
}

impl Drop for ModelServer {
    fn drop(&mut self) {
        if self.thread.is_none() {
            return;
        }
        let ended = self.end();
        // A test that already fails unwinds through here: a second panic
        // would abort the whole test process.
        if !thread::panicking() {
            // A model error is for `stop` to report; dropped, it is moot.
            let _ = ended.expect("the stand-in does not panic");
        }
    }
}

/// What the render thread reports when the platform's import
/// ([`crate::renderer::import::Opened::import`]) does not take `surface`;
/// `None` where it does. A surface without a handle is not imported
/// anywhere. Windows imports a decoder's shared NV12 texture (task 8.3) on
/// the adapter of the decoder, which the decoder search makes on the
/// layer's; macOS and Linux import nothing until tasks 9.3 and 10.2.
fn import_failure(surface: &dyn DecoderSurface) -> Option<ImportError> {
    let Some(handle) = surface.handle() else {
        return Some(ImportError::NoHandle);
    };
    match handle {
        #[cfg(windows)]
        SurfaceHandle::SharedNv12(_) => None,
        #[cfg(target_os = "macos")]
        SurfaceHandle::IoSurface(_) => Some(ImportError::NotSupported),
        #[cfg(target_os = "linux")]
        SurfaceHandle::DmaBuf(_) => Some(ImportError::NotSupported),
    }
}

/// Upstream's conversion of `frame`'s visible picture, tight RGBA rows. NV12
/// chroma is split into its two planes, which changes no sample.
pub(crate) fn upstream_rgba(frame: &YuvFrame) -> Result<Vec<u8>, ModelError> {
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

mod read_back_tests;

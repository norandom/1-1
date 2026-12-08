use std::collections::VecDeque;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use std::{fmt, mem};

use super::import::ImportError;
use super::picture::{OutputRect, PictureOp};
use super::region::OutputRegion;

mod read_back;

pub(super) use read_back::ReadBackRequest;
#[cfg(test)]
pub(super) use read_back::{Avc444Answer, ReadBackAnswer};
pub use read_back::{Avc444Texels, ReadBackError, RectPixels};

/// At most this many pictures wait for the render thread. A minimized window
/// or a stalled renderer takes nothing, and each picture holds megabytes of
/// planes or a decoder surface. The writer asks
/// ([`SharedFrame::has_room_for`]) before it chooses the GPU for an update.
/// Counted in decoded pictures, not operations: an AVC444 update holds one
/// per view (task 4.2), so 8 updates with both views fill the queue, and a
/// decoder's pool needs no more textures for AVC444 than for AVC420.
pub const MAX_QUEUED_PICTURES: usize = 16;

/// And at most about this many bytes of them, estimated as 4:2:0 planes of
/// each picture's size, and the planes of a 4:4:4 picture handed over from
/// the CPU. An empty queue takes one push of any byte size (within
/// [`MAX_QUEUED_PICTURES`]), so a session with very large pictures can
/// still use the GPU. A decoder surface counts as the planes of its visible
/// size: about that much of the decoder's memory waits with it, and that
/// much main memory when the layer downloads it.
pub const MAX_QUEUED_BYTES: u64 = 64 * 1024 * 1024;

/// Times to the presented picture kept per connection: the latest this
/// many, at most 256 KiB, about four and a half minutes at 60 presents a
/// second. Older ones are dropped and only counted.
pub const PRESENT_SAMPLES: usize = 16_384;

/// The times from received data to the presented picture of one session on
/// the native layer (spec rdp-h264-zero-copy, requirement 9.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresentTimes {
    /// The latest times, oldest first, at most [`PRESENT_SAMPLES`].
    pub samples: Vec<Duration>,
    /// Every present that had a time, including those no longer kept.
    pub total: u64,
}

#[derive(Default)]
struct PresentRing {
    samples: VecDeque<Duration>,
    total: u64,
}

/// A copy of the whole picture (tests and diagnostics).
#[cfg(test)]
pub struct FrameSnapshot {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// A changed region taken for upload: its pixels, tightly packed RGBA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damage {
    pub frame_width: u32,
    pub frame_height: u32,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// The whole frame, at possibly new dimensions: the reader must
    /// (re)create its texture before uploading.
    pub full: bool,
    pub data: Vec<u8>,
}

/// What the render thread takes in one step ([`SharedFrame::take_update`]):
/// all three as of the same moment of the writer's sections.
#[derive(Debug)]
pub(super) struct Update {
    /// The RGBA damage since the last take, as
    /// [`SharedFrame::take_damage_received`] gives it.
    pub damage: Option<Damage>,
    /// When the oldest data of the damage or of the pictures was received.
    pub received: Option<Instant>,
    /// The pictures queued since the last take, in arrival order.
    pub pictures: Vec<PictureOp>,
    /// The output pixels whose newest content is a picture, as the last
    /// section included here left them. Damage is uploaded outside it.
    pub held: OutputRegion,
}

/// A push the picture queue cannot take ([`MAX_QUEUED_PICTURES`],
/// [`MAX_QUEUED_BYTES`]). Nothing changed: the pictures and the held region
/// come back, and the writer converts those pictures on the CPU instead.
///
/// The writer then writes the converted pixels in the same section and
/// pushes an empty list with the held region reduced by the converted area;
/// otherwise the render thread keeps those pixels held and never uploads
/// them.
#[derive(Debug)]
pub struct QueueFull {
    pub ops: Vec<PictureOp>,
    pub held: OutputRegion,
}

impl fmt::Display for QueueFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the session's picture queue cannot take {} more pictures",
            self.ops.len()
        )
    }
}

impl std::error::Error for QueueFull {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Region {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl Region {
    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

struct SharedFrameInner {
    width: u32,
    height: u32,
    /// The authoritative picture. Never swapped out: readers copy from it.
    write_buf: Vec<u8>,
    /// Bounding box of the changes since the last `take_damage`.
    damage: Option<Region>,
    /// The frame was replaced (first frame, resize, reactivation).
    full: bool,
    /// When the data of the oldest damage or picture not yet taken was
    /// received.
    received: Option<Instant>,
    /// Pictures pushed since the last `take_update`, in arrival order.
    pictures: Vec<PictureOp>,
    /// The output pixels whose newest content is a picture, as the writer
    /// last set them; replaced, never merged.
    held: OutputRegion,
    /// The session's read-back request and its answer
    /// ([`SharedFrame::read_back`]).
    read_back: read_back::ReadBackSlot,
    /// Whether a render thread takes the pictures ([`SharedFrame::let_go`]).
    taker: Taker,
}

/// Whether a render thread takes a store's pictures (spec
/// rdp-h264-zero-copy, task 7.1 review).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Taker {
    /// The layer's render thread, or the one that starts once the store is
    /// registered.
    #[default]
    RenderThread,
    /// None, for good: the layer fell back to the canvas, its render thread
    /// ended, or it let go of this store.
    Gone,
}

/// A session's picture on the native path: written by the session actor,
/// read by the native layer's render thread (spec rdp-native-renderer).
///
/// The buffer is authoritative and never swapped; the actor batches rects
/// under one lock (`begin_write`), and the render thread copies only the
/// damaged rectangle (`take_damage`). Every change rings the render thread's
/// `Wake` once the store is registered.
///
/// A session with H.264 pictures on the GPU also queues them, with the held
/// region, in the same locked section as its damage
/// ([`WriteGuard::push_pictures`]); the render thread takes all three in
/// one step (`take_update`, spec rdp-h264-zero-copy, requirement 1.3). The
/// session gets the pixels it shows back through the store
/// ([`Self::read_back`], task 3.5).
pub struct SharedFrame {
    /// Also rung on every change: the native layer's render thread.
    wake: std::sync::OnceLock<Arc<super::native_layer::Wake>>,
    inner: Mutex<SharedFrameInner>,
    dirty: AtomicBool,
    version: AtomicU64,
    /// Written by the render thread after a present, drained by the session
    /// at the end of a connection. A lock of its own: it never waits on a
    /// copy of the picture.
    presents: Mutex<PresentRing>,
    /// Signals a change of the read-back slot (an answer, a freed slot),
    /// with `inner`'s lock: the session waits on it in `read_back`.
    read_back_done: Condvar,
    /// What the render thread tells the session side about decoder surfaces
    /// ([`Self::record_import_failure`], [`Self::note_lost_pixels`]). A
    /// lock of its own, like `presents`.
    reports: Mutex<RenderReports>,
}

/// What the render thread tells the session side about decoder surfaces
/// (spec rdp-h264-zero-copy, task 7.1).
#[derive(Debug, Default)]
struct RenderReports {
    /// The session's first failed import, kept for the store's life: the
    /// store outlives the connection, and every later connection's tap asks.
    import_failure: Option<ImportError>,
    /// Pixels lost since the session side last took them.
    lost: Option<LostPixels>,
    /// Whether pixels were ever lost, for logging that once.
    lost_before: Seen,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Seen {
    #[default]
    Never,
    Before,
}

/// Whether a report of the render thread was the store's first of its kind:
/// the render thread logs only that one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    First,
    Again,
}

/// Output pixels the render thread could not draw (task 7.1): pictures whose
/// decoder surface was neither imported nor downloaded. Their area keeps the
/// pixels the session's picture had; the session asks the host to draw the
/// picture again (task 3.8). Bounded whatever the number of pictures: one
/// rectangle around them all, and their count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LostPixels {
    /// The rectangle around every lost area, in output coordinates.
    pub around: OutputRect,
    /// How many pictures were lost.
    pub pictures: u64,
}

/// Guard for batched writes. Holds the mutex for the duration of multiple update_rect calls.
/// Drops automatically, releasing the lock.
pub struct WriteGuard<'a> {
    inner: std::sync::MutexGuard<'a, SharedFrameInner>,
}

#[allow(dead_code)]
impl WriteGuard<'_> {
    /// Write a dirty rectangle into the frame buffer.
    /// `rgba_data` starts at the rect's first pixel; rows are `stride` bytes apart.
    pub fn update_rect(&mut self, x: u16, y: u16, w: u16, h: u16, rgba_data: &[u8], stride: usize) {
        let fw = self.inner.width as usize;
        let fh = self.inner.height as usize;
        let region = Region {
            x0: u32::from(x).min(self.inner.width),
            y0: u32::from(y).min(self.inner.height),
            x1: (u32::from(x) + u32::from(w)).min(self.inner.width),
            y1: (u32::from(y) + u32::from(h)).min(self.inner.height),
        };
        if region.x0 < region.x1 && region.y0 < region.y1 {
            self.inner.damage = Some(self.inner.damage.map_or(region, |d| d.union(region)));
        }
        let row_bytes = w as usize * 4;

        for row in 0..h as usize {
            let dy = y as usize + row;
            if dy >= fh {
                break;
            }
            let src_offset = row * stride;
            let dst_offset = (dy * fw + x as usize) * 4;
            if src_offset + row_bytes <= rgba_data.len()
                && dst_offset + row_bytes <= self.inner.write_buf.len()
            {
                self.inner.write_buf[dst_offset..dst_offset + row_bytes]
                    .copy_from_slice(&rgba_data[src_offset..src_offset + row_bytes]);
            }
        }
    }

    /// Resize (when the dimensions changed) and overwrite the whole frame
    /// buffer in one locked step (task 9.2).
    ///
    /// A graphics-output reset resizes the session's decoded image upstream
    /// (`DecodedImage::reset_preserving_pointer`); the session loop calls
    /// this so the SharedFrame the GPU renderer reads is reallocated and
    /// fully repainted at the new size before any dirty-rect writes land.
    ///
    /// Returns `false` and leaves the frame untouched when `data` is shorter
    /// than `width * height * 4` (same silent-ignore contract as
    /// [`SharedFrame::update_full`]).
    pub fn update_full(&mut self, width: u32, height: u32, data: &[u8]) -> bool {
        let expected = (width as usize) * (height as usize) * 4;
        if data.len() < expected {
            return false;
        }
        if self.inner.width != width || self.inner.height != height {
            self.inner.width = width;
            self.inner.height = height;
            self.inner.write_buf.resize(expected, 0);
        }
        self.inner.write_buf[..expected].copy_from_slice(&data[..expected]);
        self.inner.full = true;
        self.inner.damage = Some(Region {
            x0: 0,
            y0: 0,
            x1: width,
            y1: height,
        });
        true
    }

    /// The data of the damage and pictures written so far under this guard
    /// was received at `at`. The oldest time of what is not yet taken is
    /// kept; without pending damage or pictures there is nothing to time and
    /// `at` is dropped.
    pub fn note_received(&mut self, at: Instant) {
        if self.inner.damage.is_some() || !self.inner.pictures.is_empty() {
            self.inner.received = Some(self.inner.received.map_or(at, |kept| kept.min(at)));
        }
    }

    /// Queues `ops` behind the pictures not yet taken and replaces the held
    /// region with `held`: the output pixels whose newest content is a
    /// picture once this section's writes are done. The render thread takes
    /// them together with this section's damage
    /// ([`SharedFrame::take_update`]).
    ///
    /// All or nothing: when the queue cannot take `ops`, nothing changes and
    /// both come back in [`QueueFull`], so the store never holds pixels for
    /// a picture it did not queue. An empty `ops` always fits and replaces
    /// the held region alone. Like damage, the pictures are announced by the
    /// section's one [`SharedFrame::mark_dirty`] after the guard is dropped.
    ///
    /// Contracts the writer keeps, which nothing here enforces:
    /// - After a refused push it converts those pictures on the CPU and, in
    ///   the same section, pushes an empty list with the held region reduced
    ///   by the converted area.
    /// - A section with pictures but no damage still calls `mark_dirty`, or
    ///   the render thread does not wake for it.
    /// - On a resize or graphics reset it pushes the new held region in the
    ///   same section as the full update ([`Self::update_full`]), so the
    ///   render thread never sees the new frame with the old region.
    ///
    /// Once the render side let go of the store ([`SharedFrame::let_go`]),
    /// `ops` are dropped at once (a decoder surface goes back to its
    /// decoder) and only the held region is kept: nothing would ever take
    /// them. Their pixels are lost like those of pictures dropped at the let
    /// go, and asked for the same way. Not refused: the writer asked
    /// [`SharedFrame::has_room_for`] before the let go, and a refusal is a
    /// broken contract to it.
    pub fn push_pictures(
        &mut self,
        ops: Vec<PictureOp>,
        held: OutputRegion,
    ) -> Result<(), QueueFull> {
        if self.inner.taker == Taker::Gone {
            self.inner.held = held;
            return Ok(());
        }
        if !fits(&self.inner.pictures, &ops) {
            return Err(QueueFull { ops, held });
        }
        self.inner.pictures.extend(ops);
        self.inner.held = held;
        Ok(())
    }

    pub fn width(&self) -> u32 {
        self.inner.width
    }
    pub fn height(&self) -> u32 {
        self.inner.height
    }
}

impl SharedFrame {
    pub fn new(width: u32, height: u32) -> Arc<Self> {
        let size = (width * height * 4) as usize;
        Arc::new(Self {
            wake: std::sync::OnceLock::new(),
            inner: Mutex::new(SharedFrameInner {
                width,
                height,
                write_buf: vec![0u8; size],
                damage: None,
                full: false,
                received: None,
                pictures: Vec::new(),
                held: OutputRegion::default(),
                read_back: read_back::ReadBackSlot::default(),
                taker: Taker::RenderThread,
            }),
            dirty: AtomicBool::new(false),
            version: AtomicU64::new(0),
            presents: Mutex::default(),
            read_back_done: Condvar::new(),
            reports: Mutex::default(),
        })
    }

    /// Begin a batched write. Locks the mutex ONCE for multiple update_rect calls.
    /// Call `end_write()` when done to mark dirty and wake the renderer.
    pub fn begin_write(&self) -> WriteGuard<'_> {
        WriteGuard {
            inner: self.inner.lock().unwrap(),
        }
    }

    /// Mark the frame as dirty and wake the render thread.
    /// Call after dropping the WriteGuard or after update_full.
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
        self.version.fetch_add(1, Ordering::Relaxed);
        if let Some(wake) = self.wake.get() {
            wake.notify();
        }
    }

    /// Rings `wake` on every later change (set once, by `DisplayPathState::register`).
    pub fn set_wake(&self, wake: Arc<super::native_layer::Wake>) {
        let _ = self.wake.set(wake);
    }

    /// The render thread's signal, once set; for the stand-in of the render
    /// thread in tests.
    #[cfg(test)]
    pub(crate) fn wake(&self) -> Option<Arc<super::native_layer::Wake>> {
        self.wake.get().cloned()
    }

    /// Called by the session actor to update the entire frame.
    #[allow(dead_code)]
    pub fn update_full(&self, width: u32, height: u32, data: &[u8]) {
        let mut guard = self.begin_write();
        let applied = guard.update_full(width, height, data);
        drop(guard);
        if applied {
            self.mark_dirty();
        }
    }

    /// Single rect update (for simple cases). For multiple rects, use begin_write().
    #[allow(dead_code)]
    pub fn update_rect(&self, x: u16, y: u16, w: u16, h: u16, rgba_data: &[u8], stride: usize) {
        let mut guard = self.begin_write();
        guard.update_rect(x, y, w, h, rgba_data, stride);
        drop(guard);
        self.mark_dirty();
    }

    #[cfg(test)]
    /// A copy of the whole picture, if anything changed since the last
    /// publish. For tests and diagnostics; the renderer uses `take_damage`.
    pub fn publish(&self) -> Option<Arc<FrameSnapshot>> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        let inner = self.inner.lock().unwrap();
        Some(Arc::new(FrameSnapshot {
            width: inner.width,
            height: inner.height,
            data: inner.write_buf.clone(),
        }))
    }

    /// The pixels of everything changed since the last take, as one
    /// rectangle; `None` when nothing changed. Holds the lock only to copy
    /// that rectangle.
    pub fn take_damage(&self) -> Option<Damage> {
        self.take_damage_received().map(|(damage, _)| damage)
    }

    /// [`Self::take_damage`] with the time its oldest data was received,
    /// `None` when the writer gave none. Taking ends that time.
    ///
    /// Like [`Self::take_damage`] and [`Self::take_full`], it leaves queued
    /// pictures and the held region for [`Self::take_update`], and the
    /// receipt time too when there is no damage to take it with.
    pub fn take_damage_received(&self) -> Option<(Damage, Option<Instant>)> {
        let mut inner = self.inner.lock().unwrap();
        let region = inner.damage.take()?;
        let received = inner.received.take();
        let full = mem::take(&mut inner.full);
        Some((copy_region(&inner, region, full), received))
    }

    /// The damage, the pictures and the held region in one step, as of one
    /// moment of the writer's sections: the damage as
    /// [`Self::take_damage_received`] gives it, the pictures queued since
    /// the last take in arrival order, and the held region as the last of
    /// those sections left it. The held region is state, not a queue: every
    /// take returns it, changed or not (empty until a writer sets one).
    pub(super) fn take_update(&self) -> Update {
        let mut inner = self.inner.lock().unwrap();
        let damage = match inner.damage.take() {
            Some(region) => {
                let full = mem::take(&mut inner.full);
                Some(copy_region(&inner, region, full))
            }
            None => None,
        };
        Update {
            damage,
            received: inner.received.take(),
            pictures: mem::take(&mut inner.pictures),
            held: inner.held.clone(),
        }
    }

    /// Whether the picture queue would take `ops` now. The writer asks
    /// before it chooses the GPU for an update and converts on the CPU when
    /// not. The render thread only empties the queue, so the answer holds
    /// until the one writer pushes.
    ///
    /// Ask before [`Self::begin_write`], never while a [`WriteGuard`] is
    /// alive: both take the same mutex, so asking under a guard deadlocks.
    /// Ask with every picture the graphics frame will push, not per update.
    ///
    /// No, whatever `ops`, once the render side let go of the store
    /// ([`Self::let_go`]): nothing would take them, so the writer converts
    /// on the CPU instead.
    pub fn has_room_for(&self, ops: &[PictureOp]) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.taker == Taker::RenderThread && fits(&inner.pictures, ops)
    }

    /// The render side lets go of this store for good: the layer fell back
    /// to the canvas, its render thread ended (by any path, a failed pass
    /// included), or another store took the session's id (spec
    /// rdp-h264-zero-copy, tasks 3.5 and 7.1). The read-back filed or being
    /// served fails with [`ReadBackError::NoRenderer`], and so does every
    /// later one; the queued pictures are dropped, so a decoder surface among
    /// them goes back to its decoder now and not when the session ends (the
    /// layer keeps a decoder surface only while its GPU reads it, task 8.3);
    /// pictures pushed from now on are dropped as they come, and
    /// [`Self::has_room_for`] says no.
    ///
    /// The held region stays: its pixels existed only on the GPU. The
    /// graphics tap reads them back when it leaves the GPU or meets a
    /// reader, gets `NoRenderer`, and reports them, so the session asks the
    /// host to draw the picture again (task 3.8). A poisoned store is
    /// skipped: this runs while a render thread unwinds.
    pub(super) fn let_go(&self) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.taker = Taker::Gone;
        let dropped = mem::take(&mut inner.pictures);
        if inner.damage.is_none() {
            inner.received = None;
        }
        let ended = inner.read_back.end();
        drop(inner);
        if ended {
            self.read_back_done.notify_all();
        }
        // Outside the lock: a surface's drop reaches its decoder.
        drop(dropped);
    }

    /// Whether pictures wait to be taken. The render thread asks it of a
    /// session without a GPU picture of its own, whose damage it must leave
    /// alone while the session is hidden: the first queued picture makes
    /// the session's picture ([`Self::take_full`], then
    /// [`Self::take_update`]). The tests of the let go ask it too.
    pub(crate) fn has_queued_pictures(&self) -> bool {
        !self
            .inner
            .lock()
            .expect("frame store lock poisoned")
            .pictures
            .is_empty()
    }

    /// Whether damage waits to be taken; for tests of the render thread.
    #[cfg(test)]
    pub(super) fn has_pending_damage(&self) -> bool {
        self.inner
            .lock()
            .expect("frame store lock poisoned")
            .damage
            .is_some()
    }

    /// The picture with damage received at `received` was presented now.
    pub fn note_presented(&self, received: Instant) {
        self.record_present(received.elapsed());
    }

    fn record_present(&self, time: Duration) {
        let mut ring = self.presents.lock().expect("present times lock poisoned");
        if ring.samples.len() == PRESENT_SAMPLES {
            ring.samples.pop_front();
        }
        ring.samples.push_back(time);
        ring.total += 1;
    }

    /// The times measured since the last call, which starts anew.
    pub fn take_present_times(&self) -> PresentTimes {
        let ring = std::mem::take(&mut *self.presents.lock().expect("present times lock poisoned"));
        PresentTimes {
            samples: ring.samples.into(),
            total: ring.total,
        }
    }

    /// Render side: an import of this session's decoder surfaces failed
    /// (spec rdp-h264-zero-copy, task 7.1). Called on every failed import;
    /// the first is kept for the store's life ([`Self::import_failure`]),
    /// later ones change nothing. [`Recorded::First`] once per store: the
    /// render thread logs that one. Crate-wide for the tests of the
    /// connections that read it (task 7.2).
    pub(crate) fn record_import_failure(&self, error: ImportError) -> Recorded {
        let mut reports = self.lock_reports();
        match reports.import_failure {
            None => {
                reports.import_failure = Some(error);
                Recorded::First
            }
            Some(_) => Recorded::Again,
        }
    }

    /// Whether imports of this session's decoder surfaces failed: the first
    /// failure, for the store's life, as often as asked. The store lives as
    /// long as the session, across reconnects, so every connection's tap
    /// can ask before it takes surfaces to the GPU (task 7.2).
    pub fn import_failure(&self) -> Option<ImportError> {
        self.lock_reports().import_failure
    }

    /// Render side: the pixels of `area` (output coordinates) were not drawn,
    /// because a picture's decoder surface was neither imported nor
    /// downloaded (task 7.1). They join the report the session side takes
    /// ([`Self::take_lost_pixels`]). [`Recorded::First`] for the store's
    /// first lost pixels: the render thread logs that once.
    pub(crate) fn note_lost_pixels(&self, area: OutputRect) -> Recorded {
        let mut reports = self.lock_reports();
        reports.lost = Some(match reports.lost {
            None => LostPixels {
                around: area,
                pictures: 1,
            },
            Some(lost) => LostPixels {
                around: lost.around.around(area),
                pictures: lost.pictures.saturating_add(1),
            },
        });
        match mem::replace(&mut reports.lost_before, Seen::Before) {
            Seen::Never => Recorded::First,
            Seen::Before => Recorded::Again,
        }
    }

    /// Session side: the pixels the render thread lost since the last call
    /// ([`Self::note_lost_pixels`]). The session asks the host to draw the
    /// picture again, as for the graphics tap's reports (task 3.8).
    pub fn take_lost_pixels(&self) -> Option<LostPixels> {
        self.lock_reports().lost.take()
    }

    fn lock_reports(&self) -> std::sync::MutexGuard<'_, RenderReports> {
        self.reports.lock().expect("render reports lock poisoned")
    }

    /// The whole picture, for a reader that has nothing yet (a session
    /// coming on screen). Leaves pending damage in place.
    ///
    /// On a session with pictures the copy is stale inside the held region,
    /// whose newest content is a picture: upload it only outside the held
    /// region of the [`Self::take_update`] that follows, and before that
    /// take's damage (spec rdp-h264-zero-copy, task 3.4).
    pub fn take_full(&self) -> Damage {
        let inner = self.inner.lock().unwrap();
        let region = Region {
            x0: 0,
            y0: 0,
            x1: inner.width,
            y1: inner.height,
        };
        copy_region(&inner, region, true)
    }

    pub fn dimensions(&self) -> (u32, u32) {
        let inner = self.inner.lock().unwrap();
        (inner.width, inner.height)
    }

    #[allow(dead_code)]
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }
}

/// Whether a queue holding `queued` takes `more` as well
/// ([`MAX_QUEUED_PICTURES`], [`MAX_QUEUED_BYTES`]).
fn fits(queued: &[PictureOp], more: &[PictureOp]) -> bool {
    if more.is_empty() {
        return true;
    }
    let count = pictures(queued).saturating_add(pictures(more));
    let bytes = estimated_bytes(queued).saturating_add(estimated_bytes(more));
    count <= MAX_QUEUED_PICTURES && (queued.is_empty() || bytes <= MAX_QUEUED_BYTES)
}

/// The decoded pictures `ops` hold: an AVC444 update holds one per view
/// (task 4.2), the end of 4:4:4 pictures none.
fn pictures(ops: &[PictureOp]) -> usize {
    ops.iter().map(|op| op.pictures().count()).sum()
}

/// The bytes of 4:2:0 planes of each picture's size, and of the 4:4:4
/// pictures handed over from the CPU.
fn estimated_bytes(ops: &[PictureOp]) -> u64 {
    ops.iter().fold(0, |sum: u64, op| {
        let planes = op.pictures().fold(0, |sum: u64, picture| {
            let size = picture.size();
            let luma = u64::from(size.width) * u64::from(size.height);
            sum.saturating_add(luma.saturating_add(luma / 2))
        });
        sum.saturating_add(planes)
            .saturating_add(op.restored_bytes())
    })
}

fn copy_region(inner: &SharedFrameInner, region: Region, full: bool) -> Damage {
    let (width, height) = (region.x1 - region.x0, region.y1 - region.y0);
    let row = width as usize * 4;
    let mut data = Vec::with_capacity(row * height as usize);
    for y in region.y0..region.y1 {
        let start = (y as usize * inner.width as usize + region.x0 as usize) * 4;
        data.extend_from_slice(&inner.write_buf[start..start + row]);
    }
    Damage {
        frame_width: inner.width,
        frame_height: inner.height,
        x: region.x0,
        y: region.y0,
        width,
        height,
        full,
        data,
    }
}

/// Characterization tests for the GPU shared frame buffer (task 3.4,
/// Req 4.2 — the "GPU render surface synchronized behind the webview"
/// seam). All tests are synchronous and deterministic: no GPU, no
/// windows, no load-bearing sleeps (the wake test joins a condvar-notified
/// thread; it carries one 20 ms park-hint sleep whose outcome is
/// timing-independent via the dirty-flag fast path — a wake that fires
/// before the park still returns through `dirty.load()`).
#[cfg(test)]
mod tests {
    use super::*;

    /// Paint a 2x1 rect (8 bytes) of a single value at (x, y).
    fn paint_rect(sf: &SharedFrame, x: u16, y: u16, value: u8) {
        let mut guard = sf.begin_write();
        guard.update_rect(x, y, 2, 1, &[value; 8], 8);
        drop(guard);
        sf.mark_dirty();
    }

    #[test]
    fn update_rect_writes_rows_at_the_rect_position() {
        let sf = SharedFrame::new(4, 2);

        let mut guard = sf.begin_write();
        guard.update_rect(1, 0, 2, 1, &[0xAA; 8], 8); // rect (1,0) 2x1
        guard.update_rect(1, 1, 2, 1, &[0xBB; 8], 8); // rect (1,1) 2x1
        drop(guard);
        sf.mark_dirty();

        let snapshot = sf.publish().expect("dirty after update_rect");
        assert_eq!(snapshot.width, 4);
        assert_eq!(snapshot.height, 2);
        // Row 0 pixels (1,2) = AA; row 1 pixels (1,2) = BB; rest zero.
        for y in 0..2u32 {
            for x in 0..4u32 {
                let expected = if y == 0 && (x == 1 || x == 2) {
                    0xAA
                } else if y == 1 && (x == 1 || x == 2) {
                    0xBB
                } else {
                    0
                };
                let px = &snapshot.data[((y * 4 + x) * 4) as usize..][..4];
                assert!(px.iter().all(|&b| b == expected), "pixel ({x},{y})");
            }
        }
    }

    #[test]
    fn update_rect_clamps_rows_beyond_the_frame_height() {
        let sf = SharedFrame::new(2, 1);

        // 3 rows tall starting at y=1: rows 1 and 2 are out of bounds.
        let mut guard = sf.begin_write();
        guard.update_rect(0, 1, 2, 3, &[0xCC; 24], 8);
        drop(guard);
        sf.mark_dirty();

        let snapshot = sf.publish().expect("dirty");
        assert!(
            snapshot.data.iter().all(|&b| b == 0),
            "no row landed in bounds"
        );
    }

    #[test]
    fn update_rect_skips_rows_that_overflow_the_frame_width() {
        let sf = SharedFrame::new(2, 1);

        // x=2 with a 2px-wide row: dst offset (0*2+2)*4 = 8 == buffer len,
        // so the whole row falls outside the buffer and is skipped.
        let mut guard = sf.begin_write();
        guard.update_rect(2, 0, 2, 1, &[0xDD; 8], 8);
        drop(guard);
        sf.mark_dirty();

        let snapshot = sf.publish().expect("dirty");
        assert!(
            snapshot.data.iter().all(|&b| b == 0),
            "row skipped silently"
        );
    }

    #[test]
    fn publish_without_dirty_returns_none_and_version_tracks_marks() {
        let sf = SharedFrame::new(2, 1);

        assert!(sf.publish().is_none(), "fresh frame is clean");
        assert_eq!(sf.version(), 0);

        sf.mark_dirty();
        sf.mark_dirty();
        assert_eq!(sf.version(), 2);
        assert!(sf.publish().is_some());
        assert!(sf.publish().is_none(), "publish clears the dirty flag");
        assert_eq!(sf.version(), 2, "publish does not bump the version");
    }

    #[test]
    fn rects_accumulate_within_one_publish_batch() {
        let sf = SharedFrame::new(2, 2);

        // Both rects land in the same write batch before one publish.
        let mut guard = sf.begin_write();
        guard.update_rect(0, 0, 2, 1, &[0x11; 8], 8);
        guard.update_rect(0, 1, 2, 1, &[0x22; 8], 8);
        drop(guard);
        sf.mark_dirty();

        let snapshot = sf.publish().expect("dirty after the batch");
        assert_eq!(&snapshot.data[..8], &[0x11; 8]);
        assert_eq!(&snapshot.data[8..], &[0x22; 8]);
    }

    #[test]
    fn consecutive_publishes_keep_every_earlier_rect_b3_10_fixed() {
        // B3-10 (fixed 21 November 2026): publish() used to swap the write
        // buffer out and rebuild the next one from an older snapshot, so
        // partial updates published one by one lost the rects before them.
        // The buffer is now authoritative and never swapped.
        let sf = SharedFrame::new(2, 3); // 3 rows of 2 px

        paint_rect(&sf, 0, 0, 0xAA);
        let s1 = sf.publish().expect("s1");
        assert_eq!(&s1.data[..8], &[0xAA; 8]);

        paint_rect(&sf, 0, 1, 0xBB);
        let s2 = sf.publish().expect("s2");
        assert_eq!(&s2.data[..16], &[[0xAA; 8], [0xBB; 8]].concat()[..]);

        paint_rect(&sf, 0, 2, 0xCC);
        let s3 = sf.publish().expect("s3");
        assert_eq!(
            &s3.data[..],
            &[[0xAA; 8], [0xBB; 8], [0xCC; 8]].concat()[..]
        );
        // A snapshot still held by a reader does not change the next one.
        drop((s1, s2));
    }

    #[test]
    fn damage_is_the_union_of_changes_since_the_last_take() {
        let sf = SharedFrame::new(4, 4);
        assert_eq!(sf.take_damage(), None, "nothing changed yet");

        let mut guard = sf.begin_write();
        guard.update_rect(0, 0, 1, 1, &[1; 4], 4);
        guard.update_rect(2, 1, 1, 2, &[2; 8], 4);
        drop(guard);
        sf.mark_dirty();

        let damage = sf.take_damage().expect("damage");
        assert_eq!(
            (damage.x, damage.y, damage.width, damage.height, damage.full),
            (0, 0, 3, 3, false)
        );
        assert_eq!((damage.frame_width, damage.frame_height), (4, 4));
        // Rows of the 3x3 box, copied from the authoritative picture.
        assert_eq!(&damage.data[..12], &[[1; 4], [0; 4], [0; 4]].concat()[..]);
        assert_eq!(&damage.data[12..24], &[[0; 4], [0; 4], [2; 4]].concat()[..]);
        assert_eq!(damage.data.len(), 3 * 3 * 4);
        assert_eq!(sf.take_damage(), None, "taking clears the damage");
    }

    #[test]
    fn damage_is_clipped_to_the_frame() {
        let sf = SharedFrame::new(2, 2);
        sf.update_rect(1, 1, 4, 4, &[9; 64], 16);
        let damage = sf.take_damage().expect("damage");
        assert_eq!(
            (damage.x, damage.y, damage.width, damage.height),
            (1, 1, 1, 1)
        );
        sf.update_rect(5, 5, 1, 1, &[9; 4], 4);
        assert_eq!(sf.take_damage(), None, "outside the frame: nothing changed");
    }

    #[test]
    fn a_full_update_is_whole_frame_damage_at_the_new_size() {
        let sf = SharedFrame::new(2, 2);
        sf.update_rect(0, 0, 1, 1, &[1; 4], 4);
        sf.update_full(3, 1, &[7; 12]);
        let damage = sf.take_damage().expect("damage");
        assert!(damage.full);
        assert_eq!(
            (
                damage.frame_width,
                damage.frame_height,
                damage.width,
                damage.height
            ),
            (3, 1, 3, 1)
        );
        assert_eq!(damage.data, vec![7; 12]);

        sf.update_rect(1, 0, 1, 1, &[8; 4], 4);
        assert!(
            !sf.take_damage().unwrap().full,
            "later damage is partial again"
        );
    }

    #[test]
    fn take_full_gives_the_whole_picture_and_keeps_pending_damage() {
        let sf = SharedFrame::new(2, 1);
        sf.update_rect(1, 0, 1, 1, &[5; 4], 4);
        let full = sf.take_full();
        assert!(full.full);
        assert_eq!(full.data, [[0; 4], [5; 4]].concat());
        assert!(
            sf.take_damage().is_some(),
            "the pending damage is still there"
        );
    }

    #[test]
    fn update_full_replaces_content_and_resizes() {
        let sf = SharedFrame::new(2, 1);
        sf.update_full(1, 1, &[0x77; 4]);

        let snapshot = sf.publish().expect("dirty after update_full");
        assert_eq!(snapshot.width, 1);
        assert_eq!(snapshot.height, 1);
        assert_eq!(snapshot.data, vec![0x77; 4]);
    }

    #[test]
    fn update_full_with_short_data_is_silently_ignored() {
        let sf = SharedFrame::new(2, 1);
        let before = sf.version();

        sf.update_full(2, 1, &[0x01, 0x02]); // needs 8 bytes

        assert_eq!(sf.version(), before, "not even marked dirty");
        assert!(sf.publish().is_none(), "no visible effect");
    }

    // Spec rdp-h264-zero-copy 9.1: the clock of the time to the presented
    // picture starts with the oldest damage not yet taken.
    #[test]
    fn damage_carries_its_oldest_receipt_time_until_taken() {
        let sf = SharedFrame::new(4, 2);
        let early = Instant::now();
        let late = early + Duration::from_millis(5);
        let mut guard = sf.begin_write();
        guard.update_rect(0, 0, 2, 1, &[1; 8], 8);
        guard.note_received(late);
        guard.update_rect(2, 0, 2, 1, &[2; 8], 8);
        guard.note_received(early);
        guard.note_received(late);
        drop(guard);
        sf.mark_dirty();

        // A reader coming on screen leaves the pending damage and its time.
        let _ = sf.take_full();
        let (damage, received) = sf.take_damage_received().expect("damage");
        assert_eq!((damage.x, damage.width), (0, 4));
        assert_eq!(received, Some(early));

        // Taken: later damage without a receipt time has none.
        paint_rect(&sf, 0, 1, 3);
        let (_, received) = sf.take_damage_received().expect("damage");
        assert_eq!(received, None);
    }

    #[test]
    fn a_receipt_time_without_damage_is_not_kept() {
        let sf = SharedFrame::new(4, 2);
        let mut guard = sf.begin_write();
        guard.update_rect(0, 0, 0, 1, &[], 0);
        guard.note_received(Instant::now());
        drop(guard);
        sf.mark_dirty();
        assert_eq!(sf.take_damage_received(), None);

        paint_rect(&sf, 0, 0, 1);
        let (_, received) = sf.take_damage_received().expect("damage");
        assert_eq!(received, None, "the earlier time did not linger");
    }

    #[test]
    fn take_damage_drops_the_receipt_time_with_the_damage() {
        let sf = SharedFrame::new(4, 2);
        let mut guard = sf.begin_write();
        guard.update_rect(0, 0, 2, 1, &[1; 8], 8);
        guard.note_received(Instant::now());
        drop(guard);
        sf.mark_dirty();
        assert!(sf.take_damage().is_some());

        paint_rect(&sf, 0, 1, 2);
        let (_, received) = sf.take_damage_received().expect("damage");
        assert_eq!(received, None);
    }

    #[test]
    fn present_times_keep_the_latest_samples_and_count_every_present() {
        let sf = SharedFrame::new(1, 1);
        let extra = 3;
        for i in 0..PRESENT_SAMPLES + extra {
            sf.record_present(Duration::from_micros(i as u64));
        }
        let times = sf.take_present_times();
        assert_eq!(times.total, (PRESENT_SAMPLES + extra) as u64);
        assert_eq!(times.samples.len(), PRESENT_SAMPLES);
        assert_eq!(times.samples.first(), Some(&Duration::from_micros(3)));
        assert_eq!(
            times.samples.last(),
            Some(&Duration::from_micros((PRESENT_SAMPLES + extra - 1) as u64))
        );
        assert_eq!(sf.take_present_times(), PresentTimes::default(), "drained");
    }

    #[test]
    fn a_present_measures_from_the_receipt_time() {
        let sf = SharedFrame::new(1, 1);
        let gap = Duration::from_millis(5);
        let received = Instant::now().checked_sub(gap).expect("clock past 5 ms");
        sf.note_presented(received);
        let times = sf.take_present_times();
        assert_eq!(times.total, 1);
        assert!(times.samples[0] >= gap, "{:?}", times.samples);
    }
}

// Tests written to protect this file before it is reduced live in a file of their own.
#[cfg(test)]
mod protect;

#[cfg(test)]
mod picture_tests;

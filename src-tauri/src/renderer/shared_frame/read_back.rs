//! Reading back what a session shows (spec rdp-h264-zero-copy, task 3.5,
//! design "SessionPicture" and "A reader pays back first").
//!
//! An H.264 picture drawn on the GPU exists only in the session's GPU
//! picture. When a graphics command reads such pixels (requirement 1.2), or
//! the session leaves the native layer (requirement 5.3), the session thread
//! asks for them through its frame store: it files a request, rings the
//! render thread and waits, at most as long as it said. The render thread
//! takes the request before the store's next update, applies that update,
//! and answers from the session's picture, so the answer shows every picture
//! pushed before the request.
//!
//! The store has one slot. Each request has an id, and an answer reaches
//! only the request it was made for: an answer that comes after its waiter
//! gave up is dropped, never handed to a later request.
//!
//! The same slot carries the second kind of read-back (task 4.2): a
//! surface's 4:4:4 picture of AVC444, which the GPU keeps as a texture of
//! Y, U and V (`renderer::avc444`). The tap asks for it when an AVC444
//! surface's picture goes back to the CPU.

use std::fmt;
use std::mem;
use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use super::{SharedFrame, SharedFrameInner, Taker};
use crate::renderer::picture::{OutputRect, SurfaceId};
use crate::renderer::region::OutputRegion;

/// Why a read-back gave no pixels. The tap answers each the same way (the
/// host is asked to send the picture again, design "Error Handling"); the
/// variant is the reason the session's details give.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadBackError {
    /// Nothing can answer: the store is not on the native layer (the canvas
    /// is in force, or the store is not registered yet), the render thread
    /// ended (a layer failure, the fallback to the canvas), or the layer let
    /// go of the store (another store registered under the session's id).
    /// Known before filing, it comes at once; a request already waiting gets
    /// it as soon as the render side ends.
    #[error("no render thread can read the picture back")]
    NoRenderer,
    /// The render thread answered, but the session has no GPU picture:
    /// nothing was ever drawn on the GPU for it, so the GPU holds none of its
    /// pixels. A caller with a held region has pushed pictures, which make
    /// the picture, so this is a broken contract of the caller or a race with
    /// a store registered again under the session's id; kept apart from
    /// [`Self::NoRenderer`] so the reason says which. For a 4:4:4 picture
    /// (task 4.2): the GPU holds none for the surface, which a caller that
    /// pushed one meets only when the GPU could not make it.
    #[error("the session has no GPU picture to read back")]
    NoPicture,
    /// The render thread did not answer within the wait. The request is
    /// withdrawn: an answer that comes later is dropped.
    #[error("the render thread did not answer in time")]
    TimedOut,
    /// The GPU could not give the pixels: the copy or the map failed, the
    /// device was lost, or the request did not fit the picture or the GPU's
    /// largest buffer.
    #[error("the GPU could not read the picture back: {0}")]
    Gpu(String),
}

/// One rectangle of a read-back's answer: its pixels as shown, tight RGBA
/// rows, top row first.
#[derive(Clone, PartialEq, Eq)]
pub struct RectPixels {
    pub rect: OutputRect,
    pub rgba: Vec<u8>,
}

impl fmt::Debug for RectPixels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RectPixels")
            .field("rect", &self.rect)
            .field("bytes", &self.rgba.len())
            .finish()
    }
}

/// What a read-back gives: the pixels of each rectangle, or why none.
pub(in crate::renderer) type ReadBackAnswer = Result<Vec<RectPixels>, ReadBackError>;

/// A surface's 4:4:4 picture of AVC444 as the GPU holds it (task 4.2): the
/// surface's size and the texels of its picture, padded to whole
/// macroblocks, four bytes each (Y, U, V and an unused byte), tight rows,
/// top row first. `renderer::avc444::upstream_frame` makes upstream's
/// `Yuv444Frame` of it.
#[derive(Clone, PartialEq, Eq)]
pub struct Avc444Texels {
    pub surface: (u16, u16),
    pub texels: Vec<u8>,
}

impl fmt::Debug for Avc444Texels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Avc444Texels")
            .field("surface", &self.surface)
            .field("bytes", &self.texels.len())
            .finish()
    }
}

/// What a 4:4:4 read-back gives: the texels, or why none.
pub(in crate::renderer) type Avc444Answer = Result<Avc444Texels, ReadBackError>;

/// What a read-back asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Asked {
    /// The pixels of these output rectangles as shown.
    Pixels(Vec<OutputRect>),
    /// The 4:4:4 picture of this AVC444 surface (task 4.2).
    Avc444(SurfaceId),
}

/// What a read-back gives, of the kind it asked for.
#[derive(Debug)]
pub(super) enum Given {
    Pixels(Vec<RectPixels>),
    Avc444(Avc444Texels),
}

/// The answer the slot keeps until its waiter collects it.
pub(super) type Answer = Result<Given, ReadBackError>;

/// The id of one request of a store, never reused by that store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RequestId(u64);

/// The store's one read-back slot, kept under the frame's lock.
#[derive(Debug, Default)]
pub(super) struct ReadBackSlot {
    state: SlotState,
    /// The id of the latest request filed.
    last: u64,
}

#[derive(Debug, Default)]
enum SlotState {
    /// No request.
    #[default]
    Idle,
    /// Filed by the session, not yet taken by the render side.
    Filed { id: RequestId, asked: Asked },
    /// Taken by the render side, which answers it once.
    Serving { id: RequestId },
    /// Answered; its waiter collects the answer.
    Answered { id: RequestId, answer: Answer },
}

impl ReadBackSlot {
    fn is_free(&self) -> bool {
        matches!(self.state, SlotState::Idle)
    }

    /// Files a request for `asked`; the slot must be free.
    fn file(&mut self, asked: Asked) -> RequestId {
        self.last += 1;
        let id = RequestId(self.last);
        self.state = SlotState::Filed { id, asked };
        id
    }

    /// The filed request, now being served.
    fn take(&mut self) -> Option<(RequestId, Asked)> {
        match mem::take(&mut self.state) {
            SlotState::Filed { id, asked } => {
                self.state = SlotState::Serving { id };
                Some((id, asked))
            }
            other => {
                self.state = other;
                None
            }
        }
    }

    /// Whether request `id` is being served: taken, and neither withdrawn
    /// nor answered.
    fn is_serving(&self, id: RequestId) -> bool {
        matches!(self.state, SlotState::Serving { id: serving } if serving == id)
    }

    /// Answers request `id` if it is still being served; false when it was
    /// withdrawn or already answered.
    fn answer(&mut self, id: RequestId, answer: Answer) -> bool {
        if !self.is_serving(id) {
            return false;
        }
        self.state = SlotState::Answered { id, answer };
        true
    }

    /// The answer to request `id`, which frees the slot.
    fn collect(&mut self, id: RequestId) -> Option<Answer> {
        match mem::take(&mut self.state) {
            SlotState::Answered {
                id: answered,
                answer,
            } if answered == id => Some(answer),
            other => {
                self.state = other;
                None
            }
        }
    }

    /// Withdraws request `id` if it is not answered yet: a filed request is
    /// never served, one being served has its answer dropped.
    fn withdraw(&mut self, id: RequestId) {
        let pending = match &self.state {
            SlotState::Filed { id: filed, .. } | SlotState::Serving { id: filed } => *filed == id,
            SlotState::Idle | SlotState::Answered { .. } => false,
        };
        if pending {
            self.state = SlotState::Idle;
        }
    }

    /// Answers a request filed or being served with
    /// [`ReadBackError::NoRenderer`] (the render side let go of the store,
    /// [`SharedFrame::let_go`]); false when there was none.
    pub(super) fn end(&mut self) -> bool {
        match self.state {
            SlotState::Filed { id, .. } | SlotState::Serving { id } => {
                self.state = SlotState::Answered {
                    id,
                    answer: Err(ReadBackError::NoRenderer),
                };
                true
            }
            SlotState::Idle | SlotState::Answered { .. } => false,
        }
    }
}

/// A read-back the render side took ([`SharedFrame::take_read_back`]). It
/// is answered once ([`Self::answer`]); dropped unanswered (a pass that
/// fails, a render thread that unwinds) it answers
/// [`ReadBackError::NoRenderer`], so its waiter never waits for nothing.
pub(in crate::renderer) struct ReadBackRequest<'a> {
    frame: &'a SharedFrame,
    /// `None` once answered.
    id: Option<RequestId>,
    asked: Asked,
}

impl ReadBackRequest<'_> {
    /// The rectangles to read: within the frame the session had when it
    /// asked, non-empty and disjoint. The answer gives one [`RectPixels`]
    /// per rectangle, in this order ([`Self::answer`]). None for a request
    /// of a 4:4:4 picture.
    pub(in crate::renderer) fn rects(&self) -> &[OutputRect] {
        match &self.asked {
            Asked::Pixels(rects) => rects,
            Asked::Avc444(_) => &[],
        }
    }

    /// The surface whose 4:4:4 picture of AVC444 is asked for (task 4.2),
    /// answered with [`Self::answer_avc444`]; `None` for pixels.
    pub(in crate::renderer) fn avc444_surface(&self) -> Option<SurfaceId> {
        match self.asked {
            Asked::Avc444(surface) => Some(surface),
            Asked::Pixels(_) => None,
        }
    }

    /// Whether the waiter still waits for this request: the render side
    /// asks before it copies, and drops a request whose waiter gave up.
    pub(in crate::renderer) fn is_awaited(&self) -> bool {
        self.id
            .is_some_and(|id| self.frame.lock_inner().read_back.is_serving(id))
    }

    /// Hands `answer`, the pixels asked for, to the waiter, if it still
    /// waits for this request.
    pub(in crate::renderer) fn answer(self, answer: ReadBackAnswer) {
        self.give(answer.map(Given::Pixels));
    }

    /// Hands `answer`, the 4:4:4 picture asked for, to the waiter, if it
    /// still waits for this request.
    pub(in crate::renderer) fn answer_avc444(self, answer: Avc444Answer) {
        self.give(answer.map(Given::Avc444));
    }

    fn give(mut self, answer: Answer) {
        if let Some(id) = self.id.take() {
            self.frame.finish_read_back(id, answer);
        }
    }
}

impl Drop for ReadBackRequest<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.frame
                .finish_read_back(id, Err(ReadBackError::NoRenderer));
        }
    }
}

/// Whether a wait for the slot or the answer ran out of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waited {
    /// Woken, or the time ran out while waiting: look again.
    Woken,
    /// The deadline had passed before the wait.
    Expired,
}

impl SharedFrame {
    /// The pixels of `region` as the session shows them, read back from
    /// its GPU picture: one [`RectPixels`] per rectangle of the region
    /// within the frame (the region's own disjoint rectangles, clipped),
    /// tight RGBA rows, top row first. The answer shows every picture pushed
    /// and all damage written before the call: the render thread takes the
    /// request before the store's pending update and applies that update
    /// first (design "SessionPicture", postcondition).
    ///
    /// Blocks the calling thread (the session's) until the render thread
    /// answers, at most `wait`; this call rings it. The render thread serves
    /// a request in every pass, for a hidden session and a minimized window
    /// too. A region with nothing inside the frame gives an empty answer at
    /// once, without the render thread.
    ///
    /// One request at a time per store: a call from another thread while
    /// one waits is filed after it, within its own `wait`.
    ///
    /// Counting (the connection summary's read-backs): an `Ok` with at least
    /// one rectangle is one read-back served from the GPU; the caller counts
    /// it once (`CodecErrorPolicy::note_read_back`). An empty answer needed
    /// none, and a failure copied nothing.
    ///
    /// Call it outside any write section, never while a [`super::WriteGuard`]
    /// of this store is alive: both take the store's lock, so that call
    /// deadlocks (the rule of [`Self::has_room_for`]).
    ///
    /// # Errors
    ///
    /// [`ReadBackError::NoRenderer`] at once when no render thread serves
    /// this store, or as soon as it ends while the call waits;
    /// [`ReadBackError::TimedOut`] after `wait`;
    /// [`ReadBackError::NoPicture`] and [`ReadBackError::Gpu`] as the render
    /// thread answers them.
    pub fn read_back(
        &self,
        region: &OutputRegion,
        wait: Duration,
    ) -> Result<Vec<RectPixels>, ReadBackError> {
        let deadline = Instant::now().checked_add(wait);
        let inner = self.lock_inner();
        let rects = clipped(region, inner.width, inner.height);
        if rects.is_empty() {
            return Ok(Vec::new());
        }
        match self.ask(inner, Asked::Pixels(rects), deadline)? {
            Given::Pixels(pixels) => Ok(pixels),
            // Not reachable: the render side answers in kind.
            Given::Avc444(_) => Err(ReadBackError::Gpu(
                "a 4:4:4 picture answered a read-back of pixels".into(),
            )),
        }
    }

    /// The 4:4:4 picture of AVC444 surface `surface` as the GPU holds it
    /// (task 4.2): the way of an AVC444 surface's picture from the GPU back
    /// to the tap's CPU mode. Like [`Self::read_back`] in everything else:
    /// the answer shows every operation pushed before the call, it blocks
    /// for at most `wait`, and it must not be called under a write guard.
    /// One read-back, counted as one by the caller.
    ///
    /// # Errors
    ///
    /// As [`Self::read_back`]; [`ReadBackError::NoPicture`] when the GPU
    /// holds no 4:4:4 picture of that surface.
    pub fn read_back_avc444(
        &self,
        surface: SurfaceId,
        wait: Duration,
    ) -> Result<Avc444Texels, ReadBackError> {
        let deadline = Instant::now().checked_add(wait);
        let inner = self.lock_inner();
        match self.ask(inner, Asked::Avc444(surface), deadline)? {
            Given::Avc444(texels) => Ok(texels),
            // Not reachable: the render side answers in kind.
            Given::Pixels(_) => Err(ReadBackError::Gpu(
                "pixels answered a read-back of a 4:4:4 picture".into(),
            )),
        }
    }

    /// Files `asked` once the slot is free, rings the render thread and
    /// waits for the answer until `deadline`.
    fn ask(
        &self,
        mut inner: MutexGuard<'_, SharedFrameInner>,
        asked: Asked,
        deadline: Option<Instant>,
    ) -> Answer {
        let Some(wake) = self.wake.get() else {
            return Err(ReadBackError::NoRenderer);
        };
        // Asked under this lock: the render side ends the wake, or lets go
        // of the store under this lock (a store that lost its session id to
        // another one, whose shared wake still rings), before it fails what
        // is filed, so a request is either refused here or failed there.
        let unserved = |inner: &SharedFrameInner| wake.has_ended() || inner.taker == Taker::Gone;
        while !inner.read_back.is_free() {
            if unserved(&inner) {
                return Err(ReadBackError::NoRenderer);
            }
            let (guard, waited) = self.wait_for_slot(inner, deadline);
            inner = guard;
            if waited == Waited::Expired {
                return Err(ReadBackError::TimedOut);
            }
        }
        if unserved(&inner) {
            return Err(ReadBackError::NoRenderer);
        }
        let id = inner.read_back.file(asked);
        // Lock order: the store, then the wake; nothing takes them the other
        // way round.
        wake.notify();
        loop {
            if let Some(answer) = inner.read_back.collect(id) {
                // The slot is free: another thread may be waiting for it.
                self.read_back_done.notify_all();
                return answer;
            }
            let (guard, waited) = self.wait_for_slot(inner, deadline);
            inner = guard;
            if waited == Waited::Expired {
                inner.read_back.withdraw(id);
                self.read_back_done.notify_all();
                return Err(ReadBackError::TimedOut);
            }
        }
    }

    /// The read-back filed and not yet taken, for the render side (or its
    /// stand-in in tests) to answer. Take it before the store's update
    /// ([`Self::take_update`]) and answer it after applying that update, so
    /// the answer shows every picture pushed before the request.
    pub(in crate::renderer) fn take_read_back(&self) -> Option<ReadBackRequest<'_>> {
        let (id, asked) = self.lock_inner().read_back.take()?;
        Some(ReadBackRequest {
            frame: self,
            id: Some(id),
            asked,
        })
    }

    /// Answers request `id`, if it is still being served, and wakes its
    /// waiter. A poisoned store is skipped: a thread panicked while holding
    /// its lock, and the waiter fails on that lock itself.
    fn finish_read_back(&self, id: RequestId, answer: Answer) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.read_back.answer(id, answer) {
            self.read_back_done.notify_all();
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, SharedFrameInner> {
        self.inner.lock().expect("frame store lock poisoned")
    }

    /// Waits for a change of the slot until `deadline` (`None`: no end).
    fn wait_for_slot<'a>(
        &self,
        inner: MutexGuard<'a, SharedFrameInner>,
        deadline: Option<Instant>,
    ) -> (MutexGuard<'a, SharedFrameInner>, Waited) {
        let Some(deadline) = deadline else {
            let inner = self
                .read_back_done
                .wait(inner)
                .expect("frame store lock poisoned");
            return (inner, Waited::Woken);
        };
        let now = Instant::now();
        if now >= deadline {
            return (inner, Waited::Expired);
        }
        let (inner, _) = self
            .read_back_done
            .wait_timeout(inner, deadline - now)
            .expect("frame store lock poisoned");
        (inner, Waited::Woken)
    }
}

/// The rectangles of `region` within a `width` x `height` frame.
fn clipped(region: &OutputRegion, width: u32, height: u32) -> Vec<OutputRect> {
    region
        .rects()
        .filter_map(|rect| {
            OutputRect::new(
                rect.left().min(width),
                rect.top().min(height),
                rect.right().min(width),
                rect.bottom().min(height),
            )
        })
        .filter(|rect| !rect.is_empty())
        .collect()
}

#[cfg(test)]
mod tests;

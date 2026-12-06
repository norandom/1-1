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

use std::fmt;
use std::mem;
use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use super::{SharedFrame, SharedFrameInner};
use crate::renderer::picture::OutputRect;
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
    /// [`Self::NoRenderer`] so the reason says which.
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
    Filed {
        id: RequestId,
        rects: Vec<OutputRect>,
    },
    /// Taken by the render side, which answers it once.
    Serving { id: RequestId },
    /// Answered; its waiter collects the answer.
    Answered {
        id: RequestId,
        answer: ReadBackAnswer,
    },
}

impl ReadBackSlot {
    fn is_free(&self) -> bool {
        matches!(self.state, SlotState::Idle)
    }

    /// Files a request for `rects`; the slot must be free.
    fn file(&mut self, rects: Vec<OutputRect>) -> RequestId {
        self.last += 1;
        let id = RequestId(self.last);
        self.state = SlotState::Filed { id, rects };
        id
    }

    /// The filed request, now being served.
    fn take(&mut self) -> Option<(RequestId, Vec<OutputRect>)> {
        match mem::take(&mut self.state) {
            SlotState::Filed { id, rects } => {
                self.state = SlotState::Serving { id };
                Some((id, rects))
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
    fn answer(&mut self, id: RequestId, answer: ReadBackAnswer) -> bool {
        if !self.is_serving(id) {
            return false;
        }
        self.state = SlotState::Answered { id, answer };
        true
    }

    /// The answer to request `id`, which frees the slot.
    fn collect(&mut self, id: RequestId) -> Option<ReadBackAnswer> {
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
    /// [`ReadBackError::NoRenderer`]; false when there was none.
    fn end(&mut self) -> bool {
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
    rects: Vec<OutputRect>,
}

impl ReadBackRequest<'_> {
    /// The rectangles to read: within the frame the session had when it
    /// asked, non-empty and disjoint. The answer gives one [`RectPixels`]
    /// per rectangle, in this order.
    pub(in crate::renderer) fn rects(&self) -> &[OutputRect] {
        &self.rects
    }

    /// Whether the waiter still waits for this request: the render side
    /// asks before it copies, and drops a request whose waiter gave up.
    pub(in crate::renderer) fn is_awaited(&self) -> bool {
        self.id
            .is_some_and(|id| self.frame.lock_inner().read_back.is_serving(id))
    }

    /// Hands `answer` to the waiter, if it still waits for this request.
    pub(in crate::renderer) fn answer(mut self, answer: ReadBackAnswer) {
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
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the tap reads held pixels back (task 3.7)")
    )]
    pub fn read_back(
        &self,
        region: &OutputRegion,
        wait: Duration,
    ) -> Result<Vec<RectPixels>, ReadBackError> {
        let deadline = Instant::now().checked_add(wait);
        let mut inner = self.lock_inner();
        let rects = clipped(region, inner.width, inner.height);
        if rects.is_empty() {
            return Ok(Vec::new());
        }
        let Some(wake) = self.wake.get() else {
            return Err(ReadBackError::NoRenderer);
        };
        // Asked under this lock: the render side ends the wake before it
        // fails what is filed, so a request is either refused here or
        // failed there.
        while !inner.read_back.is_free() {
            if wake.has_ended() {
                return Err(ReadBackError::NoRenderer);
            }
            let (guard, waited) = self.wait_for_slot(inner, deadline);
            inner = guard;
            if waited == Waited::Expired {
                return Err(ReadBackError::TimedOut);
            }
        }
        if wake.has_ended() {
            return Err(ReadBackError::NoRenderer);
        }
        let id = inner.read_back.file(rects);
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
        let (id, rects) = self.lock_inner().read_back.take()?;
        Some(ReadBackRequest {
            frame: self,
            id: Some(id),
            rects,
        })
    }

    /// Fails the read-back filed or being served with
    /// [`ReadBackError::NoRenderer`]: the render side ended (its `Wake` is
    /// ended first) or let go of this store. A poisoned store is skipped,
    /// as in [`Self::finish_read_back`]; this runs while a render thread
    /// unwinds.
    pub(in crate::renderer) fn end_read_backs(&self) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.read_back.end() {
            self.read_back_done.notify_all();
        }
    }

    /// Answers request `id`, if it is still being served, and wakes its
    /// waiter. A poisoned store is skipped: a thread panicked while holding
    /// its lock, and the waiter fails on that lock itself.
    fn finish_read_back(&self, id: RequestId, answer: ReadBackAnswer) {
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

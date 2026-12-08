//! The pool of shareable NV12 textures the decoder copies its pictures into,
//! and the surfaces that carry them to the layer.
//!
//! A pool serves one picture size. A texture is taken for a picture by a
//! [`Lease`] and given back when the lease, held by the picture's
//! [`Surface`], is dropped: "the surface is dropped" is the pool's one
//! signal that nothing reads the texture any more (the layer drops an
//! imported surface only once its GPU has read it, task 8.3). A pool
//! grows on demand up to [`MAX_TEXTURES`]; past that the decoder hands
//! the picture over as planes instead of waiting. Surfaces keep their pool,
//! and through it the device, alive: a pool replaced after a resolution
//! change, or whose decoder is gone, dies with its last surface.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use super::com::Failure;
use super::d3d11::{Area, Device, even};
use crate::renderer::import::dx12::{FencePoint, SharedNv12, SharedTexture};
use crate::renderer::picture::{DecoderSurface, PictureError, PictureSize, SurfaceHandle};
use crate::renderer::yuv::{YuvFrame, YuvMatrix};

/// The textures a pool makes at most. What can be alive at once: the 16
/// pictures the session's frame store queues, those of the graphics frame
/// the tap has not pushed yet among them (the tap asks room for both
/// together, counted in pictures, so an AVC444 update with both views counts
/// two, task 4.2); the two of the AVC444 update being decoded (the main
/// view's picture waits while the auxiliary view's is decoded); and those
/// the render thread took and holds until its GPU has read them, a pass or
/// two of updates. At 3840x2160 the 24 textures take about 300 MB; a pool
/// makes only what it needs, usually a few. Past it a picture goes as planes
/// (no wait, no failure), so a short peak costs a copy, not a stall.
pub(super) const MAX_TEXTURES: usize = 24;

/// After a texture could not be made, the pictures that would have needed a
/// new one before the pool tries again; they go as planes. A texture that
/// fails to be made means the GPU's memory is short, which does not change
/// from one picture to the next, and each try costs a texture creation under
/// the pool's lock that a dropped surface waits for. Counted in pictures, so
/// it needs no clock: about a second of a fast stream.
pub(super) const RETRY_AFTER: usize = 64;

/// Items made on demand up to a cap, each lent out to one holder at a time;
/// after making one failed, none is tried for the next `retry_after` takes
/// that would need it.
#[derive(Debug)]
pub(super) struct Slots<T> {
    items: Vec<T>,
    free: Vec<usize>,
    cap: usize,
    retry_after: usize,
    /// Takes left before making is tried again.
    resting: usize,
}

/// What [`Slots::take`] found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Taken<E> {
    /// The item at this index is the caller's until it gives it back.
    Lent(usize),
    /// Every item is lent and there are as many as the cap allows.
    Full,
    /// Making a new item failed.
    Failed(E),
    /// Every item is lent, and a new one is not tried yet after a failure.
    Resting,
}

impl<T> Slots<T> {
    pub fn new(cap: usize, retry_after: usize) -> Self {
        Self {
            items: Vec::new(),
            free: Vec::new(),
            cap,
            retry_after,
            resting: 0,
        }
    }

    /// A free item, else a new one from `make` while below the cap and not
    /// resting after a failure.
    pub fn take<E>(&mut self, make: impl FnOnce() -> Result<T, E>) -> Taken<E> {
        if let Some(index) = self.free.pop() {
            return Taken::Lent(index);
        }
        if self.items.len() >= self.cap {
            return Taken::Full;
        }
        if self.resting > 0 {
            self.resting -= 1;
            return Taken::Resting;
        }
        match make() {
            Ok(item) => {
                self.items.push(item);
                Taken::Lent(self.items.len() - 1)
            }
            Err(error) => {
                self.resting = self.retry_after;
                Taken::Failed(error)
            }
        }
    }

    /// The item at `index`, lent or not.
    pub fn get(&self, index: usize) -> Option<&T> {
        self.items.get(index)
    }

    /// Gives the item at `index` back; it is lent again before a new one is
    /// made.
    pub fn give_back(&mut self, index: usize) {
        debug_assert!(index < self.items.len(), "item {index} was never made");
        debug_assert!(!self.free.contains(&index), "item {index} given back twice");
        self.free.push(index);
    }

    /// How many items were made.
    #[cfg(test)]
    pub fn made(&self) -> usize {
        self.items.len()
    }

    /// How many items are lent out.
    #[cfg(test)]
    pub fn lent(&self) -> usize {
        self.items.len() - self.free.len()
    }
}

/// What [`Pool::lease`] found.
#[derive(Debug)]
pub(super) enum Leased {
    Lease(Lease),
    /// Every texture is lent and the pool is at [`MAX_TEXTURES`].
    Full,
    /// A new texture could not be made.
    Failed(Failure),
    /// Every texture is lent, and no new one is tried yet after a failure
    /// ([`RETRY_AFTER`]).
    Paused,
}

/// A texture of a pool: the decoder's D3D11 side and the shareable handle
/// the layer opens.
#[derive(Debug)]
struct PoolTexture {
    texture: ID3D11Texture2D,
    shared: Arc<SharedTexture>,
}

/// The pool for pictures of one visible size.
#[derive(Debug)]
pub(super) struct Pool {
    device: Arc<Device>,
    visible: PictureSize,
    textures: Mutex<Slots<PoolTexture>>,
}

impl Pool {
    pub fn new(device: Arc<Device>, visible: PictureSize) -> Self {
        Self {
            device,
            visible,
            textures: Mutex::new(Slots::new(MAX_TEXTURES, RETRY_AFTER)),
        }
    }

    /// The visible size of the pictures the pool is for.
    pub fn visible(&self) -> PictureSize {
        self.visible
    }

    /// A texture for a picture: a free one, else a new one below the cap.
    /// The texture is made under the pool's lock, which a dropped surface
    /// takes too: that happens at most [`MAX_TEXTURES`] times per pool, and
    /// after a failure only every [`RETRY_AFTER`] pictures that need one.
    pub fn lease(self: &Arc<Self>) -> Leased {
        let mut textures = self.textures();
        let taken = textures.take(|| {
            self.device
                .shared_texture(even(self.visible))
                .map(|(texture, shared)| PoolTexture { texture, shared })
        });
        match taken {
            Taken::Lent(index) => match textures.get(index) {
                Some(lent) => Leased::Lease(Lease {
                    pool: Arc::clone(self),
                    index,
                    texture: lent.texture.clone(),
                    shared: Arc::clone(&lent.shared),
                }),
                None => Leased::Full,
            },
            Taken::Full => Leased::Full,
            Taken::Failed(failure) => Leased::Failed(failure),
            Taken::Resting => Leased::Paused,
        }
    }

    /// How many textures the pool made, and how many are lent out.
    #[cfg(test)]
    pub fn counts(&self) -> (usize, usize) {
        let textures = self.textures();
        (textures.made(), textures.lent())
    }

    /// The textures' lock; a panic while it was held leaves whole values
    /// (an index pushed or not), so a poisoned lock is still used.
    fn textures(&self) -> MutexGuard<'_, Slots<PoolTexture>> {
        self.textures.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A pool texture lent to one picture; given back when dropped.
pub(super) struct Lease {
    pool: Arc<Pool>,
    index: usize,
    texture: ID3D11Texture2D,
    shared: Arc<SharedTexture>,
}

impl Lease {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn device(&self) -> &Device {
        &self.pool.device
    }
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease")
            .field("index", &self.index)
            .field("visible", &self.pool.visible)
            .finish_non_exhaustive()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.pool.textures().give_back(self.index);
    }
}

/// A decoded picture in a pool texture, as the layer gets it: the shared
/// texture and the fence point after which the decoder's copy into it is
/// complete. Dropping it gives the texture back to its pool.
#[derive(Debug)]
pub(super) struct Surface {
    handle: SurfaceHandle,
    visible: PictureSize,
    lease: Lease,
}

impl Surface {
    /// The picture of `visible` size the decoder copied into `lease`'s
    /// texture, complete at `ready`.
    pub fn new(lease: Lease, ready: FencePoint, visible: PictureSize) -> Self {
        let handle = SurfaceHandle::SharedNv12(SharedNv12::new(Arc::clone(&lease.shared), ready));
        Self {
            handle,
            visible,
            lease,
        }
    }
}

impl DecoderSurface for Surface {
    fn handle(&self) -> Option<&SurfaceHandle> {
        Some(&self.handle)
    }

    fn visible_size(&self) -> PictureSize {
        self.visible
    }

    /// The decoder's planes are bit for bit Cisco's (the probe of task 8.1,
    /// 1320 of 1320 pictures), and upstream converts AVC420 with
    /// MS-RDPEGFX's full-range BT.709.
    fn matrix(&self) -> YuvMatrix {
        YuvMatrix::Bt709FullRdpegfx
    }

    /// Maps the pool texture on the decoder's device. The device is
    /// multithread protected and keeps the order of what was recorded on it,
    /// so this reads the picture after the decoder's copy into it, from any
    /// thread, while the decoder decodes the next access unit into another
    /// texture.
    fn download(&self) -> Result<YuvFrame, PictureError> {
        let area = Area {
            left: 0,
            top: 0,
            visible: self.visible,
        };
        self.lease
            .device()
            .download(self.lease.texture(), 0, area)
            .map_err(|failure| PictureError::Download(failure.to_string()))
    }
}

// Pictures cross from the session's task to the render thread, are shared
// between them, and are dropped there.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Surface>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_lend_what_was_given_back_before_making_more() {
        let mut slots: Slots<&str> = Slots::new(3, RETRY_AFTER);
        let mut made = 0;
        let mut make = || {
            made += 1;
            Ok::<_, ()>("texture")
        };
        assert_eq!(slots.take(&mut make), Taken::Lent(0));
        assert_eq!(slots.take(&mut make), Taken::Lent(1));
        slots.give_back(0);
        assert_eq!(slots.take(&mut make), Taken::Lent(0), "the free one first");
        assert_eq!((slots.made(), slots.lent()), (2, 2));
        assert_eq!(slots.take(&mut make), Taken::Lent(2));
        assert_eq!(made, 3);
    }

    #[test]
    fn slots_at_their_cap_answer_full_until_one_comes_back() {
        let mut slots: Slots<u8> = Slots::new(2, RETRY_AFTER);
        assert_eq!(slots.take(|| Ok::<_, ()>(1)), Taken::Lent(0));
        assert_eq!(slots.take(|| Ok::<_, ()>(2)), Taken::Lent(1));
        assert_eq!(
            slots.take(|| -> Result<u8, ()> { panic!("nothing is made at the cap") }),
            Taken::Full
        );
        slots.give_back(1);
        assert_eq!(slots.take(|| Ok::<_, ()>(3)), Taken::Lent(1));
        assert_eq!(slots.get(1), Some(&2), "the item made first is lent again");
        assert_eq!((slots.made(), slots.lent()), (2, 2));
    }

    #[test]
    fn slots_that_cannot_make_an_item_say_so_and_stay_as_they_were() {
        let mut slots: Slots<u8> = Slots::new(2, 0);
        assert_eq!(
            slots.take(|| Err::<u8, _>("no memory")),
            Taken::Failed("no memory")
        );
        assert_eq!((slots.made(), slots.lent()), (0, 0));
        assert_eq!(slots.take(|| Ok::<_, &str>(7)), Taken::Lent(0));
    }

    // After a failure, the next `retry_after` takes that would make an item
    // do not try (`make` is not called); a free item is still lent meanwhile,
    // and that take does not count; then making is tried again, and another
    // failure rests again.
    #[test]
    fn slots_rest_after_a_failure_before_trying_again() {
        let mut slots: Slots<u8> = Slots::new(4, 3);
        let not_tried = || -> Result<u8, &str> { panic!("nothing is made while resting") };
        assert_eq!(slots.take(|| Ok::<_, &str>(1)), Taken::Lent(0));
        assert_eq!(
            slots.take(|| Err::<u8, _>("no memory")),
            Taken::Failed("no memory")
        );
        assert_eq!(slots.take(not_tried), Taken::Resting);
        slots.give_back(0);
        assert_eq!(slots.take(not_tried), Taken::Lent(0), "a free item is lent");
        assert_eq!(slots.take(not_tried), Taken::Resting);
        assert_eq!(slots.take(not_tried), Taken::Resting);
        assert_eq!(
            slots.take(|| Err::<u8, _>("still none")),
            Taken::Failed("still none")
        );
        for _ in 0..3 {
            assert_eq!(slots.take(not_tried), Taken::Resting);
        }
        assert_eq!(slots.take(|| Ok::<_, &str>(2)), Taken::Lent(1));
        assert_eq!((slots.made(), slots.lent()), (2, 2));
    }
}

//! A decoder's picture on DX12 (Windows): the handle the Windows decoder
//! hands over (task 8.2) and its import on the layer's device (task 8.3).
//!
//! From the probe of task 8.1 (`probes/windows-mf-h264/
//! results-2026-12-07.md`, "For 8.2 and 8.3"; the D3D11 route, the one
//! chosen): the decoder copies each picture on the GPU, both planes with one
//! `CopySubresourceRegion`, into a texture of its pool (NV12, `SHARED |
//! SHARED_NTHANDLE`, an NT handle from `IDXGIResource1::CreateSharedHandle`),
//! signals a shared fence and flushes. Without the layer waiting for that
//! fence wgpu read stale content in every picture; a flush alone was not
//! enough.
//!
//! The import ([`Opened::import`]) opens each pool texture once on the
//! layer's D3D12 device (`ID3D12Device::OpenSharedHandle`), checks that it is
//! a shareable NV12 texture of the size the decoder announced, wraps it
//! (`texture_from_raw` as NV12, `create_texture_from_hal` with
//! `UNINITIALIZED` and `cleared: true`) and makes its plane views
//! (`R8Unorm`/`Plane0` for luma, `Rg8Unorm`/`Plane1` for chroma); it opens
//! each fence once too. The opened texture is a simultaneous-access resource
//! on a shared heap (`D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS`, checked):
//! such a resource decays to `COMMON` after every `ExecuteCommandLists` and is
//! promoted to a read state by its first use in the next, so the texture
//! wrapped once serves every picture the decoder copies into it, whatever
//! wgpu's tracker last recorded for it.
//!
//! What is opened is kept ([`Opened`]) by the decoder object's [`SharedId`],
//! with the decoder's object held weakly: the cache never keeps a pool
//! texture alive, and an entry whose texture or fence the decoder side
//! dropped (a pool replaced after a new size, a decoder gone) is forgotten in
//! the next pass, so the device lets go of its memory. At most
//! [`MAX_TEXTURES`] textures stay open; past that the one used longest ago
//! is closed (wgpu keeps it alive while a submit still uses it) and opened
//! again if its pictures come back. A fence stays open while its decoder
//! object lives, one per decoder alive (wgpu does not know of it, so it is
//! never closed while a submit may wait for it), and keeps wgpu's device
//! alive until it is closed (see `Fence`).
//!
//! The wait: `wgpu::hal::dx12::Queue::add_wait_fence(fence, value)`
//! (wgpu-hal 31.0.1) pushes the pair on the hal queue's list of pending
//! waits; the next hal submit on that queue drains the list and enqueues
//! `ID3D12CommandQueue::Wait` for each before its `ExecuteCommandLists`.
//! Its limits: it applies to the next hal submit only, whatever that submit
//! carries; and wgpu-core submits on the queue not only for `Queue::submit`
//! but also on its own (a surface's transition to present, a flush of
//! pending writes when a buffer is mapped or `on_submitted_work_done` is
//! called). The import stages the wait last, after every check that can
//! fail, and the render thread converts the picture right after, in a call
//! that submits before it returns, with nothing between that submits (the
//! render thread alone uses the layer's queue; an import is never called for
//! a surface whose rectangles clip to nothing, so the conversion always
//! submits). Should anything submit first, the wait rides on that submit,
//! and the conversion still comes after it on the same queue, which D3D12
//! runs in order.
//!
//! A wait for a value never signalled would stop the layer's queue for good,
//! and with it the layer's exit: wgpu-hal enqueues the wait without a
//! timeout, and dropping the queue waits for the GPU without one. The
//! decoder enqueues the signal and flushes before it hands the picture over,
//! so only its D3D11 device removed between that flush and the GPU's reaching
//! the signal can leave a value unsignalled. The guard ([`Fence`]): an import
//! is refused while the fence reads `u64::MAX` (the documented value of a
//! fence whose device was removed); the highest value a submit waits for is
//! kept, and where the fence's completed value has not moved for
//! [`STALL_AFTER`] while short of it (every pass looks, `Importer::release`),
//! or when the layer's device goes (`Frames`' drop, before the queue's),
//! the import waits on the CPU up to [`UNBLOCK_WAIT`] more and then sets the
//! fence to that value from the CPU (`ID3D12Fence::Signal`, allowed on any
//! fence; a GPU wait ends when the fence reaches its value, whoever set it).
//! The GPU then reads what the texture holds, perhaps a stale or half-copied
//! picture, which stays on screen until the host draws that area again: a
//! wrong picture, never a frozen layer. The fence is then marked as forced
//! and every later import of its pictures fails
//! ([`ImportError::FenceStalled`]), so the session's tap asks its decoder
//! for planes, as after any failed import. Not handled: the queue's earlier
//! submits that wait for other things (none does), and a wait staged but
//! never submitted (the conversion always submits).
//!
//! The reverse direction, without a fence: the decoder writes into a pool
//! texture only after the surface that carried it is dropped (the pool lends
//! a texture again only when its lease comes back, and the copy is recorded
//! after that), and the render thread drops an imported picture only in the
//! callback of `wgpu::Queue::on_submitted_work_done` registered after the
//! submit that sampled it (`Importer::hold_until_read`), which wgpu runs
//! once the GPU has executed that submit, not merely received it. So every
//! D3D12 read of a texture has finished on the GPU before the D3D11 copy
//! that overwrites it is even recorded: the order is made on the CPU, and no
//! D3D12-to-D3D11 signal (`add_signal_fence` and `ID3D11DeviceContext4::Wait`)
//! is needed. Its cost is a texture lent a little longer, until the next
//! poll or submit sees the GPU done; the pool's 24 textures cover that. The
//! other direction is the fence above: the render side samples a picture
//! only on the GPU after the decoder's copy into it. A surface drawn from
//! its download instead is read on the decoder's own device, which keeps
//! the order of its work, and is not held.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, hash_map};
use std::fmt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_POINTER, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS, D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE,
    ID3D12Device, ID3D12Fence, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

use super::{ImportError, ImportedPlanes};
use crate::renderer::display_path::AdapterLuid;
use crate::renderer::picture::PictureSize;

/// The most pool textures kept open on one device. A decoder's pool makes
/// at most 20 (`rdp::h264::media_foundation`), so three full pools stay
/// open at once; past that a texture is opened again when its pictures come
/// back, which costs time, not a picture.
const MAX_TEXTURES: usize = 64;

/// How long a fence's completed value may stay short of a value a submit
/// waits for, without moving, before the import steps in. A picture is
/// copied in well under 10 ms (the probe of task 8.1); two seconds without
/// progress means the decoder's device will not signal any more.
const STALL_AFTER: Duration = Duration::from_secs(2);

/// How long the import waits on the CPU for the decoder's own signal before
/// it sets the fence itself: at a stall, and when the layer's device goes.
const UNBLOCK_WAIT: Duration = Duration::from_secs(1);

/// A picture of the Windows decoder: a texture of its pool and the point of
/// the shared fence after which the decoder's copy into it is complete. Its
/// visible size is the surface's ([`crate::renderer::picture::DecoderSurface`]).
///
/// Dropping it drops its share of the pool texture, which the decoder's pool
/// holds too: the pool takes the texture back when the surface that carries
/// this handle is dropped (task 8.2), which the render thread does only
/// once the GPU is done with it (task 8.3).
#[derive(Debug)]
pub struct SharedNv12 {
    texture: Arc<SharedTexture>,
    ready: FencePoint,
}

impl SharedNv12 {
    pub fn new(texture: Arc<SharedTexture>, ready: FencePoint) -> Self {
        Self { texture, ready }
    }
}

/// A texture of the decoder's pool: NV12 with even sides, shared by an NT
/// handle that is closed when the last holder drops it. The import opens it
/// on wgpu's device once and recognises it again by its id.
///
/// The decoder copies the box of the texture's size: a picture with an odd
/// visible side gets the even side above it, whose last column or row holds
/// the decoder's padding, which the converter never reads (it reads the
/// visible size only).
#[derive(Debug)]
pub struct SharedTexture {
    handle: OwnedHandle,
    id: SharedId,
    size: PictureSize,
}

impl SharedTexture {
    /// The pool texture behind `handle`, of `size`; `None` when a side is
    /// odd or zero, which NV12 does not allow.
    pub fn new(handle: OwnedHandle, size: PictureSize) -> Option<Self> {
        let even = |side: u32| side > 0 && side.is_multiple_of(2);
        (even(size.width) && even(size.height)).then(|| Self {
            handle,
            id: SharedId::next(),
            size,
        })
    }
}

/// A fence shared by the decoder's D3D11 device and the layer's D3D12 device
/// (`ID3D11Device5::CreateFence` with `D3D11_FENCE_FLAG_SHARED`, then
/// `ID3D11Fence::CreateSharedHandle`), closed when the last holder drops it.
/// The import opens it once (as an `ID3D12Fence`) and recognises it again by
/// its id.
#[derive(Debug)]
pub struct SharedFence {
    handle: OwnedHandle,
    id: SharedId,
}

impl SharedFence {
    pub fn new(handle: OwnedHandle) -> Self {
        Self {
            handle,
            id: SharedId::next(),
        }
    }
}

/// A value of a shared fence: the decoder signals it after its copy, and the
/// layer's submit that samples the picture waits for it.
#[derive(Debug)]
pub struct FencePoint {
    fence: Arc<SharedFence>,
    value: u64,
}

impl FencePoint {
    pub fn new(fence: Arc<SharedFence>, value: u64) -> Self {
        Self { fence, value }
    }
}

/// What the decoder's tests read of a picture's handle (task 8.2).
#[cfg(test)]
impl SharedNv12 {
    pub(crate) fn ready(&self) -> &FencePoint {
        &self.ready
    }

    pub(crate) fn texture(&self) -> &Arc<SharedTexture> {
        &self.texture
    }
}

#[cfg(test)]
impl FencePoint {
    pub(crate) fn fence(&self) -> &SharedFence {
        &self.fence
    }

    pub(crate) fn value(&self) -> u64 {
        self.value
    }
}

#[cfg(test)]
impl SharedFence {
    pub(crate) fn handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
        std::os::windows::io::AsHandle::as_handle(&self.handle)
    }
}

/// Tells shared textures and fences apart for the life of the process, so an
/// import keeps what it opened and opens each once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SharedId(u64);

impl SharedId {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The LUID of `adapter`, a wgpu adapter on DX12, through which the Windows
/// decoder finds the same DXGI adapter (task 7.2; the probe of task 8.1 read
/// it the same way). `None` for an adapter of another backend, or when DXGI
/// does not describe it.
pub(in crate::renderer) fn adapter_luid(adapter: &wgpu::Adapter) -> Option<AdapterLuid> {
    // SAFETY: the guard is used only to read the DXGI adapter's description;
    // nothing is created, changed or destroyed through it, and it is dropped
    // at the end of this function, before the adapter.
    let hal = unsafe { adapter.as_hal::<wgpu::hal::api::Dx12>() }?;
    // SAFETY: `raw_adapter` is a live `IDXGIAdapter3`, which wgpu keeps for
    // the adapter's life; `GetDesc2` only fills a struct it returns.
    let description = unsafe { hal.raw_adapter().GetDesc2() }.ok()?;
    Some(AdapterLuid {
        low: description.AdapterLuid.LowPart,
        high: description.AdapterLuid.HighPart,
    })
}

/// What the import opened on one device: each pool texture as its two plane
/// views and each fence, by the decoder object's id (see the module's
/// notes). Used on the render thread only.
#[derive(Debug)]
pub struct Opened {
    textures: RefCell<Kept<SharedTexture, Planes>>,
    fences: RefCell<Kept<SharedFence, Fence>>,
    /// A texture refused once is refused for each of its pictures until the
    /// session's tap moves to planes: its reason is logged once.
    refusals: LogOnce,
}

impl Default for Opened {
    fn default() -> Self {
        Self {
            textures: RefCell::new(Kept::new(Bound::LeastRecentlyUsedPast(MAX_TEXTURES))),
            fences: RefCell::new(Kept::new(Bound::WhileAlive)),
            refusals: LogOnce::default(),
        }
    }
}

/// A warning logged the first time, at debug level after that.
#[derive(Debug, Default)]
struct LogOnce(Cell<bool>);

impl LogOnce {
    fn warn(&self, message: fmt::Arguments<'_>) {
        if self.0.replace(true) {
            log::debug!("{message}");
        } else {
            log::warn!("{message}");
        }
    }
}

/// A pool texture's planes as views of the texture wrapped once; each view
/// keeps the texture alive, and wgpu keeps it while a submit uses it.
#[derive(Debug, Clone)]
struct Planes {
    luma: wgpu::TextureView,
    chroma: wgpu::TextureView,
}

/// A decoder's fence opened on the layer's device, what the layer's submits
/// wait for on it (the guard of the module's notes), and the layer's device.
///
/// The rule for every raw D3D12 object kept outside wgpu: it holds wgpu's
/// device, and drops it after itself. wgpu-hal loads `d3d12.dll` at run time
/// and unloads it when its last device and instance are gone (the
/// `Arc<D3D12Lib>` they hold; wgpu-hal warns of this at its `Instance`); a
/// COM object released after that calls into an unloaded library. That is
/// how this fence, released after wgpu's device, ended the process with an
/// access violation (3 runs of 3 with the fields in the other order; none in
/// this order).
#[derive(Debug)]
struct Fence {
    raw: ID3D12Fence,
    /// The highest value a submit was made to wait for; 0 before any.
    waited: u64,
    /// The completed value last seen, and since when it has not moved.
    seen: (u64, Instant),
    /// The fence was set from the CPU after a wait did not end: the
    /// decoder's copies cannot be waited for any more.
    forced: bool,
    _device: wgpu::Device,
}

/// How a wait that did not end came to an end ([`Fence::unblock`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unblocked {
    /// The decoder's signal came while the CPU waited for it.
    Arrived,
    /// The fence was set from the CPU, with the result of that call.
    Forced(Result<(), String>),
}

impl Fence {
    fn new(raw: ID3D12Fence, device: &wgpu::Device) -> Self {
        let mut fence = Self {
            raw,
            waited: 0,
            seen: (0, Instant::now()),
            forced: false,
            _device: device.clone(),
        };
        fence.seen = (fence.completed(), Instant::now());
        fence
    }

    /// The value the GPU has reached on the fence.
    fn completed(&self) -> u64 {
        // SAFETY: reads the completed value of a live fence; no other effect.
        unsafe { self.raw.GetCompletedValue() }
    }

    /// Whether a picture of this fence may be waited for: not once the fence
    /// was forced, nor while it reads `u64::MAX`, the value D3D12 documents
    /// for a fence whose device was removed.
    fn check(&self) -> Result<(), ImportError> {
        if self.forced {
            return Err(ImportError::FenceStalled);
        }
        if self.completed() == u64::MAX {
            return Err(ImportError::DecoderRemoved);
        }
        Ok(())
    }

    /// A submit will wait for `value`.
    fn waiting_for(&mut self, value: u64, now: Instant) {
        let completed = self.completed();
        if completed >= self.waited {
            // Nothing outstanding until now: the clock starts here.
            self.seen = (completed, now);
        }
        self.waited = self.waited.max(value);
    }

    /// Whether the waits have ended or made progress lately; when they have
    /// stood still for [`STALL_AFTER`], they are ended ([`Self::unblock`]).
    fn watch(&mut self, now: Instant) -> Option<Unblocked> {
        if self.forced {
            return None;
        }
        let completed = self.completed();
        if completed >= self.waited || completed != self.seen.0 {
            self.seen = (completed, now);
            return None;
        }
        (now.duration_since(self.seen.1) >= STALL_AFTER).then(|| self.unblock())
    }

    /// Ends every wait of a submit on this fence: waits on the CPU up to
    /// [`UNBLOCK_WAIT`] for the decoder to reach the highest value waited
    /// for, then sets the fence to it from the CPU and marks it as forced.
    /// Nothing to do when the waits have ended already.
    fn unblock(&mut self) -> Unblocked {
        let target = self.waited;
        if self.completed() >= target {
            return Unblocked::Arrived;
        }
        let event = new_event();
        let registered = event.as_ref().is_some_and(|event| {
            // SAFETY: a live fence and a live event handle, which the fence
            // sets once it reaches `target`. The event stays open until the
            // fence has reached it (below), so the fence never sets a closed
            // handle, or one reused for something else.
            unsafe { self.raw.SetEventOnCompletion(target, raw_handle(event)) }.is_ok()
        });
        if let Some(event) = &event
            && registered
            && wait_for(event, UNBLOCK_WAIT)
        {
            return Unblocked::Arrived;
        }
        self.forced = true;
        // SAFETY: sets the value of a live fence from the CPU, which D3D12
        // allows on any fence; it releases the submits waiting for at most
        // `target`, and sets the event registered for `target`. The
        // decoder's own later signals are not waited for any more (`forced`).
        let forced = unsafe { self.raw.Signal(target) };
        if forced.is_err()
            && registered
            && let Some(event) = event
        {
            // The fence may still set the event some time: it stays open.
            std::mem::forget(event);
        }
        Unblocked::Forced(forced.map_err(|error| error.message().to_string()))
    }
}

/// A new auto-reset event, unsignalled and unnamed; `None` when none is
/// made.
fn new_event() -> Option<OwnedHandle> {
    // SAFETY: no preconditions; the handle returned is new.
    let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.ok()?;
    // SAFETY: a valid handle just made and owned by nothing else, which the
    // `OwnedHandle` closes.
    (!event.is_invalid()).then(|| unsafe { OwnedHandle::from_raw_handle(event.0) })
}

fn raw_handle(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// Whether `event` is set within `limit`.
fn wait_for(event: &OwnedHandle, limit: Duration) -> bool {
    let millis = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: waits at most `millis` for a live event handle.
    let waited = unsafe { WaitForSingleObject(raw_handle(event), millis) };
    waited == WAIT_OBJECT_0
}

impl Opened {
    /// The planes of `shared` as views on `device`, for a picture of
    /// `visible` size, and the next submit on `queue` made to wait for the
    /// decoder's copy into them. The texture and the fence are opened the
    /// first time and kept; the wait is staged after every check, so a
    /// failed import stages nothing.
    ///
    /// # Errors
    ///
    /// [`ImportError::NoNv12`] for a device made without NV12 textures;
    /// [`ImportError::NotDx12`] for a device or queue on another backend;
    /// [`ImportError::NotOpened`] when the texture or the fence does not
    /// open on the device (another adapter's, a handle of another kind);
    /// [`ImportError::WrongTexture`] when the handle opens as another
    /// texture than announced; [`ImportError::Refused`] when wgpu refuses
    /// the texture or its views; [`ImportError::TooSmall`] when the texture
    /// is smaller than the picture; [`ImportError::DecoderRemoved`] and
    /// [`ImportError::FenceStalled`] when the decoder's fence cannot be
    /// waited for ([`Fence::check`]).
    pub(super) fn import(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        shared: &SharedNv12,
        visible: PictureSize,
    ) -> Result<ImportedPlanes, ImportError> {
        if !device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
        {
            return Err(ImportError::NoNv12);
        }
        let texture = &shared.texture;
        let planes = self
            .textures
            .borrow_mut()
            .get_or_open(texture.id, texture, || {
                open_texture(device, texture, &self.refusals)
            })?
            .clone();
        let planes = ImportedPlanes::new(planes.luma, planes.chroma, visible)?;
        let fence = &shared.ready.fence;
        let mut fences = self.fences.borrow_mut();
        let opened_fence = fences.get_or_open(fence.id, fence, || open_fence(device, fence))?;
        opened_fence.check()?;
        wait_before_next_submit(queue, &opened_fence.raw, shared.ready.value)?;
        opened_fence.waiting_for(shared.ready.value, Instant::now());
        Ok(planes)
    }

    /// Forgets the textures and fences the decoder side dropped.
    pub(super) fn forget_gone(&self) {
        self.textures.borrow_mut().forget_gone();
        self.fences.borrow_mut().forget_gone();
    }

    /// Ends the waits of submits that have stood still for [`STALL_AFTER`]
    /// on a decoder's fence (the guard of the module's notes); every pass
    /// calls it. Logged once per fence, as it marks the fence as forced.
    pub(super) fn watch(&self) {
        let now = Instant::now();
        for fence in self.fences.borrow_mut().values_mut() {
            if let Some(unblocked) = fence.watch(now) {
                log_unblocked(&unblocked, fence.waited);
            }
        }
    }

    /// Ends every wait of a submit on a decoder's fence, waiting up to
    /// [`UNBLOCK_WAIT`] for each first: the layer's device goes, and
    /// dropping its queue waits for the GPU without a bound.
    pub(super) fn unblock_all(&self) {
        for fence in self.fences.borrow_mut().values_mut() {
            if fence.completed() < fence.waited {
                let unblocked = fence.unblock();
                log_unblocked(&unblocked, fence.waited);
            }
        }
    }

    /// How many textures and fences are open.
    #[cfg(test)]
    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.textures.borrow().len(), self.fences.borrow().len())
    }
}

/// What was opened from the decoder's shared objects of one kind, by their
/// id, each with its object held weakly, within `bound`.
#[derive(Debug)]
struct Kept<S, T> {
    entries: HashMap<SharedId, Entry<S, T>>,
    bound: Bound,
    /// Counts the lookups, to find the entry used longest ago.
    clock: u64,
}

/// How many entries a [`Kept`] keeps.
#[derive(Debug, Clone, Copy)]
enum Bound {
    /// At most this many: past it, the entry used longest ago is dropped.
    /// For textures, which wgpu keeps alive while a submit uses them.
    LeastRecentlyUsedPast(usize),
    /// Each for as long as its decoder object lives, never fewer. For
    /// fences, which wgpu does not know of: a submit may still wait for one
    /// while a picture that waits for it is held, and a fence lives as long
    /// as its decoder or one of its pictures, so this keeps one per decoder
    /// alive (at most 8, `rdp::h264::media_foundation`).
    WhileAlive,
}

#[derive(Debug)]
struct Entry<S, T> {
    shared: Weak<S>,
    opened: T,
    used: u64,
}

impl<S, T> Kept<S, T> {
    fn new(bound: Bound) -> Self {
        Self {
            entries: HashMap::new(),
            bound,
            clock: 0,
        }
    }

    /// What was opened for `shared`, whose id is `id`; opened by `open` the
    /// first time, and kept unless that failed. Before a new entry is opened,
    /// those whose object is gone are forgotten, and at the bound the one
    /// used longest ago too.
    fn get_or_open<E>(
        &mut self,
        id: SharedId,
        shared: &Arc<S>,
        open: impl FnOnce() -> Result<T, E>,
    ) -> Result<&mut T, E> {
        self.clock += 1;
        if !self.entries.contains_key(&id) {
            self.make_room();
        }
        let entry = match self.entries.entry(id) {
            hash_map::Entry::Occupied(found) => found.into_mut(),
            hash_map::Entry::Vacant(vacant) => vacant.insert(Entry {
                shared: Arc::downgrade(shared),
                opened: open()?,
                used: 0,
            }),
        };
        entry.used = self.clock;
        Ok(&mut entry.opened)
    }

    /// Forgets the entries whose object is gone, and at the bound the one
    /// used longest ago.
    fn make_room(&mut self) {
        self.forget_gone();
        if let Bound::LeastRecentlyUsedPast(max) = self.bound
            && self.entries.len() >= max
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id)
        {
            self.entries.remove(&oldest);
        }
    }

    /// Forgets the entries whose object is gone.
    fn forget_gone(&mut self) {
        self.entries
            .retain(|_, entry| entry.shared.strong_count() > 0);
    }

    /// What was opened, to look after.
    fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.values_mut().map(|entry| &mut entry.opened)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// A new reference to the `ID3D12Device` behind `device`.
fn raw_device(device: &wgpu::Device) -> Result<ID3D12Device, ImportError> {
    // SAFETY: the guard is used only to take a new reference to wgpu's
    // `ID3D12Device` (an `AddRef`); nothing is created, changed or destroyed
    // through it, and it is dropped before this returns, before the device.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(ImportError::NotDx12)?;
    Ok(hal.raw_device().clone())
}

/// The object behind the shared NT `handle`, opened on `device` as a `T`;
/// the HRESULT when it does not open.
fn open_shared<T: Interface>(device: &ID3D12Device, handle: &OwnedHandle) -> Result<T, i32> {
    let mut opened: Option<T> = None;
    // SAFETY: `handle` is a live NT handle, borrowed from its owner for the
    // call; `OpenSharedHandle` does not take it over (its owner closes it)
    // and writes a new reference to `opened`, a valid local, only on
    // success. The runtime checks the handle: one of another kind or of
    // another adapter's object is refused with an error (another adapter's
    // texture in the probe of task 8.1, a file's handle in this module's
    // tests), never used as a resource.
    unsafe { device.OpenSharedHandle(HANDLE(handle.as_raw_handle()), &raw mut opened) }
        .map_err(|error| error.code().0)?;
    opened.ok_or(E_POINTER.0)
}

/// The decoder's pool texture `texture` opened on `device`, checked and
/// wrapped as its plane views; a refusal is logged through `refusals`.
fn open_texture(
    device: &wgpu::Device,
    texture: &SharedTexture,
    refusals: &LogOnce,
) -> Result<Planes, ImportError> {
    let raw = raw_device(device)?;
    let resource: ID3D12Resource =
        open_shared(&raw, &texture.handle).map_err(|code| ImportError::NotOpened {
            what: "texture",
            code,
        })?;
    // SAFETY: reads the description of a live resource into a value it
    // returns.
    let description = unsafe { resource.GetDesc() };
    if !is_shared_nv12(&description, texture.size) {
        refusals.warn(format_args!(
            "Native layer: a decoder's texture opened as dimension {}, {}x{}, {} layers, {} \
             mips, {} samples, format {}, flags {:#x}; expected a {}x{} NV12 texture with \
             simultaneous access that shaders may read",
            description.Dimension.0,
            description.Width,
            description.Height,
            description.DepthOrArraySize,
            description.MipLevels,
            description.SampleDesc.Count,
            description.Format.0,
            description.Flags.0,
            texture.size.width,
            texture.size.height,
        ));
        return Err(ImportError::WrongTexture { size: texture.size });
    }
    wrap(device, resource, texture.size, refusals)
}

/// Whether `description` is a texture the import may wrap as the decoder's
/// NV12 picture of `size`: 2D, NV12, exactly `size`, one layer, one mip, one
/// sample, shaders allowed to read it (no `DENY_SHADER_RESOURCE`, which
/// wgpu's `TEXTURE_BINDING` needs), and shareable between queues and devices
/// (simultaneous access, which makes `UNINITIALIZED`, `COMMON` on DX12, its
/// state between command lists).
fn is_shared_nv12(description: &D3D12_RESOURCE_DESC, size: PictureSize) -> bool {
    description.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && description.Format == DXGI_FORMAT_NV12
        && description.Width == u64::from(size.width)
        && description.Height == size.height
        && description.DepthOrArraySize == 1
        && description.MipLevels == 1
        && description.SampleDesc.Count == 1
        && description
            .Flags
            .contains(D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS)
        && !description
            .Flags
            .contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
}

/// `resource`, the decoder's NV12 texture of `size` opened on `device` and
/// checked ([`is_shared_nv12`]), as a wgpu texture and its plane views; a
/// refusal is logged through `refusals`.
fn wrap(
    device: &wgpu::Device,
    resource: ID3D12Resource,
    size: PictureSize,
    refusals: &LogOnce,
) -> Result<Planes, ImportError> {
    let extent = wgpu::Extent3d {
        width: size.width,
        height: size.height,
        depth_or_array_layers: 1,
    };
    // SAFETY: `resource` is a 2D NV12 texture of exactly `extent`, one layer,
    // one mip level and one sample (`is_shared_nv12`); no drop callback.
    let hal_texture = unsafe {
        wgpu::hal::dx12::Device::texture_from_raw(
            resource,
            wgpu::TextureFormat::NV12,
            wgpu::TextureDimension::D2,
            extent,
            1,
            1,
            None,
        )
    };
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    // SAFETY: the texture was opened on this device's own `ID3D12Device`
    // (`raw_device`) and matches the descriptor below, `TEXTURE_BINDING`
    // included: shaders may read it (`is_shared_nv12`). Its
    // contents are defined: the decoder copied a picture into the whole
    // texture before the fence point every sampling submit waits for, so
    // `cleared: true` exposes no undefined memory. `UNINITIALIZED` claims no
    // driver state; on DX12 it is `COMMON`, the state of a simultaneous-access
    // resource between command lists, which this one is (checked).
    let texture = unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("decoder-nv12"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::NV12,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            },
            wgpu::TextureUses::UNINITIALIZED,
            true,
        )
    };
    let plane = |label, format, aspect| {
        texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some(label),
            format: Some(format),
            aspect,
            ..Default::default()
        })
    };
    let luma = plane(
        "decoder-luma",
        wgpu::TextureFormat::R8Unorm,
        wgpu::TextureAspect::Plane0,
    );
    let chroma = plane(
        "decoder-chroma",
        wgpu::TextureFormat::Rg8Unorm,
        wgpu::TextureAspect::Plane1,
    );
    // Errors are captured as they happen; the future is ready at once.
    if let Some(error) = pollster::block_on(scope.pop()) {
        refusals.warn(format_args!(
            "Native layer: wgpu refused a decoder's texture: {error}"
        ));
        return Err(ImportError::Refused);
    }
    Ok(Planes { luma, chroma })
}

/// The decoder's shared fence `fence` opened on `device`.
fn open_fence(device: &wgpu::Device, fence: &SharedFence) -> Result<Fence, ImportError> {
    let raw = raw_device(device)?;
    let opened = open_shared(&raw, &fence.handle).map_err(|code| ImportError::NotOpened {
        what: "fence",
        code,
    })?;
    Ok(Fence::new(opened, device))
}

/// Makes the next submit on `queue` wait on the GPU until `fence` reaches
/// `value` (`add_wait_fence`; its limits are in the module's notes). The
/// hal queue keeps its own reference to the fence until that submit.
fn wait_before_next_submit(
    queue: &wgpu::Queue,
    fence: &ID3D12Fence,
    value: u64,
) -> Result<(), ImportError> {
    // SAFETY: the guard is used only to stage a wait for the queue's next
    // submit, a safe call of the hal queue; nothing is created, changed or
    // destroyed through it, and it is dropped before this returns.
    let hal = unsafe { queue.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(ImportError::NotDx12)?;
    hal.add_wait_fence(fence.clone(), value);
    Ok(())
}

/// Logs how the waits of submits for `value` on a decoder's fence ended
/// after they stood still; a fence is forced at most once.
fn log_unblocked(unblocked: &Unblocked, value: u64) {
    match unblocked {
        Unblocked::Arrived => {
            log::info!("Native layer: a decoder's fence reached {value} late; the GPU goes on")
        }
        Unblocked::Forced(Ok(())) => log::warn!(
            "Native layer: a decoder's fence did not reach {value}; it was set from the CPU so \
             the GPU goes on (the picture may show stale pixels until the host draws it again, \
             and this decoder's pictures are not imported any more)"
        ),
        Unblocked::Forced(Err(why)) => log::error!(
            "Native layer: a decoder's fence did not reach {value}, and setting it from the CPU \
             failed ({why}): the layer's GPU work may wait for ever"
        ),
    }
}

/// A handle for tests whose texture and fence handles are NT handles of a
/// file: it opens on no device.
#[cfg(test)]
pub(crate) fn test_handle() -> crate::renderer::picture::SurfaceHandle {
    let texture = SharedTexture::new(
        test_nt_handle(),
        PictureSize {
            width: 18,
            height: 14,
        },
    )
    .expect("even sides");
    let fence = Arc::new(SharedFence::new(test_nt_handle()));
    crate::renderer::picture::SurfaceHandle::SharedNv12(SharedNv12::new(
        Arc::new(texture),
        FencePoint::new(fence, 7),
    ))
}

/// A handle of `shared`'s texture whose picture waits for `later` more than
/// `shared`'s value of the same fence: a value the decoder has not
/// signalled, as a decoder whose device was removed leaves it.
#[cfg(test)]
pub(crate) fn delayed(shared: &SharedNv12, later: u64) -> crate::renderer::picture::SurfaceHandle {
    crate::renderer::picture::SurfaceHandle::SharedNv12(SharedNv12::new(
        Arc::clone(&shared.texture),
        FencePoint::new(Arc::clone(&shared.ready.fence), shared.ready.value + later),
    ))
}

/// The time the import waits before it ends a GPU wait that stands still,
/// and then on the CPU, for tests.
#[cfg(test)]
pub(crate) const UNBLOCKED_AFTER: (Duration, Duration) = (STALL_AFTER, UNBLOCK_WAIT);

/// An NT handle owned by the test: the test executable opened as a file.
#[cfg(test)]
fn test_nt_handle() -> OwnedHandle {
    let exe = std::env::current_exe().expect("the test executable");
    OwnedHandle::from(std::fs::File::open(exe).expect("the test executable opens"))
}

#[cfg(test)]
mod tests;

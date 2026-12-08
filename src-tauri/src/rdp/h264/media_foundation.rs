//! The Windows hardware H.264 decoder (spec rdp-h264-zero-copy, step 2,
//! task 8.2): the system's Media Foundation decoder on a D3D11 device of the
//! render adapter, its pictures copied on the GPU into a pool of shareable
//! NV12 textures. The recipe is the probe's of task 8.1
//! (`probes/windows-mf-h264/results-2026-12-07.md`, "For 8.2 and 8.3", the
//! D3D11 route): the device on the adapter whose LUID the layer published,
//! with video support and multithread protection; Microsoft's synchronous
//! decoder MFT in low-latency mode, read back and refused otherwise; per
//! access unit one `ProcessInput`, then `ProcessOutput` until it wants more
//! input, following stream changes; each picture copied (both planes, one
//! `CopySubresourceRegion`) into a pool texture, the shared fence signalled
//! and the work flushed, and the decoder's sample released at once. The
//! decoder's own surfaces are never shared (opening them removed wgpu's
//! device in the probe).
//!
//! Not available ([`Unavailable`]; the search then goes on to today's
//! decoder, requirements 3.4 and 5.1): no adapter or one without a LUID;
//! [`MAX_DECODERS`] decoders alive already ("none free"); no Media
//! Foundation (`mfplat.dll` is loaded at run time, so a Windows without it
//! still starts the app); the adapter gone;
//! no D3D11 device with video support on it (the software adapter refuses
//! one); no DXVA H.264 profile writing NV12; no NV12 sharing; no decoder
//! MFT, an asynchronous one, low latency not reading back as on, the device
//! refused, or another setup step failing. Each is a value with a text for
//! the log; nothing panics, and what was made is released on the way out.
//! A decoder that is made but gives no picture for an access unit (the probe
//! saw that from a 14th decoder in one process) fails that access unit with
//! a `DecoderError`, never silently.
//!
//! Threads and COM: the search makes the decoder inside the async
//! connection function on a tokio worker; the session's task decodes, on
//! whichever worker it runs; surfaces download on the render thread and the
//! session's task and are dropped on the render thread. COM's multithreaded
//! apartment serves them all: `com::start` keeps it for the process's life
//! (`CoIncrementMTAUsage`, with `MFStartup` once), so no thread initialises
//! COM for the decoder and nothing is balanced per thread; the decoder
//! refuses to be made or used on a thread of a single-threaded apartment.
//! Making it costs a D3D11 device and the MFT's setup on that worker. The
//! first picture of a decoder costs 40 to 100 ms at 1080p (the probe): about
//! 10 to 30 ms in the first `decode` on the session's task, the rest where
//! the picture is first read, the render thread's download today.
//!
//! The pool (`pool`): one per picture size, growing to `pool::MAX_TEXTURES`;
//! a texture goes back when its surface is dropped. A full pool, or one that
//! cannot grow, never blocks and never fails the stream: that picture is
//! handed over as planes, downloaded from the decoder's own texture. A
//! resolution change starts a new pool; the old one dies with its last
//! surface.
//!
//! The reverse direction: a dropped surface means its texture can be
//! written again. A picture drawn from its download is read on the D3D11
//! device, which keeps the order of its own work. One the layer imports
//! (task 8.3) is sampled on the layer's D3D12 device, and the layer keeps it
//! alive until `wgpu::Queue::on_submitted_work_done` reports that the
//! submit that sampled it is done, also when the device is lost or the
//! layer ends (`renderer::import::Importer`; the argument is in
//! `renderer::import::dx12`): so the pool needs no fence of its own. (The
//! other option, a second shared fence signalled by the reading submit and
//! waited for here before the next copy, would need every release to signal
//! it, imported or not.)
//!
//! Planes: after [`PictureDecoder::use_planes`] the decoder downloads every
//! picture itself, from its own texture through a staging texture, and
//! hands over `Picture::Planes`; that stays so across `reset`, which flushes
//! the MFT (the host starts again with an IDR picture). Planes are NV12 in
//! MS-RDPEGFX's full-range BT.709, the matrix upstream converts AVC420 with:
//! the decoder's samples equal Cisco's bit for bit (the probe, and the
//! stream test here), so they mean what Cisco's mean.
//!
//! AVC444 (task 4.2): the two views of an update are one H.264 stream whose
//! pictures alternate, main and auxiliary (MS-RDPEGFX 2.2.4.5; upstream's
//! `decode_avc444` and FreeRDP decode both with one decoder, so a P picture
//! of one view may refer to one of the other), so this one decoder decodes
//! both, main first, as it decodes AVC420. In low-latency mode it gives one
//! picture per access unit for such a stream too, equal to Cisco's
//! (`tests::avc444`, on streams made with Cisco's encoder from a 4:4:4
//! picture split by upstream's own `Yuv444Frame::split`). Each view's
//! picture has the visible size of its stream, as Cisco's (the minimum
//! display aperture), which the 4:4:4 picture's last macroblock row depends
//! on.
//!
//! All `unsafe` of the decoder is in this module's files, behind safe
//! functions, each block with its `// SAFETY:` comment.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ironrdp_egfx::decode::{DecoderError, DecoderResult};

use crate::rdp::h264::hardware::NotAvailable;
use crate::rdp::h264::picture::{PictureDecoder, PictureOutput};
use crate::renderer::display_path::{AdapterLuid, RenderAdapter};
use crate::renderer::import::dx12::FencePoint;
use crate::renderer::picture::{Picture, PictureSize};

use com::{Apartment, Failure};
use d3d11::{Device, Fence};
use pool::{Leased, Pool, Surface};
use transform::{Decoded, FRAME_TIME, Transform};

mod com;
mod d3d11;
mod mfplat;
mod pool;
mod transform;

#[cfg(test)]
pub(crate) mod avc444_streams;
#[cfg(test)]
mod avc444_tests;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

/// Hardware decoders alive at once in the process; one more is "none free".
/// Each holds a D3D11 device and the GPU's decoder surfaces. The probe made
/// 64 at once in a fresh process, but after about a hundred made and
/// released in one process the 14th gave no picture; 8 sessions decoding on
/// the GPU at once is the provisional limit until task 8.4 measures more.
const MAX_DECODERS: usize = 8;

/// The seats of the process's decoders.
static SEATS: Seats = Seats::new(MAX_DECODERS);

/// The hook of the decoder search (task 7.2): the system's H.264 decoder on
/// the DXGI adapter that `adapter`'s LUID names, the one the layer renders
/// with, handing over pictures as surfaces of that adapter.
///
/// # Errors
///
/// "Not available", with the reason ([`Unavailable`]).
pub fn hardware_decoder(adapter: RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable> {
    let luid = match adapter {
        RenderAdapter::NotYet => return Err(Unavailable::NoAdapter.into()),
        RenderAdapter::Unnamed => return Err(Unavailable::UnnamedAdapter.into()),
        RenderAdapter::Luid(luid) => luid,
    };
    Ok(Box::new(Decoder::new(luid)?))
}

/// Why the Windows decoder was not made for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The layer has no device yet, so no adapter is known.
    NoAdapter,
    /// The layer's adapter has no LUID the decoder could find it by.
    UnnamedAdapter,
    /// [`MAX_DECODERS`] decoders are in use.
    NoneFree,
    /// The connection runs on a thread of a single-threaded COM apartment.
    Apartment,
    /// Media Foundation is not installed: its library, `mfplat.dll`, is
    /// absent on Windows N without the Media Feature Pack and on Windows
    /// Server without Media Foundation.
    NoMediaFoundation(Failure),
    /// COM's multithreaded apartment or Media Foundation did not start.
    Startup(Failure),
    /// The adapter is not there any more.
    AdapterGone(Failure),
    /// The adapter makes no D3D11 device with video support: the software
    /// adapter (Microsoft Basic Render Driver) refuses one.
    NoVideoDevice(Failure),
    /// The adapter's video decoder has no H.264 profile that writes NV12.
    NoH264Profile,
    /// The adapter cannot share NV12 textures with another device.
    NoSharedNv12,
    /// The system has no H.264 decoder MFT.
    NoDecoder(Failure),
    /// The decoder MFT is asynchronous; only the synchronous one is driven.
    Asynchronous,
    /// Low latency did not read back as on: without it the decoder holds
    /// pictures back.
    LowLatency,
    /// The decoder refused the D3D11 device.
    DeviceRefused(Failure),
    /// The decoder would decode in main memory, not on the GPU.
    NotAccelerated,
    /// Another step of the setup failed.
    Setup(Failure),
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAdapter => f.write_str("the native layer has no GPU device yet"),
            Self::UnnamedAdapter => f.write_str("the render adapter's LUID is not known"),
            Self::NoneFree => write!(
                f,
                "{MAX_DECODERS} hardware H.264 decoders are in use already"
            ),
            Self::Apartment => f.write_str(
                "the connection runs in a single-threaded COM apartment, which the decoder \
                 is not used from",
            ),
            Self::NoMediaFoundation(failure) => {
                write!(f, "Media Foundation is not installed: {failure}")
            }
            Self::Startup(failure) => write!(f, "Media Foundation did not start: {failure}"),
            Self::AdapterGone(failure) => write!(f, "the render adapter is gone: {failure}"),
            Self::NoVideoDevice(failure) => {
                write!(f, "the render adapter has no video device: {failure}")
            }
            Self::NoH264Profile => {
                f.write_str("the render adapter has no hardware H.264 decoder that writes NV12")
            }
            Self::NoSharedNv12 => f.write_str("the render adapter cannot share NV12 textures"),
            Self::NoDecoder(failure) => {
                write!(f, "the system's H.264 decoder is not there: {failure}")
            }
            Self::Asynchronous => f.write_str("the system's H.264 decoder is asynchronous"),
            Self::LowLatency => {
                f.write_str("the system's H.264 decoder did not take low-latency mode")
            }
            Self::DeviceRefused(failure) => {
                write!(
                    f,
                    "the system's H.264 decoder refused the device: {failure}"
                )
            }
            Self::NotAccelerated => {
                f.write_str("the system's H.264 decoder would not decode on the GPU")
            }
            Self::Setup(failure) => {
                write!(
                    f,
                    "the hardware H.264 decoder could not be set up: {failure}"
                )
            }
        }
    }
}

impl From<Unavailable> for NotAvailable {
    fn from(why: Unavailable) -> Self {
        Self::MediaFoundation(why)
    }
}

/// The system's H.264 decoder on the render adapter, as the graphics tap
/// drives it.
pub struct Decoder {
    name: String,
    transform: Transform,
    device: Arc<Device>,
    fence: Fence,
    /// The pool for the current picture size; `None` before the first
    /// picture and once the decoder hands over planes.
    pool: Option<Arc<Pool>>,
    output: PictureOutput,
    /// The sample time of the next access unit.
    next_time: i64,
    /// Pictures handed over as planes because the pool was full or could
    /// not grow.
    pool_misses: PoolMisses,
    _seat: Seat,
}

impl Decoder {
    /// The decoder on the adapter `luid` names.
    ///
    /// # Errors
    ///
    /// Why it is not available ([`Unavailable`]).
    fn new(luid: AdapterLuid) -> Result<Self, Unavailable> {
        let seat = SEATS.take().ok_or(Unavailable::NoneFree)?;
        com::start()?;
        if com::apartment() != Apartment::Multithreaded {
            return Err(Unavailable::Apartment);
        }
        let device = Arc::new(Device::on_adapter(luid)?);
        let fence = device.fence().map_err(Unavailable::Setup)?;
        let transform = Transform::new(&device)?;
        let name = format!(
            "{} (hardware, {})",
            transform::friendly_name(),
            device.adapter_name()
        );
        Ok(Self {
            name,
            transform,
            device,
            fence,
            pool: None,
            output: PictureOutput::Surfaces,
            next_time: 0,
            pool_misses: PoolMisses::default(),
            _seat: seat,
        })
    }

    /// The textures the current pool made and how many are lent out.
    #[cfg(test)]
    pub(crate) fn pool_counts(&self) -> Option<(usize, usize)> {
        self.pool.as_ref().map(|pool| pool.counts())
    }
}

impl PictureDecoder for Decoder {
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture> {
        if com::apartment() != Apartment::Multithreaded {
            return Err(DecoderError::msg(
                "the hardware H.264 decoder is not used outside COM's multithreaded apartment",
            ));
        }
        let time = self.next_time;
        self.next_time = time.saturating_add(FRAME_TIME);
        let Self {
            transform,
            device,
            fence,
            pool,
            output,
            pool_misses,
            ..
        } = self;
        let output = *output;
        transform.decode(access_unit, time, |decoded| match output {
            PictureOutput::Planes => planes(device, decoded),
            PictureOutput::Surfaces => surface(device, fence, pool, pool_misses, decoded),
        })
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn output(&self) -> PictureOutput {
        self.output
    }

    /// Planes from now on, for good: each picture downloaded here. The pool
    /// goes once the surfaces handed over are dropped.
    fn use_planes(&mut self) -> PictureOutput {
        self.output = PictureOutput::Planes;
        self.pool = None;
        PictureOutput::Planes
    }

    /// The decoder was set up when it was made.
    fn wait_until_ready(&mut self) -> bool {
        true
    }

    /// Flushes the MFT: it drops its references and decodes again from the
    /// next IDR picture. The output stays as it is (planes stay planes).
    ///
    /// The trait gives no way to report a failure. On a thread outside COM's
    /// multithreaded apartment the MFT is not called (that would break what
    /// the transform's `Send` rests on): the flush is skipped and logged, and
    /// the next `decode` on such a thread fails anyway.
    fn reset(&mut self) {
        if com::apartment() != Apartment::Multithreaded {
            log::warn!(
                "The hardware H.264 decoder was reset outside COM's multithreaded apartment; \
                 not flushed"
            );
            return;
        }
        self.transform.flush();
    }
}

/// `decoded` copied into a texture of the pool for its size, handed over as
/// a surface; as planes when the pool is full or cannot grow.
fn surface(
    device: &Arc<Device>,
    fence: &mut Fence,
    pool: &mut Option<Arc<Pool>>,
    pool_misses: &mut PoolMisses,
    decoded: &Decoded,
) -> DecoderResult<Picture> {
    let visible = within_16_bits(decoded.area().visible)?;
    let current = pool
        .take()
        .filter(|pool| pool.visible() == visible)
        .unwrap_or_else(|| Arc::new(Pool::new(Arc::clone(device), visible)));
    let leased = current.lease();
    *pool = Some(current);
    let lease = match leased {
        Leased::Lease(lease) => lease,
        Leased::Full => {
            pool_misses.full();
            return planes(device, decoded);
        }
        Leased::Failed(failure) => {
            pool_misses.failed(failure);
            return planes(device, decoded);
        }
        Leased::Paused => {
            pool_misses.paused();
            return planes(device, decoded);
        }
    };
    device
        .copy(
            lease.texture(),
            decoded.texture(),
            decoded.slice(),
            decoded.area(),
        )
        .map_err(|failure| DecoderError::new("the copy of the picture", failure))?;
    let value = device
        .signal_and_flush(fence)
        .map_err(|failure| DecoderError::new("the fence after the copy", failure))?;
    let ready = FencePoint::new(fence.shared(), value);
    Ok(Picture::Surface(Box::new(Surface::new(
        lease, ready, visible,
    ))))
}

/// The pictures a decoder handed over as planes for want of a pool texture,
/// per cause, each logged the 1st, 2nd, 4th, 8th… time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PoolMisses {
    /// Every texture lent and the pool at its cap.
    full: u64,
    /// Making a texture failed (then the pool rests, `pool::RETRY_AFTER`).
    failed: u64,
    /// The pool rested after a failure.
    paused: u64,
}

impl PoolMisses {
    fn full(&mut self) {
        self.full += 1;
        if self.full.is_power_of_two() {
            log::warn!(
                "Hardware H.264 decoder: all {} pool textures are in use; a picture goes as \
                 planes ({} so far)",
                pool::MAX_TEXTURES,
                self.full
            );
        }
    }

    fn failed(&mut self, failure: Failure) {
        self.failed += 1;
        if self.failed.is_power_of_two() {
            log::warn!(
                "Hardware H.264 decoder: no new pool texture ({failure}); the picture goes as \
                 planes, and the next {} pictures without a free texture too ({} failures so \
                 far)",
                pool::RETRY_AFTER,
                self.failed
            );
        }
    }

    fn paused(&mut self) {
        self.paused += 1;
        if self.paused.is_power_of_two() {
            log::warn!(
                "Hardware H.264 decoder: the pool does not try a new texture yet after a \
                 failure; a picture goes as planes ({} so far)",
                self.paused
            );
        }
    }
}

/// `decoded` downloaded from the decoder's own texture.
fn planes(device: &Device, decoded: &Decoded) -> DecoderResult<Picture> {
    within_16_bits(decoded.area().visible)?;
    device
        .download(decoded.texture(), decoded.slice(), decoded.area())
        .map(Picture::Planes)
        .map_err(|failure| DecoderError::new("the picture in main memory", failure))
}

/// `size` when both sides fit 16 bits, as MS-RDPEGFX's surfaces and
/// upstream's frames do.
fn within_16_bits(size: PictureSize) -> DecoderResult<PictureSize> {
    let fits = |side: u32| u16::try_from(side).is_ok();
    if fits(size.width) && fits(size.height) {
        Ok(size)
    } else {
        Err(DecoderError::msg("picture larger than 65535 pixels"))
    }
}

/// A count of decoders alive, up to a maximum.
#[derive(Debug)]
struct Seats {
    taken: AtomicUsize,
    max: usize,
}

impl Seats {
    const fn new(max: usize) -> Self {
        Self {
            taken: AtomicUsize::new(0),
            max,
        }
    }

    /// A seat, while fewer than the maximum are taken.
    fn take(&'static self) -> Option<Seat> {
        self.taken
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                (taken < self.max).then_some(taken + 1)
            })
            .ok()
            .map(|_| Seat(self))
    }

    #[cfg(test)]
    fn taken(&self) -> usize {
        self.taken.load(Ordering::Acquire)
    }
}

/// A decoder's seat; free again when dropped.
#[derive(Debug)]
struct Seat(&'static Seats);

impl Drop for Seat {
    fn drop(&mut self) {
        self.0.taken.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How many hardware decoders are alive in the process.
#[cfg(test)]
pub(crate) fn live_decoders() -> usize {
    SEATS.taken()
}

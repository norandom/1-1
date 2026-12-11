//! H.264 with VA-API through GStreamer on Linux (spec rdp-terminal-graphics,
//! requirement 6; task 10), moved from the spike `spike/h264-hw-decode`
//! (`probes/gst-h264-decode`).
//!
//! One pipeline per connection, `appsrc ! h264parse ! vah264dec ! appsink`,
//! in one of two output modes. Both push one access unit per call and wait
//! for that call's own picture, because AVC444 pairs its two views by call
//! order; the SPS rewrite in `sps` is what makes `vah264dec` return it at
//! once instead of holding it back (requirement 6.2).
//!
//! The read-back mode copies the pictures to system memory as upstream's
//! `H264Decoder` wants them. The surfaces mode (spec rdp-h264-zero-copy,
//! step 2, task 10.1) asks the appsink for the pictures as DMA-BUF instead
//! and hands each one over as a surface that keeps its buffer alive, with
//! a download for the paths that need planes; behind the hardware hook of
//! the decoder search, made where the DMA-BUF caps parse and the pipeline
//! starts, otherwise the read-back decoder as before ("the existing mode":
//! an older GStreamer cannot parse the caps).
//!
//! GStreamer is opened at run time (`ffi`), never linked: without it, or
//! without the `va` plugin or a device that decodes H.264, a connection gets
//! Cisco's decoder or none, and never fails for it (requirements 6.3, 6.4).

mod ffi;
mod sps;

use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{avc_to_annex_b_into, is_avc_format};

use crate::rdp::h264::connection::ReadyDecoder;
use crate::rdp::h264::hardware::NotAvailable;
use crate::rdp::h264::picture::{PictureDecoder, PictureOutput, PlanesDecoder};
use crate::renderer::display_path::RenderAdapter;
use crate::renderer::import::vulkan::{DmaBufNv12, DmaBufPlane};
use crate::renderer::picture::{DecoderSurface, Picture, PictureError, PictureSize, SurfaceHandle};
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};

/// The decoder's name in the session details (requirement 6.3).
pub const DECODER_NAME: &str = "VA-API (GStreamer vah264dec)";

/// The surfaces mode's decoder, as the session details name it (task 10.1).
pub const SURFACES_NAME: &str = "VA-API (GStreamer vah264dec, DMA-BUF)";

/// The `va` plugin's H.264 decoder for the first VA-API device. The legacy
/// `vaapih264dec` was not bit-exact in the spike and is not used.
const ELEMENT: &str = "vah264dec";

/// The caps the surfaces mode asks the appsink for: the decoder's pictures
/// as DMA-BUF, their layout a DRM format. `DMA_DRM` needs GStreamer 1.24;
/// an older one cannot parse the caps and the hook makes the read-back
/// decoder instead.
const DMABUF_CAPS: &str = "video/x-raw(memory:DMABuf),format=DMA_DRM";

/// The caps of the read-back mode's appsink.
const MEMORY_CAPS: &str = "video/x-raw,format={NV12,I420}";

/// The first picture also waits for the decoder to set up its surfaces.
const FIRST_PICTURE: Duration = Duration::from_secs(5);
/// The spike's slowest picture took 46 ms (4K); this is a stalled decoder.
const PICTURE: Duration = Duration::from_secs(1);
/// Timestamps only need to increase; 60 fps spacing, as in the spike.
const FRAME_NANOS: u64 = 16_666_667;

/// Why the VA-API decoder is not used for a connection. Logged; the session
/// details then show Cisco's decoder or Cisco's reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    /// `libgstreamer-1.0` or `libgstapp-1.0` did not open.
    NotInstalled(String),
    /// `gst_init_check` failed.
    InitFailed(String),
    /// No `vah264dec`: the `va` plugin is missing or found no device that
    /// decodes H.264.
    NoDecoder,
    /// The pipeline did not build or start (no `h264parse`, the device did
    /// not open, the caps did not parse).
    StartFailed(String),
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled(reason) => write!(f, "GStreamer not installed ({reason})"),
            Self::InitFailed(reason) => write!(f, "GStreamer did not initialise ({reason})"),
            Self::NoDecoder => write!(
                f,
                "no {ELEMENT}: GStreamer's va plugin is missing or no VA-API device decodes H.264"
            ),
            Self::StartFailed(reason) => {
                write!(f, "the {ELEMENT} pipeline did not start: {reason}")
            }
        }
    }
}

/// Why the hardware hook of the decoder search made no decoder for a
/// connection, as the search logs it and the session details show it (task
/// 10.1): the coarse reason; the detail of [`Unavailable`] (which library
/// did not open, why a pipeline did not start) the hook logs before it
/// answers, and the read-back decoder spares a connection most of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotMade {
    /// The layer has no GPU device yet, so no adapter is known (as on
    /// macOS: the `va` plugin picks the VA-API device itself, but a
    /// layer that renders nothing can name none).
    NoAdapter,
    /// GStreamer did not open or initialise.
    NotInstalled,
    /// No `vah264dec`: the `va` plugin is missing or found no device that
    /// decodes H.264.
    NoDecoder,
    /// Neither the DMA-BUF pipeline nor the read-back one started.
    StartFailed,
}

impl From<Unavailable> for NotMade {
    fn from(why: Unavailable) -> Self {
        match why {
            Unavailable::NotInstalled(_) | Unavailable::InitFailed(_) => Self::NotInstalled,
            Unavailable::NoDecoder => Self::NoDecoder,
            Unavailable::StartFailed(_) => Self::StartFailed,
        }
    }
}
impl fmt::Display for NotMade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAdapter => f.write_str("the native layer has no GPU device yet"),
            Self::NotInstalled => f.write_str("GStreamer did not open or initialise"),
            Self::NoDecoder => Unavailable::NoDecoder.fmt(f),
            Self::StartFailed => write!(f, "no {ELEMENT} pipeline started"),
        }
    }
}

/// A started VA-API decoder for one connection. GStreamer is opened and
/// initialised once per process; a failure is kept, so installing it takes
/// a restart, as for its plugins, which GStreamer registers at start.
pub fn vaapi_decoder() -> Result<ReadyDecoder, Unavailable> {
    let started = Instant::now();
    let decoder = VaapiDecoder::start(gst()?, ELEMENT)?;
    log::info!(
        "VA-API decoder started in {} ms",
        started.elapsed().as_millis()
    );
    Ok(ReadyDecoder {
        name: DECODER_NAME.to_owned(),
        decoder: Box::new(decoder),
    })
}

/// The hook of the decoder search for step 2 of spec rdp-h264-zero-copy
/// (task 7.2): the VA-API decoder in its surfaces mode, its DMA-BUF
/// pictures for the layer's Vulkan device to import (task 10.2). The
/// adapter is not named: `RenderAdapter::Unnamed`, because wgpu does not
/// name the layer's device on Linux and the `va` plugin picks the VA-API
/// device itself; a layer without a device gets none (the pictures of a
/// device the layer cannot import are its fallback, requirement 3.5). An
/// answer that names another adapter is a build this hook does not know.
///
/// # Errors
///
/// "Not available", with the coarse reason ([`NotMade`]): no layer device,
/// no GStreamer, no `va` plugin, no device that decodes H.264. Where the
/// DMA-BUF caps do not parse or the pipeline does not start, the read-back
/// decoder is made instead and yields planes as before
/// ([`decoder_with_caps`]).
pub fn hardware_decoder(adapter: RenderAdapter) -> Result<Box<dyn PictureDecoder>, NotAvailable> {
    if !matches!(adapter, RenderAdapter::Unnamed) {
        return Err(NotAvailable::Vaapi(NotMade::NoAdapter));
    }
    let gst = match gst() {
        Ok(gst) => gst,
        Err(why) => {
            log::warn!("no VA-API decoder for the layer: {why}");
            return Err(NotAvailable::Vaapi(NotMade::from(why)));
        }
    };
    decoder_with_caps(gst, DMABUF_CAPS)
}

/// The decoder of the surfaces mode, `Err` as [`hardware_decoder`] answers
/// it: that one when the pipeline of the caps starts, otherwise the
/// read-back decoder wrapped as a decoder of planes ("the existing mode";
/// an older GStreamer cannot parse the caps, a device cannot open them).
fn decoder_with_caps(
    gst: &'static ffi::Gst,
    caps: &str,
) -> Result<Box<dyn PictureDecoder>, NotAvailable> {
    match VaapiSurfaces::start(gst, ELEMENT, caps) {
        Ok(decoder) => Ok(Box::new(decoder)),
        Err(Unavailable::StartFailed(reason)) => {
            log::info!(
                "{ELEMENT} gave no DMA-BUF ({reason}); the pictures are read back as before"
            );
            let read_back = VaapiDecoder::start(gst, ELEMENT).map_err(|why| {
                log::warn!("the read-back {ELEMENT} did not start either: {why}");
                NotAvailable::Vaapi(NotMade::from(why))
            })?;
            let ready = ReadyDecoder {
                name: DECODER_NAME.to_owned(),
                decoder: Box::new(read_back),
            };
            let planes = PlanesDecoder::new(ready).map_err(|refused| {
                NotAvailable::Vaapi(NotMade::from(Unavailable::StartFailed(refused.to_string())))
            })?;
            Ok(Box::new(planes))
        }
        Err(why) => {
            log::warn!("the surfaces mode of {ELEMENT} was not made: {why}");
            Err(NotAvailable::Vaapi(NotMade::from(why)))
        }
    }
}

/// The process's GStreamer, opened and initialised on first use.
fn gst() -> Result<&'static ffi::Gst, Unavailable> {
    static GST: OnceLock<Result<ffi::Gst, Unavailable>> = OnceLock::new();
    GST.get_or_init(|| load(&ffi::LIBRARIES))
        .as_ref()
        .map_err(Unavailable::clone)
}

fn load(libraries: &ffi::Libraries) -> Result<ffi::Gst, Unavailable> {
    let gst = ffi::Gst::open(libraries).map_err(Unavailable::NotInstalled)?;
    if let Err(reason) = gst.init() {
        // Never unloaded once initialisation has run: it may have started
        // threads in the libraries.
        std::mem::forget(gst);
        return Err(Unavailable::InitFailed(reason));
    }
    Ok(gst)
}

/// One pushed stream, shared by both output modes: `appsrc ! h264parse !
/// {element} ! appsink`, one access unit pushed per call with its own
/// timestamp, and that call's own picture pulled back, late pictures of
/// earlier calls dropped.
struct Stream {
    pipeline: ffi::Pipeline,
    /// Access units pushed so far; also the next unit's timestamp.
    units: u64,
    /// Late pictures of earlier calls that were dropped.
    late: u64,
}

impl Stream {
    /// Builds the pipeline around `element` with the appsink asking for
    /// `caps`, and starts it, which opens the VA-API device.
    fn start(gst: &'static ffi::Gst, element: &str, caps: &str) -> Result<Self, Unavailable> {
        if !gst.has_element(element) {
            return Err(Unavailable::NoDecoder);
        }
        let description = format!(
            "appsrc name=src is-live=true format=time \
               caps=video/x-h264,stream-format=byte-stream,alignment=au \
             ! h264parse ! {element} compliance=flexible \
             ! appsink name=sink sync=false max-buffers=8 \
               caps=\"{caps}\""
        );
        let pipeline =
            ffi::Pipeline::launch(gst, &description).map_err(Unavailable::StartFailed)?;
        pipeline.play().map_err(Unavailable::StartFailed)?;
        Ok(Self {
            pipeline,
            units: 0,
            late: 0,
        })
    }

    /// Pushes one access unit, `pts` its timestamp.
    fn push(&mut self, data: &[u8], pts: u64) -> DecoderResult<()> {
        self.pipeline
            .push(data, pts)
            .map_err(|error| DecoderError::msg(format!("{ELEMENT}: {error}")))
    }

    /// The picture of the unit pushed with timestamp `pts`, waiting up to
    /// `timeout`. A picture with an earlier timestamp belongs to an earlier
    /// call that gave up on it; it is dropped so this call still returns
    /// its own.
    fn pull(&mut self, pts: u64, timeout: Duration) -> DecoderResult<ffi::Sample> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(sample) = self.pipeline.pull(left) else {
                return Err(DecoderError::msg(match self.pipeline.error() {
                    Some(error) => format!("{ELEMENT}: {error}"),
                    None => format!("{ELEMENT} returned no picture within {timeout:?}"),
                }));
            };
            if sample.pts().is_some_and(|picture| picture < pts) {
                self.late += 1;
                log::warn!("{ELEMENT}: dropped a late picture of an earlier access unit");
                continue;
            }
            return Ok(sample);
        }
    }
}

/// `appsrc ! h264parse ! vah264dec ! appsink` in system memory, as the spike
/// measured it: `compliance=flexible` lets the decoder output early.
pub struct VaapiDecoder {
    stream: Stream,
    annex_b: Vec<u8>,
}

impl VaapiDecoder {
    /// The read-back decoder, the appsink asking for system memory.
    fn start(gst: &'static ffi::Gst, element: &str) -> Result<Self, Unavailable> {
        let stream = Stream::start(gst, element, MEMORY_CAPS)?;
        Ok(Self {
            stream,
            annex_b: Vec::new(),
        })
    }

    /// Pushes one access unit (Annex B, or length-prefixed as MS-RDPEGFX
    /// sends it) and returns its picture in system memory.
    fn decode_yuv420_of(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let converted = if is_avc_format(data) {
            avc_to_annex_b_into(data, &mut self.annex_b);
            &self.annex_b[..]
        } else {
            data
        };
        let rewritten = sps::rewrite_annex_b(converted);
        let pts = self.stream.units * FRAME_NANOS;
        let timeout = if self.stream.units == 0 {
            FIRST_PICTURE
        } else {
            PICTURE
        };
        self.stream.units += 1;
        self.stream
            .push(rewritten.as_deref().unwrap_or(converted), pts)?;
        let sample = self.stream.pull(pts, timeout)?;
        let (format, width, height) = sample
            .video()
            .ok_or_else(|| DecoderError::msg("picture without video caps"))?;
        let layout = Layout::new(&format, width, height)?;
        sample
            .with_data(|data| layout.picture(data))
            .ok_or_else(|| DecoderError::msg("picture not readable"))?
    }
}

impl H264Decoder for VaapiDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(self.decode_yuv420_of(data)?.to_rgba())
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.decode_yuv420_of(data)
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    /// The pipeline started when the decoder was made; this only reports an
    /// error an element has posted since, so the graphics pipeline then
    /// advertises no H.264 instead of failing on the first picture.
    fn wait_until_ready(&mut self) -> bool {
        match self.stream.pipeline.error() {
            Some(error) => {
                log::warn!("VA-API decoder failed after it started: {error}");
                false
            }
            None => true,
        }
    }

    // `reset` keeps the default: each call takes its own picture, so nothing
    // is queued, and the decoder restarts at the IDR picture a server sends
    // after a reset, as Cisco's does.
}

/// The VA-API decoder in its surfaces mode (spec rdp-h264-zero-copy, step
/// 2, task 10.1): the same pipeline with the appsink asking for DMA-BUF,
/// each picture handed over as a surface that keeps its buffer alive. The
/// layer imports the DMA-BUF (task 10.2) or converts the surface's
/// download (requirement 3.5); after [`PictureDecoder::use_planes`] every
/// picture is downloaded here, as planes.
pub struct VaapiSurfaces {
    name: String,
    stream: Stream,
    /// The coded size of the last SPS (the DMA-BUF's allocation), `None`
    /// before the first one.
    coded: Option<(u32, u32)>,
    output: PictureOutput,
    annex_b: Vec<u8>,
}

impl VaapiSurfaces {
    /// The surfaces decoder with the appsink asking for `caps`.
    fn start(gst: &'static ffi::Gst, element: &str, caps: &str) -> Result<Self, Unavailable> {
        let stream = Stream::start(gst, element, caps)?;
        // The appsink of the DMA-BUF mode answers allocation queries with
        // the buffer's video meta: `vah264dec` requires a downstream that
        // declares it before it allocates DMA-BUF buffers. Also the check
        // before the pipeline starts: without the libraries that read the
        // DMA-BUF the mode cannot work, and the read-back decoder is made
        // instead.
        stream
            .pipeline
            .declare_video_meta()
            .map_err(Unavailable::StartFailed)?;
        Ok(Self {
            name: SURFACES_NAME.to_owned(),
            stream,
            coded: None,
            output: PictureOutput::Surfaces,
            annex_b: Vec::new(),
        })
    }

    /// Pushes one access unit and returns its picture as a sample,
    /// remembering the coded size of an SPS it carries.
    fn picture(&mut self, data: &[u8]) -> DecoderResult<ffi::Sample> {
        let converted = if is_avc_format(data) {
            avc_to_annex_b_into(data, &mut self.annex_b);
            &self.annex_b[..]
        } else {
            data
        };
        if let Some(size) = sps::coded_size(converted) {
            self.coded = Some(size);
        }
        let rewritten = sps::rewrite_annex_b(converted);
        let pts = self.stream.units * FRAME_NANOS;
        let timeout = if self.stream.units == 0 {
            FIRST_PICTURE
        } else {
            PICTURE
        };
        self.stream.units += 1;
        self.stream
            .push(rewritten.as_deref().unwrap_or(converted), pts)?;
        self.stream.pull(pts, timeout)
    }

    /// The sample's picture, as the output mode asks for: a surface, or
    /// its download as planes.
    fn hand_over(&self, sample: ffi::Sample) -> DecoderResult<Picture> {
        let dma = sample
            .dma_nv12()
            .ok_or_else(|| DecoderError::msg(format!("{ELEMENT} did not negotiate DMA-BUF")))?;
        let dma = dma.map_err(|why| DecoderError::msg(format!("{ELEMENT}: {why}")))?;
        let (coded_width, coded_height) = self.coded.ok_or_else(|| {
            DecoderError::msg(format!(
                "{ELEMENT}: no SPS declared the picture's coded size"
            ))
        })?;
        let visible = PictureSize {
            width: dma.width,
            height: dma.height,
        };
        let handle = SurfaceHandle::DmaBuf(DmaBufNv12::new(
            DmaBufPlane::new(dma.luma.fd, dma.luma.offset, dma.luma.stride),
            DmaBufPlane::new(dma.chroma.fd, dma.chroma.offset, dma.chroma.stride),
            dma.modifier,
            PictureSize {
                width: coded_width,
                height: coded_height,
            },
        ));
        match self.output {
            PictureOutput::Surfaces => Ok(Picture::Surface(Box::new(Surface {
                sample,
                handle,
                visible,
            }))),
            PictureOutput::Planes => {
                let (y, uv) = sample
                    .nv12_planes(visible.width, visible.height)
                    .map_err(|why| DecoderError::msg(format!("{ELEMENT}: {why}")))?;
                let chroma_stride = visible.width.div_ceil(2) * 2;
                Ok(Picture::Planes(YuvFrame {
                    width: visible.width,
                    height: visible.height,
                    y,
                    y_stride: visible.width,
                    chroma: Chroma::Interleaved(uv),
                    chroma_stride,
                    matrix: YuvMatrix::Bt709FullRdpegfx,
                }))
            }
        }
    }
}

impl PictureDecoder for VaapiSurfaces {
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture> {
        let sample = self.picture(access_unit)?;
        self.hand_over(sample)
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn output(&self) -> PictureOutput {
        self.output
    }

    /// Planes from now on, for good: each picture downloaded here, as the
    /// read-back mode takes it out of the decoder. The pipeline stays;
    /// only the handover changes.
    fn use_planes(&mut self) -> PictureOutput {
        self.output = PictureOutput::Planes;
        PictureOutput::Planes
    }

    /// The pipeline started when the decoder was made; this only reports an
    /// error an element has posted since, so the graphics pipeline then
    /// advertises no H.264 instead of failing on the first picture.
    fn wait_until_ready(&mut self) -> bool {
        match self.stream.pipeline.error() {
            Some(error) => {
                log::warn!("VA-API decoder failed after it started: {error}");
                false
            }
            None => true,
        }
    }

    /// Ends the decoder's stream state, as upstream's `H264Decoder::reset`:
    /// the host starts again with an IDR picture. The pipeline and the
    /// coded size stay: each call takes its own picture, so nothing is
    /// queued, and the decoder restarts at that IDR picture, as the
    /// read-back mode does.
    fn reset(&mut self) {}
}

/// One decoded picture of the surfaces mode: the sample that keeps its
/// DMA-BUF alive (its buffer stays out of the decoder's pool, and the
/// planes' own descriptors keep the buffer's open), the handle the layer
/// imports it by, and its visible size.
struct Surface {
    sample: ffi::Sample,
    handle: SurfaceHandle,
    visible: PictureSize,
}

// SAFETY: the sample is a GStreamer mini object, whose reference count is
// atomic; the surface holds the only reference, hands it to the render
// thread, and no two threads read the same picture at once — the session
// thread has decoded it and moved on, the render thread downloads it, and
// GStreamer's buffer pool takes the released buffer back from any thread.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

impl Surface {
    /// The picture's bytes as a frame, held to the download's contract
    /// (tight planes of the visible size, in the announced matrix).
    fn frame(&self) -> Result<YuvFrame, PictureError> {
        let (y, uv) = self
            .sample
            .nv12_planes(self.visible.width, self.visible.height)
            .map_err(PictureError::Download)?;
        Ok(YuvFrame {
            width: self.visible.width,
            height: self.visible.height,
            y,
            y_stride: self.visible.width,
            chroma: Chroma::Interleaved(uv),
            chroma_stride: self.visible.width.div_ceil(2) * 2,
            matrix: YuvMatrix::Bt709FullRdpegfx,
        })
    }
}

impl DecoderSurface for Surface {
    fn handle(&self) -> Option<&SurfaceHandle> {
        Some(&self.handle)
    }

    fn visible_size(&self) -> PictureSize {
        self.visible
    }

    fn matrix(&self) -> YuvMatrix {
        YuvMatrix::Bt709FullRdpegfx
    }

    /// The picture copied to main memory, through the buffer's video meta
    /// when it can map (VA-API reads a tiled surface), else its linear
    /// memory: tight NV12 planes of the visible size.
    ///
    /// # Errors
    ///
    /// The buffer's bytes cannot be read ([`PictureError::Download`]).
    fn download(&self) -> Result<YuvFrame, PictureError> {
        self.frame()
    }
}

impl fmt::Debug for Surface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaapiSurface")
            .field("visible", &self.visible)
            .finish_non_exhaustive()
    }
}

/// Where the planes of a picture are: GStreamer's default layout for the
/// format (`gst_video_info_set_format`), which the decoder must use because
/// the appsink does not accept `GstVideoMeta`.
#[derive(Debug)]
struct Layout {
    nv12: bool,
    width: usize,
    height: usize,
}

impl Layout {
    fn new(format: &str, width: u32, height: u32) -> DecoderResult<Self> {
        let nv12 = match format {
            "NV12" => true,
            "I420" => false,
            other => {
                return Err(DecoderError::msg(format!(
                    "unexpected picture format {other}"
                )));
            }
        };
        let size = |n: u32| {
            usize::try_from(n)
                .ok()
                .filter(|&n| n > 0 && n <= usize::from(u16::MAX))
                .ok_or_else(|| DecoderError::msg("picture size out of range"))
        };
        Ok(Self {
            nv12,
            width: size(width)?,
            height: size(height)?,
        })
    }

    /// Copies the planes out of `data`: luma rows padded to four bytes,
    /// chroma after an even number of luma rows; NV12's interleaved chroma
    /// is split into U and V.
    fn picture(&self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let short = || DecoderError::msg("picture buffer shorter than its layout");
        let (width, height) = (self.width, self.height);
        let (chroma_width, chroma_rows) = (width.div_ceil(2), height.div_ceil(2));
        let luma_stride = width.next_multiple_of(4);
        let chroma_start = luma_stride * height.next_multiple_of(2);
        let y = data.get(..luma_stride * height).ok_or_else(short)?.to_vec();
        let (u, v, chroma_stride) = if self.nv12 {
            let uv = data
                .get(chroma_start..chroma_start + luma_stride * chroma_rows)
                .ok_or_else(short)?;
            let mut u = Vec::with_capacity(chroma_width * chroma_rows);
            let mut v = Vec::with_capacity(chroma_width * chroma_rows);
            for row in uv.chunks_exact(luma_stride) {
                for &[cb, cr] in row[..chroma_width * 2].as_chunks::<2>().0 {
                    u.push(cb);
                    v.push(cr);
                }
            }
            (u, v, chroma_width)
        } else {
            let stride = chroma_width.next_multiple_of(4);
            let plane = |start: usize| {
                data.get(start..start + stride * chroma_rows)
                    .map(<[u8]>::to_vec)
                    .ok_or_else(short)
            };
            let u = plane(chroma_start)?;
            let v = plane(chroma_start + stride * chroma_rows)?;
            (u, v, stride)
        };
        // `new` checked both sizes against u16.
        Yuv420Frame::new(
            width as u16,
            height as u16,
            y,
            luma_stride,
            u,
            v,
            chroma_stride,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rdp::codec_policy::CodecPolicy;
    use crate::rdp::h264::connection::{
        GraphicsInForce, H264Details, NotOffered, graphics_in_force, hardware_or_cisco,
    };
    use crate::rdp::h264::picture::PictureConditions;
    use crate::renderer::picture::{DecoderSurface, SurfaceHandle, checked_download};
    use crate::store::connections::GraphicsChoice;

    /// A picture of `width`×`height` in GStreamer's default layout, every
    /// byte numbered by plane and position, padding 0xEE.
    fn default_layout(nv12: bool, width: usize, height: usize) -> Vec<u8> {
        let luma_stride = width.next_multiple_of(4);
        let (chroma_width, chroma_rows) = (width.div_ceil(2), height.div_ceil(2));
        let mut data = vec![0xEE; luma_stride * height.next_multiple_of(2)];
        for row in 0..height {
            for col in 0..width {
                data[row * luma_stride + col] = (row * 16 + col) as u8;
            }
        }
        if nv12 {
            let mut uv = vec![0xEE; luma_stride * chroma_rows];
            for row in 0..chroma_rows {
                for col in 0..chroma_width {
                    uv[row * luma_stride + 2 * col] = 0x80 | (row * 8 + col) as u8;
                    uv[row * luma_stride + 2 * col + 1] = 0xC0 | (row * 8 + col) as u8;
                }
            }
            data.extend(uv);
        } else {
            let stride = chroma_width.next_multiple_of(4);
            for tag in [0x80, 0xC0] {
                let mut plane = vec![0xEE; stride * chroma_rows];
                for row in 0..chroma_rows {
                    for col in 0..chroma_width {
                        plane[row * stride + col] = tag | (row * 8 + col) as u8;
                    }
                }
                data.extend(plane);
            }
        }
        data
    }

    #[test]
    fn planes_come_out_of_the_default_layout() {
        // Widths that pad luma or chroma rows, an odd and an even height.
        for (width, height) in [(6, 3), (8, 4), (5, 2), (1366, 768)] {
            for nv12 in [true, false] {
                let data = default_layout(nv12, width, height);
                let format = if nv12 { "NV12" } else { "I420" };
                let layout = Layout::new(format, width as u32, height as u32).unwrap();
                let picture = layout.picture(&data).unwrap();
                assert_eq!(
                    (usize::from(picture.width()), usize::from(picture.height())),
                    (width, height)
                );
                for row in 0..height {
                    let expected: Vec<u8> = (0..width).map(|col| (row * 16 + col) as u8).collect();
                    assert_eq!(
                        picture.luma_row(row).unwrap(),
                        expected,
                        "{format} {width}x{height}"
                    );
                }
                for row in 0..height.div_ceil(2) {
                    let expected = |tag: usize| -> Vec<u8> {
                        (0..width.div_ceil(2))
                            .map(|col| (tag | (row * 8 + col)) as u8)
                            .collect()
                    };
                    assert_eq!(picture.u_row(row).unwrap(), expected(0x80), "{format} U");
                    assert_eq!(picture.v_row(row).unwrap(), expected(0xC0), "{format} V");
                }
            }
        }
    }

    #[test]
    fn a_short_buffer_or_another_format_is_an_error() {
        let data = default_layout(true, 8, 4);
        let layout = Layout::new("NV12", 8, 4).unwrap();
        assert!(layout.picture(&data[..data.len() - 1]).is_err());
        assert!(
            Layout::new("I420", 8, 4)
                .unwrap()
                .picture(&data[..20])
                .is_err()
        );
        assert!(Layout::new("P010_10LE", 8, 4).is_err());
        assert!(Layout::new("NV12", 0, 4).is_err());
        assert!(Layout::new("NV12", 70_000, 4).is_err());
    }

    /// A decoder that decodes nothing.
    struct Fake;

    impl H264Decoder for Fake {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("fake decoder"))
        }

        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    fn ready(name: &str) -> ReadyDecoder {
        ReadyDecoder {
            name: name.to_owned(),
            decoder: Box::new(Fake),
        }
    }

    const CISCO: &str = "Cisco OpenH264 2.7.0";

    /// The connection's choice for a host set to AVC444, with VA-API
    /// `vaapi` and Cisco's library installed or not; also whether Cisco's
    /// status was asked for (it hashes the file).
    fn choose(vaapi: Result<(), Unavailable>, cisco_installed: bool) -> (GraphicsInForce, bool) {
        let mut asked = false;
        let in_force = graphics_in_force(
            GraphicsChoice::Avc444,
            || {
                hardware_or_cisco(
                    || vaapi.map(|()| ready(DECODER_NAME)),
                    || {
                        asked = true;
                        if cisco_installed {
                            Ok(ready(CISCO))
                        } else {
                            Err(NotOffered::NotInstalled)
                        }
                    },
                )
            },
            PictureConditions::canvas(),
        );
        (in_force, asked)
    }

    // Requirement 6.1, 6.3: VA-API when it starts, else Cisco, else no
    // H.264 with Cisco's reason (download it in Settings); a missing
    // GStreamer or plugin never fails the connection.
    #[test]
    fn vaapi_first_then_cisco_then_none() {
        let vaapi_cases = [
            Ok(()),
            Err(Unavailable::NotInstalled(
                "libgstreamer-1.0.so.0: cannot open shared object file".into(),
            )),
            Err(Unavailable::InitFailed("no registry".into())),
            Err(Unavailable::NoDecoder),
            Err(Unavailable::StartFailed("no h264parse".into())),
        ];
        for vaapi in vaapi_cases {
            for cisco_installed in [true, false] {
                let (in_force, asked) = choose(vaapi.clone(), cisco_installed);
                let case = format!("{vaapi:?}, Cisco installed: {cisco_installed}");
                let (choice, details) = match (&vaapi, cisco_installed) {
                    (Ok(()), _) => (
                        GraphicsChoice::Avc444,
                        H264Details::Decoder(DECODER_NAME.into()),
                    ),
                    (Err(_), true) => (GraphicsChoice::Avc444, H264Details::Decoder(CISCO.into())),
                    (Err(_), false) => (
                        GraphicsChoice::Automatic,
                        H264Details::NotOffered(NotOffered::NotInstalled),
                    ),
                };
                assert_eq!(in_force.codecs, CodecPolicy::new(choice), "{case}");
                assert_eq!(in_force.h264, Some(details), "{case}");
                assert_eq!(
                    in_force.decoder.is_some(),
                    choice != GraphicsChoice::Automatic
                );
                assert_eq!(
                    asked,
                    vaapi.is_err(),
                    "Cisco is checked only without VA-API: {case}"
                );
            }
        }
        assert!(NotOffered::NotInstalled.to_string().contains("GStreamer"));
    }

    // Requirement 6.4: the decoder choice of a system without GStreamer, by
    // the same path as `vaapi_decoder` with library paths that do not exist.
    #[test]
    fn without_gstreamer_a_connection_gets_cisco_or_a_reason() {
        let missing = ffi::Libraries {
            core: "/nonexistent/libgstreamer-1.0.so.0",
            app: "/nonexistent/libgstapp-1.0.so.0",
            video: "/nonexistent/libgstvideo-1.0.so.0",
            allocators: "/nonexistent/libgstallocators-1.0.so.0",
            va_plugin: "/nonexistent/libgstva-1.0.so.0",
            va: "/nonexistent/libva.so.2",
        };
        let vaapi = || {
            load(&missing).and_then(|gst| VaapiDecoder::start(Box::leak(Box::new(gst)), ELEMENT))
        };
        let unavailable = vaapi().err().expect("no GStreamer");
        assert!(
            matches!(&unavailable, Unavailable::NotInstalled(reason) if reason.contains("/nonexistent/")),
            "{unavailable}"
        );

        let with_cisco = graphics_in_force(
            GraphicsChoice::Avc420,
            || hardware_or_cisco(|| vaapi().map(|_| ready(DECODER_NAME)), || Ok(ready(CISCO))),
            PictureConditions::canvas(),
        );
        assert_eq!(with_cisco.codecs, CodecPolicy::new(GraphicsChoice::Avc420));
        assert_eq!(with_cisco.h264, Some(H264Details::Decoder(CISCO.into())));

        let without = graphics_in_force(
            GraphicsChoice::Avc420,
            || {
                hardware_or_cisco(
                    || vaapi().map(|_| ready(DECODER_NAME)),
                    || Err(NotOffered::NotInstalled),
                )
            },
            PictureConditions::canvas(),
        );
        assert_eq!(without.codecs, CodecPolicy::new(GraphicsChoice::Automatic));
        assert!(without.decoder.is_none());
    }

    #[test]
    fn the_reasons_name_what_is_missing() {
        assert!(Unavailable::NoDecoder.to_string().contains("va plugin"));
        assert!(
            Unavailable::NotInstalled("x".into())
                .to_string()
                .starts_with("GStreamer not installed")
        );
    }

    // ---- With GStreamer, the va plugin and a VA-API device (run by hand) ----

    /// A plugin that is not installed is reported as such, with GStreamer
    /// itself present.
    #[test]
    #[ignore = "needs GStreamer"]
    fn a_missing_decoder_element_is_reported() {
        assert_eq!(
            VaapiDecoder::start(gst().expect("GStreamer"), "nonexistenth264dec").err(),
            Some(Unavailable::NoDecoder)
        );
    }

    /// Requirement 6.2: every stream in the directory `ONE_ONE_H264_STREAMS`
    /// (raw Annex B `.264` files without B-frames) decodes with VA-API one
    /// picture per access unit, each equal to Cisco's picture for the same
    /// call. Cisco's library is the one installed for the app (Settings), or
    /// in `ONE_ONE_APP_DATA`'s `openh264` folder.
    ///
    /// Streams as in the spike: GStreamer's `openh264enc` and `vah264lpenc
    /// b-frames=0`, or `ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=60
    /// -frames:v 120 -c:v libx264 -bf 0 -g 120 x264.264`.
    #[test]
    #[ignore = "needs GStreamer with the va plugin, a VA-API device, Cisco's library and streams"]
    fn vaapi_returns_every_picture_and_matches_cisco() {
        use crate::rdp::h264::cisco::CiscoOpenH264;
        use crate::rdp::h264::connection::{cisco_decoder, load_openh264, tests::access_units};

        let directory = std::env::var("ONE_ONE_H264_STREAMS").expect("ONE_ONE_H264_STREAMS");
        let app_data = std::env::var_os("ONE_ONE_APP_DATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| dirs::data_dir().expect("data dir").join("com.drift.app"));
        let mut streams: Vec<_> = std::fs::read_dir(&directory)
            .expect("stream directory")
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "264"))
            .collect();
        streams.sort();
        assert!(!streams.is_empty(), "no .264 files in {directory}");

        let median = |mut times: Vec<f64>| {
            times.sort_by(f64::total_cmp);
            times[times.len() / 2]
        };
        assert_eq!(vaapi_decoder().expect("VA-API decoder").name, DECODER_NAME);
        for path in streams {
            let stream = std::fs::read(&path).unwrap();
            let units = access_units(&stream);
            let started = Instant::now();
            let mut vaapi = VaapiDecoder::start(gst().unwrap(), ELEMENT).expect("VA-API decoder");
            let start_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert!(vaapi.wait_until_ready());
            let mut cisco =
                cisco_decoder(CiscoOpenH264::for_app(&app_data).status(), load_openh264)
                    .expect("Cisco's library installed for the app")
                    .decoder;

            let (mut pictures, mut compared, mut exact, mut size) = (0, 0, 0, (0, 0));
            let (mut vaapi_ms, mut cisco_ms) = (Vec::new(), Vec::new());
            let mut cisco_failed = None;
            for (index, unit) in units.iter().enumerate() {
                let started = Instant::now();
                let picture = vaapi.decode_yuv420(unit);
                vaapi_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                let picture = picture.unwrap_or_else(|error| panic!("{path:?} #{index}: {error}"));
                pictures += 1;
                size = (picture.width(), picture.height());
                // Cisco's decoder does not decode every profile; once it
                // fails, its later pictures are not a reference.
                if cisco_failed.is_some() {
                    continue;
                }
                let started = Instant::now();
                let reference = cisco.decode_yuv420(unit);
                cisco_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                let reference = match reference {
                    Ok(reference) => reference,
                    Err(error) => {
                        cisco_failed = Some(format!("Cisco failed at #{index}: {error}"));
                        continue;
                    }
                };
                compared += 1;
                let same = picture.width() == reference.width()
                    && picture.height() == reference.height()
                    && (0..usize::from(picture.height()))
                        .all(|row| picture.luma_row(row) == reference.luma_row(row))
                    && (0..usize::from(picture.height().div_ceil(2))).all(|row| {
                        picture.u_row(row) == reference.u_row(row)
                            && picture.v_row(row) == reference.v_row(row)
                    });
                exact += usize::from(same);
            }
            eprintln!(
                "{}: {}x{}, VA-API {pictures}/{} pictures, {exact}/{compared} equal to Cisco{}; \
                 p50 VA-API {:.2} ms, Cisco {:.2} ms per picture; started in {start_ms:.0} ms",
                path.file_name().unwrap().to_string_lossy(),
                size.0,
                size.1,
                units.len(),
                cisco_failed
                    .as_deref()
                    .map_or(String::new(), |failure| format!(" ({failure})")),
                median(vaapi_ms),
                median(cisco_ms),
            );
            assert_eq!(pictures, units.len(), "{path:?}: one picture per call");
            assert_eq!(
                vaapi.stream.late, 0,
                "{path:?}: no picture came after its call"
            );
            assert!(
                compared > 0,
                "{path:?}: Cisco decoded nothing to compare with"
            );
            assert_eq!(exact, compared, "{path:?}: equal to Cisco's pictures");
        }
    }

    // ---- The surfaces mode of step 2 (task 10.1) ----

    /// The Windows decoder's two small Annex B streams, as the macOS
    /// decoder's tests take them: made with Cisco's OpenH264 2.7.0
    /// encoder, decoded bit for bit as Cisco's decoder by the probe of
    /// the spike and the read-back mode, so the hashes are the same.
    const TINY: &[u8] = include_bytes!("media_foundation/fixtures/tiny-136x88.264");
    const SMALL: &[u8] = include_bytes!("media_foundation/fixtures/tiny-96x64.264");
    const TINY_SIZE: PictureSize = PictureSize {
        width: 136,
        height: 88,
    };
    const SMALL_SIZE: PictureSize = PictureSize {
        width: 96,
        height: 64,
    };

    const TINY_HASHES: [u64; 8] = [
        0x9697_dec2_5530_61b3,
        0xc767_6344_4914_f8f4,
        0x41e4_886a_31b6_5bb0,
        0xc8a7_58be_e936_f544,
        0xd83f_d512_36c2_6148,
        0x1456_bfc8_7d9a_0e3d,
        0xa462_e788_1886_5ad8,
        0xb361_a3d6_ff1b_9ca8,
    ];

    const SMALL_HASHES: [u64; 4] = [
        0x9534_ec8f_1bb3_5535,
        0xadcc_1a02_18b5_5118,
        0xd79b_4fbf_a7ab_ea06,
        0x809d_e756_5f6c_a2c4,
    ];

    fn fnv(hash: &mut u64, bytes: impl IntoIterator<Item = u8>) {
        for byte in bytes {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    /// The fixtures' hash of a picture: Y, then U, then V, rows of the
    /// visible width (FNV-1a, 64 bits).
    fn hash(frame: &YuvFrame) -> u64 {
        let (width, height) = (frame.width as usize, frame.height as usize);
        let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
        let (y_stride, chroma_stride) = (frame.y_stride as usize, frame.chroma_stride as usize);
        let mut hash = 0xcbf2_9ce4_8422_2325;
        for row in 0..height {
            fnv(
                &mut hash,
                frame.y[row * y_stride..][..width].iter().copied(),
            );
        }
        match &frame.chroma {
            Chroma::Interleaved(uv) => {
                for plane in 0..2 {
                    for row in 0..chroma_height {
                        let line = &uv[row * chroma_stride..][..chroma_width * 2];
                        fnv(&mut hash, line.iter().skip(plane).step_by(2).copied());
                    }
                }
            }
            Chroma::Planar { u, v } => {
                for plane in [u, v] {
                    for row in 0..chroma_height {
                        fnv(
                            &mut hash,
                            plane[row * chroma_stride..][..chroma_width].iter().copied(),
                        );
                    }
                }
            }
        }
        hash
    }

    /// `picture`, which must be a surface.
    fn surface(picture: Picture) -> Box<dyn DecoderSurface> {
        match picture {
            Picture::Surface(surface) => surface,
            Picture::Planes(_) => panic!("a surface, not planes"),
        }
    }

    /// `picture`, which must be planes.
    fn planes(picture: Picture) -> YuvFrame {
        match picture {
            Picture::Planes(frame) => frame,
            Picture::Surface(_) => panic!("planes, not a surface"),
        }
    }

    /// The hash of `surface`'s download, held to its contract.
    fn downloaded(surface: &dyn DecoderSurface) -> u64 {
        hash(&checked_download(surface).expect("the surface downloads as announced"))
    }

    /// The decision of task 10.1: the adapter is not named, and the hook
    /// answers before it opens GStreamer, so this runs everywhere.
    #[test]
    fn without_a_device_no_decoder_is_made() {
        let why = match hardware_decoder(RenderAdapter::NotYet) {
            Ok(decoder) => panic!("a decoder without a device: {}", decoder.name()),
            Err(NotAvailable::Vaapi(why)) => why,
            Err(other) => panic!("not the VA-API decoder's answer: {other:?}"),
        };
        assert_eq!(why, NotMade::NoAdapter);
        assert_eq!(why.to_string(), "the native layer has no GPU device yet");
    }

    /// The coarse reasons the search logs and the details show; the detail
    /// of a missing GStreamer or a failed start stays in the log.
    #[test]
    fn the_coarse_reasons_name_what_is_missing() {
        use crate::rdp::h264::connection::tests::access_units;

        assert_eq!(NotMade::from(Unavailable::NoDecoder), NotMade::NoDecoder);
        assert_eq!(
            NotMade::from(Unavailable::NotInstalled("libx.so".into())),
            NotMade::NotInstalled
        );
        assert_eq!(
            NotMade::from(Unavailable::InitFailed("registry".into())),
            NotMade::NotInstalled
        );
        assert_eq!(
            NotMade::from(Unavailable::StartFailed("no h264parse".into())),
            NotMade::StartFailed
        );
        assert_eq!(
            NotMade::NotInstalled.to_string(),
            "GStreamer did not open or initialise"
        );
        assert_eq!(
            NotMade::StartFailed.to_string(),
            "no vah264dec pipeline started"
        );
        assert_eq!(
            NotMade::NoDecoder.to_string(),
            Unavailable::NoDecoder.to_string()
        );
        // The surfaces mode's caps, for the machine tests below.
        assert_eq!(DMABUF_CAPS, "video/x-raw(memory:DMABuf),format=DMA_DRM");
        assert!(!access_units(TINY).is_empty());
    }

    /// Done-when of task 10.1, through the hook as the connection makes it:
    /// one picture per access unit, each a surface with its DMA-BUF handle,
    /// announced as the caps' visible size in MS-RDPEGFX's BT.709, whose
    /// download equals Cisco's picture. All pictures held at once still
    /// download what they held: a held buffer stays out of the decoder's
    /// pool.
    #[test]
    #[ignore = "needs GStreamer with the va plugin and a VA-API device that exports DMA-BUF"]
    fn the_surfaces_decoder_returns_every_picture_each_equal_to_ciscos() {
        use crate::rdp::h264::connection::tests::access_units;

        let mut decoder = hardware_decoder(RenderAdapter::Unnamed)
            .unwrap_or_else(|why| panic!("the VA-API decoder: {why}"));
        assert_eq!(decoder.name(), SURFACES_NAME);
        assert!(decoder.wait_until_ready());
        assert_eq!(decoder.output(), PictureOutput::Surfaces);
        let units = access_units(TINY);
        assert_eq!(units.len(), TINY_HASHES.len());
        let mut kept = Vec::new();
        for (index, unit) in units.iter().enumerate() {
            let picture = decoder
                .decode(unit)
                .unwrap_or_else(|error| panic!("#{index}: {error}"));
            let surface = surface(picture);
            assert!(
                matches!(surface.handle(), Some(SurfaceHandle::DmaBuf(_))),
                "#{index}"
            );
            assert_eq!(surface.visible_size(), TINY_SIZE, "#{index}");
            assert_eq!(surface.matrix(), YuvMatrix::Bt709FullRdpegfx, "#{index}");
            assert_eq!(downloaded(surface.as_ref()), TINY_HASHES[index], "#{index}");
            kept.push(surface);
        }
        for (index, surface) in kept.iter().enumerate() {
            assert_eq!(
                downloaded(surface.as_ref()),
                TINY_HASHES[index],
                "#{index} again"
            );
        }
    }

    /// A resolution change sends other parameter sets: the decoder follows,
    /// the coded size of its DMA-BUF with them, and the pictures of the
    /// old size live on with their buffers, which still download what they
    /// held.
    #[test]
    #[ignore = "needs GStreamer with the va plugin and a VA-API device that exports DMA-BUF"]
    fn a_resolution_change_the_surfaces_follow_and_the_old_pictures_live_on() {
        use crate::rdp::h264::connection::tests::access_units;

        let mut decoder = hardware_decoder(RenderAdapter::Unnamed)
            .unwrap_or_else(|why| panic!("the VA-API decoder: {why}"));
        let (tiny, small) = (access_units(TINY), access_units(SMALL));
        let before: Vec<_> = tiny[..4]
            .iter()
            .map(|unit| surface(decoder.decode(unit).expect("a picture")))
            .collect();
        let after: Vec<_> = small
            .iter()
            .map(|unit| surface(decoder.decode(unit).expect("a picture")))
            .collect();
        for (index, surface) in after.iter().enumerate() {
            assert_eq!(surface.visible_size(), SMALL_SIZE, "#{index}");
            assert_eq!(
                downloaded(surface.as_ref()),
                SMALL_HASHES[index],
                "#{index}"
            );
        }
        for (index, surface) in before.iter().enumerate() {
            assert_eq!(surface.visible_size(), TINY_SIZE, "old #{index}");
            assert_eq!(
                downloaded(surface.as_ref()),
                TINY_HASHES[index],
                "old #{index}"
            );
        }
        let again = surface(decoder.decode(tiny[0]).expect("a picture"));
        assert_eq!(downloaded(again.as_ref()), TINY_HASHES[0]);
    }

    /// `use_planes` answers planes, and the decoder hands over the
    /// download of every picture from then on, equal to the surface it
    /// would have been. A reset keeps the pipeline, as the read-back mode
    /// does: the decoder goes on with the next access unit, and its
    /// pictures are equal to Cisco's, whose hash the fixtures carry.
    #[test]
    #[ignore = "needs GStreamer with the va plugin and a VA-API device that exports DMA-BUF"]
    fn planes_for_good_after_use_planes_and_across_a_reset() {
        use crate::rdp::h264::connection::tests::access_units;

        let mut decoder = hardware_decoder(RenderAdapter::Unnamed)
            .unwrap_or_else(|why| panic!("the VA-API decoder: {why}"));
        let units = access_units(TINY);
        let first = surface(decoder.decode(units[0]).expect("a picture"));
        assert_eq!(decoder.use_planes(), PictureOutput::Planes);
        assert_eq!(decoder.output(), PictureOutput::Planes);
        for (index, unit) in units.iter().enumerate().take(3).skip(1) {
            let frame = planes(decoder.decode(unit).expect("a picture"));
            assert_eq!(frame.matrix, YuvMatrix::Bt709FullRdpegfx, "#{index}");
            assert_eq!(frame.visible(), TINY_SIZE, "#{index}");
            assert_eq!(hash(&frame), TINY_HASHES[index], "#{index}");
        }
        decoder.reset();
        assert_eq!(decoder.output(), PictureOutput::Planes, "after the reset");
        assert!(decoder.wait_until_ready());
        for (index, unit) in units.iter().enumerate().skip(4) {
            let frame = planes(decoder.decode(unit).expect("a picture"));
            assert_eq!(hash(&frame), TINY_HASHES[index], "#{index} after the reset");
        }
        assert_eq!(downloaded(first.as_ref()), TINY_HASHES[0]);
    }

    /// An access unit that yields no picture is a decoder failure, never a
    /// silent skip: an empty access unit, and the parameter sets of an IDR
    /// picture without its slices.
    #[test]
    #[ignore = "needs GStreamer with the va plugin and a VA-API device that exports DMA-BUF"]
    fn an_access_unit_without_a_picture_is_an_error() {
        use crate::rdp::h264::connection::tests::access_units;

        let mut decoder = hardware_decoder(RenderAdapter::Unnamed)
            .unwrap_or_else(|why| panic!("the VA-API decoder: {why}"));
        let no_picture = |result: DecoderResult<Picture>| match result {
            Ok(_) => panic!("a picture"),
            Err(error) => error.to_string(),
        };
        let units = access_units(TINY);
        let picture = surface(decoder.decode(units[0]).expect("the IDR picture"));
        assert_eq!(downloaded(picture.as_ref()), TINY_HASHES[0]);
        let error = no_picture(decoder.decode(&[]));
        assert!(error.contains(ELEMENT), "{error}");
        let frame = surface(decoder.decode(units[1]).expect("a picture"));
        assert_eq!(
            downloaded(frame.as_ref()),
            TINY_HASHES[1],
            "the decoder goes on"
        );

        let idr = units[0];
        let slice = (0..idr.len() - 4)
            .find(|&at| idr[at..at + 3] == [0, 0, 1] && idr[at + 3] & 0x1f == 5)
            .expect("an IDR slice");
        let error = no_picture(decoder.decode(&idr[..slice]));
        assert!(error.contains("no picture"), "{error}");
    }

    /// A surface keeps what it needs: after its decoder is gone it still
    /// downloads, on another thread, and is dropped there, as the render
    /// thread drops pictures.
    #[test]
    #[ignore = "needs GStreamer with the va plugin and a VA-API device that exports DMA-BUF"]
    fn a_surface_outlives_its_decoder() {
        use crate::rdp::h264::connection::tests::access_units;

        let mut decoder = hardware_decoder(RenderAdapter::Unnamed)
            .unwrap_or_else(|why| panic!("the VA-API decoder: {why}"));
        let surfaces: Vec<_> = access_units(TINY)[..3]
            .iter()
            .map(|unit| surface(decoder.decode(unit).expect("a picture")))
            .collect();
        drop(decoder);
        let hashes = std::thread::spawn(move || {
            let hashes: Vec<u64> = surfaces
                .iter()
                .map(|surface| downloaded(surface.as_ref()))
                .collect();
            drop(surfaces);
            hashes
        })
        .join()
        .expect("the other thread downloads");
        assert_eq!(hashes, TINY_HASHES[..3]);
    }

    /// The "existing mode" of the task: caps the DMA-BUF mode's pipeline
    /// cannot parse, as an older GStreamer answers them, give the read-back
    /// decoder, which yields planes as before, its pictures equal to
    /// Cisco's on the fixtures.
    #[test]
    #[ignore = "needs GStreamer with the va plugin and a VA-API device"]
    fn caps_that_do_not_parse_give_the_read_back_decoder() {
        use crate::rdp::h264::connection::tests::access_units;

        let gst = gst().expect("GStreamer");
        let mut decoder = decoder_with_caps(gst, "video/x-raw(memory:DMABuf),format=NOTAFORMAT")
            .expect("a decoder");
        assert_eq!(decoder.name(), DECODER_NAME);
        assert_eq!(decoder.output(), PictureOutput::Planes);
        assert!(decoder.wait_until_ready());
        for (index, unit) in access_units(TINY).iter().enumerate() {
            let frame = planes(decoder.decode(unit).expect("a picture"));
            assert_eq!(frame.visible(), TINY_SIZE, "#{index}");
            assert_eq!(hash(&frame), TINY_HASHES[index], "#{index}");
        }
    }

    /// Done-when of task 10.1 on streams: every `.264` file in
    /// `ONE_ONE_H264_STREAMS` (raw Annex B, one access unit a frame, no
    /// B-frames), or the file `ONE_ONE_H264_STREAM`, decodes one picture
    /// per access unit, each equal to Cisco's picture for the same access
    /// unit on every plane: the first half as surfaces through their
    /// download, the second half as planes after `use_planes`. Cisco's
    /// library is the one installed for the app (Settings), or in
    /// `ONE_ONE_APP_DATA`'s `openh264` folder, as the read-back mode's
    /// stream test finds it. The probe of the spike wrote such streams
    /// with GStreamer's encoders and ffmpeg.
    #[test]
    #[ignore = "needs GStreamer with the va plugin, a VA-API device, Cisco's library and streams"]
    fn every_picture_of_the_surfaces_decoder_equals_ciscos() {
        use std::path::PathBuf;

        use crate::rdp::h264::cisco::CiscoOpenH264;
        use crate::rdp::h264::connection::{cisco_decoder, load_openh264, tests::access_units};
        use ironrdp_egfx::decode::Yuv420Frame;

        let mut streams = Vec::new();
        if let Ok(file) = std::env::var("ONE_ONE_H264_STREAM") {
            streams.push(PathBuf::from(file));
        }
        if let Ok(directory) = std::env::var("ONE_ONE_H264_STREAMS") {
            let mut found: Vec<_> = std::fs::read_dir(&directory)
                .expect("stream directory")
                .map(|entry| entry.expect("a directory entry").path())
                .filter(|path| path.extension().is_some_and(|extension| extension == "264"))
                .collect();
            found.sort();
            streams.extend(found);
        }
        assert!(!streams.is_empty(), "no stream given");
        let app_data = std::env::var_os("ONE_ONE_APP_DATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| dirs::data_dir().expect("data dir").join("com.drift.app"));
        let median = |mut times: Vec<f64>| {
            times.sort_by(f64::total_cmp);
            times[times.len() / 2]
        };
        /// The first plane of `frame` that differs from `reference`, `None`
        /// when they are equal on every plane.
        fn difference(frame: &YuvFrame, reference: &Yuv420Frame) -> Option<String> {
            let (width, height) = (frame.width as usize, frame.height as usize);
            let y_stride = frame.y_stride as usize;
            for row in 0..height {
                if reference.luma_row(row) != Some(&frame.y[row * y_stride..][..width]) {
                    return Some(format!("luma row {row}"));
                }
            }
            let Chroma::Interleaved(uv) = &frame.chroma else {
                return Some("planar chroma".to_owned());
            };
            let chroma_width = width.div_ceil(2);
            for row in 0..height.div_ceil(2) {
                let line = &uv[row * frame.chroma_stride as usize..][..chroma_width * 2];
                let u: Vec<u8> = line.iter().step_by(2).copied().collect();
                let v: Vec<u8> = line.iter().skip(1).step_by(2).copied().collect();
                if reference.u_row(row) != Some(&u[..]) {
                    return Some(format!("U row {row}"));
                }
                if reference.v_row(row) != Some(&v[..]) {
                    return Some(format!("V row {row}"));
                }
            }
            None
        }

        for path in streams {
            let name = path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            let stream = std::fs::read(&path).expect("a readable stream");
            let units = access_units(&stream);
            let mut decoder = hardware_decoder(RenderAdapter::Unnamed)
                .unwrap_or_else(|why| panic!("{name}: the VA-API decoder: {why}"));
            let mut cisco =
                cisco_decoder(CiscoOpenH264::for_app(&app_data).status(), load_openh264)
                    .expect("Cisco's library installed for the app")
                    .decoder;
            let half = units.len() / 2;
            let (mut surfaces, mut planes_given, mut equal) = (0, 0, 0);
            let mut first_difference = None;
            let (mut decode_ms, mut download_ms, mut size) = (Vec::new(), Vec::new(), (0, 0));
            for (index, unit) in units.iter().enumerate() {
                if index == half {
                    assert_eq!(decoder.use_planes(), PictureOutput::Planes);
                }
                let started = Instant::now();
                let picture = decoder
                    .decode(unit)
                    .unwrap_or_else(|error| panic!("{name} #{index}: {error}"));
                decode_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                let frame = match picture {
                    Picture::Surface(surface) => {
                        surfaces += 1;
                        let started = Instant::now();
                        let frame = checked_download(surface.as_ref())
                            .unwrap_or_else(|error| panic!("{name} #{index}: {error}"));
                        download_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                        frame
                    }
                    Picture::Planes(frame) => {
                        planes_given += 1;
                        frame
                    }
                };
                size = (frame.width, frame.height);
                let reference = cisco
                    .decode_yuv420(unit)
                    .unwrap_or_else(|error| panic!("{name} #{index}: Cisco: {error}"));
                match difference(&frame, &reference) {
                    None => equal += 1,
                    Some(difference) => {
                        first_difference.get_or_insert(format!("#{index}: {difference}"));
                    }
                }
            }
            let pictures = surfaces + planes_given;
            eprintln!(
                "{name}: {}x{}, {} access units, {pictures} pictures ({surfaces} surfaces, \
                 {planes_given} planes), {equal} equal to Cisco{}; first decode {:.1} ms, p50 \
                 decode {:.2} ms, p50 download {:.2} ms",
                size.0,
                size.1,
                units.len(),
                first_difference
                    .as_deref()
                    .map_or(String::new(), |first| format!(", first difference {first}")),
                decode_ms[0],
                median(decode_ms.clone()),
                median(download_ms),
            );
            assert_eq!(pictures, units.len(), "{name}: one picture per access unit");
            assert_eq!(equal, units.len(), "{name}: {first_difference:?}");
        }
    }
}

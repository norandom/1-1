//! The path of a connection's H.264 pictures (spec rdp-h264-zero-copy,
//! requirement 4; design "Picture path") and the decoder seam that yields
//! them (design "PictureDecoder").
//!
//! The choice is a pure function of facts known when the connection's
//! graphics are decided, so every combination is tested without a GPU or a
//! host. It is made after the codec policy and only reads it: no path ever
//! changes what is advertised (requirement 4.4).
//!
//! The seam gives one picture per access unit whatever the decoder;
//! `PlanesDecoder` makes any upstream decoder one (requirements 2.2, 7.1).

use std::fmt;
use std::sync::Weak;

use ironrdp_egfx::decode::{DecoderError, DecoderResult, H264Decoder, Yuv420Frame};

use crate::rdp::codec_policy::CodecPolicy;
use crate::rdp::h264::connection::ReadyDecoder;
use crate::rdp::h264::hardware::NotAvailable;
use crate::renderer::display_path::{self, Platform, RenderAdapter, Showing};
use crate::renderer::import::ImportError;
use crate::renderer::picture::{Picture, PicturePath};
use crate::renderer::shared_frame::{ReadBackError, SharedFrame};
use crate::renderer::yuv::{Chroma, YuvFrame, YuvMatrix};
use crate::store::connections::GraphicsChoice;

/// The environment variable that overrides the platform's defaults, so the
/// paths can be measured against each other on one machine (requirement
/// 4.3), and so the user can turn the steps off: `cpu` is the off switch.
pub const PICTURE_ENV: &str = "ONE_ONE_H264_PICTURE";

/// `ONE_ONE_H264_PICTURE`: unset lets the platform's defaults decide
/// ([`PictureDefaults::of`]): on Windows and macOS no copy, with the
/// system's hardware decoder where it can be made and today's path
/// otherwise; on Linux today's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureOverride {
    /// Unset: the platform's defaults decide.
    Defaults,
    /// `cpu`: today's path, whatever the defaults say: no hardware decoder
    /// is made and the graphics tap is not installed. The off switch, which
    /// an unknown value of the variable gives too.
    Cpu,
    /// `convert`: step 1 without step 2.
    Convert,
    /// `nocopy`: step 2, then step 1, whatever the defaults say.
    NoCopy,
}

impl PictureOverride {
    /// Parses the variable. Unset or empty leaves it to the defaults. Only
    /// ASCII whitespace makes a value empty: any other space in it makes it
    /// unknown, which is [`Self::Cpu`], with a warning. The off switch must
    /// not fail, so that a misspelling cannot turn the hardware path on
    /// where it is a default.
    pub fn parse(value: Option<&str>) -> Self {
        let value = value
            .map(|value| value.trim_matches(|character: char| character.is_ascii_whitespace()));
        match value.map(str::to_ascii_lowercase).as_deref() {
            None | Some("") => Self::Defaults,
            Some("cpu") => Self::Cpu,
            Some("convert") => Self::Convert,
            Some("nocopy") => Self::NoCopy,
            Some(other) => {
                log::warn!(
                    "{PICTURE_ENV}={other} is not cpu, convert or nocopy; pictures are \
                     converted on the CPU, as with cpu"
                );
                Self::Cpu
            }
        }
    }

    /// The variable as the process sees it now.
    pub fn from_env() -> Self {
        Self::parse_os(std::env::var_os(PICTURE_ENV))
    }

    /// [`Self::parse`] for the variable as the system gives it. A value
    /// that is not text is unknown too, and so the off switch: there is no
    /// value that leaves it to the defaults but an empty one.
    fn parse_os(value: Option<std::ffi::OsString>) -> Self {
        let Some(value) = value else {
            return Self::Defaults;
        };
        match value.into_string() {
            Ok(text) => Self::parse(Some(&text)),
            Err(_) => {
                log::warn!(
                    "{PICTURE_ENV} holds a value that is not text; pictures are converted on \
                     the CPU, as with cpu"
                );
                Self::Cpu
            }
        }
    }
}

/// The H.264 codec in force on a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Codec {
    Avc420,
    Avc444,
}

impl H264Codec {
    /// The H.264 codec `codecs` advertises; `None` without H.264, where no
    /// picture path is chosen.
    pub fn in_force(codecs: CodecPolicy) -> Option<Self> {
        match codecs.choice() {
            GraphicsChoice::Avc420 => Some(Self::Avc420),
            GraphicsChoice::Avc444 => Some(Self::Avc444),
            GraphicsChoice::Automatic | GraphicsChoice::RemoteFx => None,
        }
    }
}

impl fmt::Display for H264Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Avc420 => "AVC420",
            Self::Avc444 => "AVC444",
        })
    }
}

/// What a decoder hands over (design "PictureDecoder").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureOutput {
    /// Planes in main memory: the software decoder, or a hardware decoder
    /// with read-back.
    Planes,
    /// Surfaces of a hardware decoder, on the GPU.
    Surfaces,
}

/// An H.264 decoder as the graphics tap uses it.
pub trait PictureDecoder: Send {
    /// One picture for one access unit; never holds a picture back.
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture>;

    /// The name the session details show.
    fn name(&self) -> &str;

    /// What it hands over now.
    fn output(&self) -> PictureOutput;

    /// Asks for planes from the next access unit on, for good (spec
    /// rdp-h264-zero-copy, task 7.2): the layer could not import the
    /// decoder's surfaces, or nothing takes them any more. Says what the
    /// decoder hands over from then on: a decoder that cannot hand over
    /// planes answers [`PictureOutput::Surfaces`], and its surfaces are
    /// downloaded where planes are needed. A decoder of planes answers
    /// [`PictureOutput::Planes`] and changes nothing.
    fn use_planes(&mut self) -> PictureOutput;

    /// Finishes starting the decoder and says whether it can decode, as
    /// upstream's `H264Decoder::wait_until_ready`. Called once when the
    /// graphics channel opens, before any H.264 capability is advertised
    /// (the upstream client behind the tap calls it where it calls its own
    /// decoder's); with `false` no H.264 is advertised.
    fn wait_until_ready(&mut self) -> bool;

    /// Drops the decoder's stream state, as upstream's `H264Decoder::reset`.
    /// Called where upstream resets its own decoder: on a graphics reset
    /// (`ResetGraphics`) and a protocol reset; the host then starts again
    /// with an IDR picture.
    fn reset(&mut self);
}

/// Any upstream decoder that returns planes (Cisco's, VA-API with
/// read-back) as a picture decoder.
pub struct PlanesDecoder {
    name: String,
    decoder: Box<dyn H264Decoder>,
}

/// A decoder that returns only RGBA, handed back: planes cannot be made
/// from RGBA, so it stays with the upstream client on today's path.
pub struct RgbaOnly(pub ReadyDecoder);

impl fmt::Debug for RgbaOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RgbaOnly").field(&self.0.name).finish()
    }
}

impl fmt::Display for RgbaOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} returns RGBA only, no YUV planes", self.0.name)
    }
}

impl std::error::Error for RgbaOnly {}

impl PlanesDecoder {
    /// Wraps the decoder `find_decoder` returned. A decoder whose
    /// `supports_yuv420()` is false is handed back in [`RgbaOnly`].
    pub fn new(ready: ReadyDecoder) -> Result<Self, RgbaOnly> {
        if !ready.decoder.supports_yuv420() {
            return Err(RgbaOnly(ready));
        }
        let ReadyDecoder { name, decoder } = ready;
        Ok(Self { name, decoder })
    }
}

impl PictureDecoder for PlanesDecoder {
    fn decode(&mut self, access_unit: &[u8]) -> DecoderResult<Picture> {
        let frame = self.decoder.decode_yuv420(access_unit)?;
        Ok(Picture::Planes(i420(&frame)?))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn output(&self) -> PictureOutput {
        PictureOutput::Planes
    }

    fn use_planes(&mut self) -> PictureOutput {
        PictureOutput::Planes
    }

    fn wait_until_ready(&mut self) -> bool {
        self.decoder.wait_until_ready()
    }

    fn reset(&mut self) {
        self.decoder.reset();
    }
}

/// `frame`'s planes as tight I420: rows exactly as wide as the picture
/// (chroma rounded up), whatever the decoder's strides were. AVC420 streams
/// convert with MS-RDPEGFX's full-range BT.709, as upstream's `to_rgba`.
fn i420(frame: &Yuv420Frame) -> DecoderResult<YuvFrame> {
    let (width, height) = (frame.width(), frame.height());
    let (luma_rows, chroma_rows) = (usize::from(height), usize::from(height.div_ceil(2)));
    Ok(YuvFrame {
        width: u32::from(width),
        height: u32::from(height),
        y: rows(luma_rows, |row| frame.luma_row(row))?,
        y_stride: u32::from(width),
        chroma: Chroma::Planar {
            u: rows(chroma_rows, |row| frame.u_row(row))?,
            v: rows(chroma_rows, |row| frame.v_row(row))?,
        },
        chroma_stride: u32::from(width.div_ceil(2)),
        matrix: YuvMatrix::Bt709FullRdpegfx,
    })
}

/// Rows `0..count` of a plane, back to back.
fn rows<'a>(count: usize, row: impl Fn(usize) -> Option<&'a [u8]>) -> DecoderResult<Vec<u8>> {
    let mut plane = Vec::new();
    for index in 0..count {
        let bytes = row(index).ok_or_else(|| DecoderError::msg("YUV 4:2:0 row missing"))?;
        plane.extend_from_slice(bytes);
    }
    Ok(plane)
}

/// Whether a step is the default for a codec on a platform (requirements
/// 9.3, 9.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adoption {
    /// The default: by measurement, or by the maintainer's decision (no copy
    /// on Windows, 8 December 2026).
    Adopted,
    /// Not measured, or not better: today's path stays the default.
    NotAdopted,
}

/// The defaults of both steps for one codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepDefaults {
    /// Step 2.
    pub no_copy: Adoption,
    /// Step 1.
    pub conversion: Adoption,
}

/// A platform's defaults per step and per codec. AVC420 can become a
/// default before AVC444 is measured (maintainer, 5 December 2026).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureDefaults {
    pub avc420: StepDefaults,
    pub avc444: StepDefaults,
}

impl PictureDefaults {
    /// Neither step adopted for either codec.
    const TODAY: Self = Self {
        avc420: StepDefaults {
            no_copy: Adoption::NotAdopted,
            conversion: Adoption::NotAdopted,
        },
        avc444: StepDefaults {
            no_copy: Adoption::NotAdopted,
            conversion: Adoption::NotAdopted,
        },
    };

    /// Step 2 for both codecs; step 1 not. Where the hardware decoder
    /// cannot be made, or its pictures cannot be imported, the pictures
    /// take today's path, as without step 2.
    const NO_COPY: Self = Self {
        avc420: StepDefaults {
            no_copy: Adoption::Adopted,
            conversion: Adoption::NotAdopted,
        },
        avc444: StepDefaults {
            no_copy: Adoption::Adopted,
            conversion: Adoption::NotAdopted,
        },
    };

    /// The defaults on `platform`. A line changes with a measurement on
    /// that platform recorded in `measurements.md` (requirements 7.3, 9.3,
    /// 9.4), or by the maintainer's decision: no copy on Windows (8
    /// December 2026, before the measurements of tasks 3.9, 4.3 and 8.4)
    /// and on macOS (10 December 2026, before the measurements of task
    /// 9.4, with the decoder of 9.2 and the import of 9.3 tested on the
    /// machine). `ONE_ONE_H264_PICTURE=cpu` turns every step off on every
    /// platform.
    pub const fn of(platform: Platform) -> Self {
        match platform {
            Platform::Windows => Self::NO_COPY,
            Platform::MacOs => Self::NO_COPY,
            Platform::Linux => Self::TODAY,
            Platform::Other => Self::TODAY,
        }
    }

    fn for_codec(self, codec: H264Codec) -> StepDefaults {
        match codec {
            H264Codec::Avc420 => self.avc420,
            H264Codec::Avc444 => self.avc444,
        }
    }
}

/// Whether the layer could import the decoder surfaces of a session
/// (requirement 3.5), as the session's frame store recorded it (spec
/// rdp-h264-zero-copy, task 7.2). The store keeps the first failure for the
/// session's life, so a connection after a reconnect knows it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Imports {
    /// No import failed: none was tried, or every one worked.
    NoneFailed,
    /// The first import that failed: no copy is over for the session.
    Failed(ImportError),
}

impl Imports {
    /// What `store` recorded; nothing failed without a store.
    pub fn of(store: Option<&SharedFrame>) -> Self {
        match store.and_then(SharedFrame::import_failure) {
            Some(error) => Self::Failed(error),
            None => Self::NoneFailed,
        }
    }
}

/// Everything the picture path is chosen from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureFacts {
    /// The display path in force for the session.
    pub display: display_path::Path,
    pub codec: H264Codec,
    /// What the connection's decoder hands over.
    pub output: PictureOutput,
    pub defaults: PictureDefaults,
    pub requested: PictureOverride,
    /// Whether an import of the session's decoder surfaces failed.
    pub imports: Imports,
}

/// The facts of a connection that do not depend on its graphics: known
/// before the codec policy is decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureConditions {
    pub display: display_path::Path,
    pub requested: PictureOverride,
    pub defaults: PictureDefaults,
    /// The adapter that renders the native layer, on which a hardware
    /// decoder is made (task 7.2).
    pub adapter: RenderAdapter,
    /// Whether the session has a frame store on the native layer.
    pub store: FrameStore,
    /// Whether an import of a decoder surface failed in that store.
    pub imports: Imports,
    /// Whether the hardware decoder failed earlier on the connection's host
    /// (task 7.3).
    pub host: HostDecoder,
}

impl PictureConditions {
    /// The conditions of a connection shown as `showing` says, on this
    /// platform, with `ONE_ONE_H264_PICTURE` as it is now, for a session
    /// whose frame store on the native layer is `store`, to a host whose
    /// hardware decoder is `host`.
    pub fn for_connection(
        showing: Showing,
        store: Option<&Weak<SharedFrame>>,
        host: HostDecoder,
    ) -> Self {
        let store = store.and_then(Weak::upgrade);
        Self {
            display: showing.path,
            requested: PictureOverride::from_env(),
            defaults: PictureDefaults::of(Platform::current()),
            adapter: showing.adapter,
            store: store
                .as_ref()
                .map_or(FrameStore::Absent, |_| FrameStore::Present),
            imports: Imports::of(store.as_deref()),
            host,
        }
    }

    /// The canvas with this platform's defaults and no override, no
    /// adapter and no frame store.
    #[cfg(test)]
    pub fn canvas() -> Self {
        Self {
            display: display_path::Path::Canvas,
            requested: PictureOverride::Defaults,
            defaults: PictureDefaults::of(Platform::current()),
            adapter: RenderAdapter::NotYet,
            store: FrameStore::Absent,
            imports: Imports::NoneFailed,
            host: HostDecoder::Usable,
        }
    }

    pub fn facts(self, codec: H264Codec, output: PictureOutput) -> PictureFacts {
        PictureFacts {
            display: self.display,
            codec,
            output,
            defaults: self.defaults,
            requested: self.requested,
            imports: self.imports,
        }
    }

    /// Whether the decoder search of a connection with `codec` in force
    /// tries the platform's hardware decoder first, and on which adapter
    /// (requirements 3.4, 4.1; task 7.2). It does where no copy would be the
    /// path for a decoder of surfaces, and only there: the canvas,
    /// `ONE_ONE_H264_PICTURE`, the platform's defaults and an import that
    /// failed in the session's store decide that, as for every path
    /// ([`choose_picture_path`]). Even then it does not without a frame
    /// store to send surfaces to, or before the layer has made its device on
    /// an adapter, or once the hardware decoder failed on the connection's
    /// host (task 7.3). AVC420 and AVC444 alike (task 4.2): the one decoder
    /// decodes both views of an AVC444 update, as upstream's does.
    pub fn hardware_search(self, codec: H264Codec) -> HardwareSearch {
        // Where the host's answer is used: a test reads it here.
        #[cfg(test)]
        SEARCH_TOLD.with(|told| told.set(Some(self.host)));
        let chosen = choose_picture_path(&self.facts(codec, PictureOutput::Surfaces));
        if chosen.path != PicturePath::NoCopy {
            return HardwareSearch::Skip(Skipped::NotChosen);
        }
        match (self.host, self.store, self.adapter) {
            (HostDecoder::FailedEarlier, _, _) => HardwareSearch::Skip(Skipped::FailedOnHost),
            (HostDecoder::Usable, FrameStore::Absent, _) => {
                HardwareSearch::Skip(Skipped::NoFrameStore)
            }
            (HostDecoder::Usable, FrameStore::Present, RenderAdapter::NotYet) => {
                HardwareSearch::Skip(Skipped::NoAdapter)
            }
            (HostDecoder::Usable, FrameStore::Present, adapter) => HardwareSearch::Try(adapter),
        }
    }

    /// What the pictures of a hardware decoder made under these conditions
    /// take once the layer could not import one (requirement 3.5): from
    /// then on the decoder hands over planes, so the path
    /// [`choose_picture_path`] gives a decoder of planes, the next one of
    /// requirement 4.1 that `ONE_ONE_H264_PICTURE` or the platform's
    /// defaults allow (the same as for a failed import). With `nocopy` that
    /// is conversion on the GPU; where no copy is a default and conversion on
    /// the GPU is not (Windows), today's path.
    pub fn after_import_failure(self, codec: H264Codec) -> ImportFallback {
        match choose_picture_path(&self.facts(codec, PictureOutput::Planes)).path {
            PicturePath::CpuConversion => ImportFallback::CpuConversion,
            // No copy is not the path once an import failed.
            PicturePath::GpuConversion | PicturePath::NoCopy => ImportFallback::GpuConversion,
        }
    }
}

#[cfg(test)]
std::thread_local! {
    /// What the hardware decoder search was last told about its host on
    /// this thread (tests only). The session's answer travels through lines
    /// that only pass it on, from the session's connect function through the
    /// connection to the search, which decides on it: a test reads here what
    /// the search got, which nothing before it can show.
    static SEARCH_TOLD: std::cell::Cell<Option<HostDecoder>> =
        const { std::cell::Cell::new(None) };
}

/// What the hardware decoder search was last told on this thread (tests
/// only; see [`PictureConditions::hardware_search`]).
#[cfg(test)]
pub(crate) fn search_told() -> Option<HostDecoder> {
    SEARCH_TOLD.with(std::cell::Cell::get)
}

/// Whether the platform's hardware decoder may be tried for a connection's
/// host (task 7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostDecoder {
    /// It never failed on this host since the app started.
    Usable,
    /// It failed on this host while a session ran: not tried again until the
    /// app restarts.
    FailedEarlier,
}

/// What the pictures of a hardware decoder take once the layer could not
/// import one ([`PictureConditions::after_import_failure`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportFallback {
    /// The decoder hands over planes, converted on the GPU (task 7.2).
    GpuConversion,
    /// The connection leaves the GPU and converts on the CPU
    /// ([`GpuExit::ImportFailed`]).
    CpuConversion,
}

/// Whether a connection's decoder search tries the platform's hardware
/// decoder first ([`PictureConditions::hardware_search`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareSearch {
    /// First the hardware decoder made for this adapter, then, if it cannot
    /// be made, the decoders of `rdp-terminal-graphics`.
    Try(RenderAdapter),
    /// Only the decoders of `rdp-terminal-graphics`.
    Skip(Skipped),
}

/// Why a connection's decoder search does not try the hardware decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skipped {
    /// No copy is not the path: the canvas shows the session,
    /// `ONE_ONE_H264_PICTURE` or the defaults ask for another, or an import
    /// failed in the session's frame store.
    NotChosen,
    /// The session has no frame store on the native layer.
    NoFrameStore,
    /// The native layer has not made its device yet, so no adapter is known.
    NoAdapter,
    /// The hardware decoder failed on this host while a session ran (task
    /// 7.3).
    FailedOnHost,
}

impl fmt::Display for Skipped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotChosen => "no copy is not the path for this connection",
            Self::NoFrameStore => "the session has no frame store on the native layer",
            Self::NoAdapter => "the native layer has no GPU device yet",
            Self::FailedOnHost => "the hardware decoder failed earlier on this host",
        })
    }
}

/// Why a connection has no hardware decoder where no copy would have been
/// its path: the search did not try it, or it could not be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareAbsent {
    NotTried(Skipped),
    NotMade(NotAvailable),
}

impl fmt::Display for HardwareAbsent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTried(Skipped::FailedOnHost) => write!(f, "{}", Skipped::FailedOnHost),
            Self::NotTried(why) => write!(f, "hardware decoder not tried: {why}"),
            Self::NotMade(why) => write!(f, "no hardware decoder: {why}"),
        }
    }
}

/// Why a path was chosen; the text fills the session details' reason
/// (requirement 5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureReason {
    /// The canvas shows the session: today's path (requirement 2.4).
    Canvas,
    /// `ONE_ONE_H264_PICTURE` asks for this path.
    Requested,
    /// No copy was asked for or is the default, but the decoder hands over
    /// planes in main memory.
    NoDecoderSurfaces,
    /// The platform's default for this codec.
    PlatformDefault(H264Codec),
    /// The layer could not import the hardware decoder's pictures
    /// (requirement 3.5): the pictures are planes, converted on the GPU
    /// (task 7.2). Kept by the session's frame store for the session's life.
    ImportFailed(ImportError),
    /// The decoder returns RGBA, from which no path but today's can start.
    RgbaOnly,
    /// The session has no frame store on the native layer to send pictures
    /// to.
    NoFrameStore,
    /// The connection left conversion on the GPU for good.
    LeftGpu(GpuExit),
    /// No copy was asked for or is the default, and the hardware decoder,
    /// which would hand over surfaces, is not there (task 7.3).
    NoHardwareDecoder(HardwareAbsent),
}

impl fmt::Display for PictureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canvas => f.write_str("the canvas shows the session"),
            Self::Requested => write!(f, "chosen with {PICTURE_ENV}"),
            Self::NoDecoderSurfaces => f.write_str("the decoder hands over planes in main memory"),
            Self::NoHardwareDecoder(why) => write!(f, "{why}"),
            Self::PlatformDefault(codec) => write!(f, "the default for {codec} on this platform"),
            Self::ImportFailed(error) => {
                write!(
                    f,
                    "the layer could not import the decoder's pictures ({error})"
                )
            }
            Self::RgbaOnly => f.write_str("the decoder returns RGBA only"),
            Self::NoFrameStore => f.write_str("the session has no frame store on the native layer"),
            Self::LeftGpu(exit) => write!(f, "left the GPU: {exit}"),
        }
    }
}

/// Whether the session has a frame store on the native layer, which the
/// graphics tap sends pictures to (spec rdp-h264-zero-copy, task 3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameStore {
    Present,
    Absent,
}

/// Why held pixels were not read back, as the details name it: the
/// renderer's `ReadBackError` without the GPU's own text, which is logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadBackFailure {
    /// Nothing renders the session's pictures any more.
    NoRenderer,
    /// The renderer holds no picture of the session.
    NoPicture,
    /// The renderer did not answer in time.
    TimedOut,
    /// The GPU failed.
    Gpu,
}

impl From<&ReadBackError> for ReadBackFailure {
    fn from(error: &ReadBackError) -> Self {
        match error {
            ReadBackError::NoRenderer => Self::NoRenderer,
            ReadBackError::NoPicture => Self::NoPicture,
            ReadBackError::TimedOut => Self::TimedOut,
            ReadBackError::Gpu(_) => Self::Gpu,
        }
    }
}

impl fmt::Display for ReadBackFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoRenderer => "nothing renders the session",
            Self::NoPicture => "the renderer holds no picture of the session",
            Self::TimedOut => "the renderer did not answer in time",
            Self::Gpu => "the GPU failed",
        })
    }
}

/// Why a connection left conversion on the GPU (design "Error Handling",
/// `GfxTap::leave_gpu`). From then on every picture is converted on the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuExit {
    /// More read-backs than the limit (requirement 1.4).
    TooManyReadBacks,
    /// Held pixels could not be read back (requirement 5.3).
    ReadBack(ReadBackFailure),
    /// The frame store refused pictures the tap had asked room for: a broken
    /// contract, handled without a panic.
    PicturesRefused,
    /// The session's frame store is gone: the canvas shows the session.
    FrameStoreGone,
    /// The session moves to the canvas: it leaves the GPU first (task 3.8).
    Canvas,
    /// The AVC444 surfaces' 4:4:4 pictures would take more GPU memory than
    /// their budget (task 4.2, `tap::gpu::MAX_AVC444_BYTES`).
    Avc444Budget,
    /// The layer could not import the hardware decoder's pictures, and
    /// conversion on the GPU is not the next path where no copy is a
    /// default (Windows, [`ImportFallback::CpuConversion`]).
    ImportFailed(ImportError),
}

impl fmt::Display for GpuExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyReadBacks => f.write_str("too many read-backs"),
            Self::ReadBack(failure) => write!(f, "a read-back failed ({failure})"),
            Self::PicturesRefused => f.write_str("the frame store refused pictures"),
            Self::FrameStoreGone => f.write_str("the session's frame store is gone"),
            Self::Canvas => f.write_str("the canvas shows the session"),
            Self::Avc444Budget => {
                f.write_str("the AVC444 surfaces' pictures exceed their GPU memory budget")
            }
            Self::ImportFailed(error) => write!(
                f,
                "the layer could not import the decoder's pictures ({error})"
            ),
        }
    }
}

/// The path chosen for a connection and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureChoice {
    pub path: PicturePath,
    pub reason: PictureReason,
}

impl PictureChoice {
    /// The path the pictures of a connection with `codec` in force, from a
    /// decoder that hands over `output`, take when it starts, for the
    /// session's details (requirement 6.1); the graphics channel is set up
    /// for the path chosen (`egfx::GraphicsProcessor::for_picture`).
    ///
    /// Conversion on the GPU is built for AVC420 (task 3.7) and AVC444 (task
    /// 4.2), and no copy for both from a decoder of surfaces (task 7.2): the
    /// tap sends the pictures to the session's frame store, so both need
    /// one. No copy chosen for a decoder of planes falls to conversion on
    /// the GPU, the next path of requirement 4.1. A connection that leaves
    /// the GPU later reports [`Self::left_gpu`], one whose surfaces did not
    /// import [`Self::import_failed`]. The codec does not change the path:
    /// its defaults were applied when the path was chosen
    /// ([`choose_picture_path`]).
    pub fn in_effect(self, store: FrameStore, output: PictureOutput) -> Self {
        match (self.path, store, output) {
            (PicturePath::CpuConversion, _, _) => self,
            (PicturePath::GpuConversion | PicturePath::NoCopy, FrameStore::Absent, _) => Self {
                path: PicturePath::CpuConversion,
                reason: PictureReason::NoFrameStore,
            },
            (PicturePath::GpuConversion, FrameStore::Present, _)
            | (PicturePath::NoCopy, FrameStore::Present, PictureOutput::Surfaces) => self,
            (PicturePath::NoCopy, FrameStore::Present, PictureOutput::Planes) => Self {
                path: PicturePath::GpuConversion,
                reason: PictureReason::NoDecoderSurfaces,
            },
        }
    }

    /// The path once the layer could not import a connection's decoder
    /// surfaces (`error`, requirement 3.5): conversion on the GPU, of the
    /// planes the decoder hands over from then on (task 7.2).
    pub fn import_failed(error: ImportError) -> Self {
        Self {
            path: PicturePath::GpuConversion,
            reason: PictureReason::ImportFailed(error),
        }
    }

    /// The path once a connection left conversion on the GPU for `exit`:
    /// conversion on the CPU for the rest of the connection.
    pub fn left_gpu(exit: GpuExit) -> Self {
        Self {
            path: PicturePath::CpuConversion,
            reason: PictureReason::LeftGpu(exit),
        }
    }

    /// The path of a connection whose search found no hardware decoder
    /// (`why`) although no copy would have been its path: the path stays,
    /// and the reason says why the decoder hands over planes (task 7.3).
    pub fn without_hardware(self, why: HardwareAbsent) -> Self {
        match self.reason {
            PictureReason::NoDecoderSurfaces => Self {
                reason: PictureReason::NoHardwareDecoder(why),
                ..self
            },
            _ => self,
        }
    }

    /// The path the pictures take in effect when the decoder returns RGBA
    /// only, which the graphics tap cannot take (task 2.4): conversion on the
    /// CPU by the upstream client, saying why, unless conversion on the CPU
    /// was chosen anyway.
    pub fn for_rgba_only_decoder(self) -> Self {
        match self.path {
            PicturePath::CpuConversion => self,
            PicturePath::GpuConversion | PicturePath::NoCopy => Self {
                path: PicturePath::CpuConversion,
                reason: PictureReason::RgbaOnly,
            },
        }
    }
}

impl fmt::Display for PictureChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.path, self.reason)
    }
}

/// The picture path for these facts: no copy, then conversion on the GPU,
/// then today's path (requirement 4.1). The canvas always keeps today's
/// path (requirement 2.4); on the native layer `ONE_ONE_H264_PICTURE`
/// decides when set, otherwise the codec's defaults on this platform. No
/// copy needs surfaces the layer imports: with planes, or once an import
/// failed in the session's store (requirement 3.5), the path is the next
/// one, saying why.
pub fn choose_picture_path(facts: &PictureFacts) -> PictureChoice {
    let choice = |path, reason| PictureChoice { path, reason };
    if facts.display == display_path::Path::Canvas {
        return choice(PicturePath::CpuConversion, PictureReason::Canvas);
    }
    // Why no copy cannot be the path, if it cannot.
    let no_surfaces = match (facts.imports, facts.output) {
        (Imports::Failed(error), _) => Some(PictureReason::ImportFailed(error)),
        (Imports::NoneFailed, PictureOutput::Planes) => Some(PictureReason::NoDecoderSurfaces),
        (Imports::NoneFailed, PictureOutput::Surfaces) => None,
    };
    match facts.requested {
        PictureOverride::Cpu => choice(PicturePath::CpuConversion, PictureReason::Requested),
        PictureOverride::Convert => choice(PicturePath::GpuConversion, PictureReason::Requested),
        PictureOverride::NoCopy => match no_surfaces {
            None => choice(PicturePath::NoCopy, PictureReason::Requested),
            Some(reason) => choice(PicturePath::GpuConversion, reason),
        },
        PictureOverride::Defaults => {
            let steps = facts.defaults.for_codec(facts.codec);
            // Why the path is not no copy, when it is not.
            let reason = match (steps.no_copy, no_surfaces) {
                (Adoption::Adopted, None) => {
                    return choice(
                        PicturePath::NoCopy,
                        PictureReason::PlatformDefault(facts.codec),
                    );
                }
                (Adoption::Adopted, Some(reason)) => reason,
                (Adoption::NotAdopted, _) => PictureReason::PlatformDefault(facts.codec),
            };
            match steps.conversion {
                Adoption::Adopted => choice(PicturePath::GpuConversion, reason),
                Adoption::NotAdopted => choice(PicturePath::CpuConversion, reason),
            }
        }
    }
}

#[cfg(test)]
mod decoder_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::renderer::display_path::Path;

    const DISPLAYS: [Path; 2] = [Path::Native, Path::Canvas];
    const CODECS: [H264Codec; 2] = [H264Codec::Avc420, H264Codec::Avc444];
    const OUTPUTS: [PictureOutput; 2] = [PictureOutput::Planes, PictureOutput::Surfaces];
    const OVERRIDES: [PictureOverride; 4] = [
        PictureOverride::Defaults,
        PictureOverride::Cpu,
        PictureOverride::Convert,
        PictureOverride::NoCopy,
    ];
    const ADOPTIONS: [Adoption; 2] = [Adoption::Adopted, Adoption::NotAdopted];
    const IMPORTS: [Imports; 2] = [
        Imports::NoneFailed,
        Imports::Failed(ImportError::NotSupported),
    ];
    const PLATFORMS: [Platform; 4] = [
        Platform::Windows,
        Platform::MacOs,
        Platform::Linux,
        Platform::Other,
    ];

    fn flipped(adoption: Adoption) -> Adoption {
        match adoption {
            Adoption::Adopted => Adoption::NotAdopted,
            Adoption::NotAdopted => Adoption::Adopted,
        }
    }

    /// Defaults with `steps` for `codec` and the opposite for the other
    /// codec, so a choice that reads the wrong codec's defaults shows.
    fn defaults(codec: H264Codec, steps: StepDefaults) -> PictureDefaults {
        let other = StepDefaults {
            no_copy: flipped(steps.no_copy),
            conversion: flipped(steps.conversion),
        };
        match codec {
            H264Codec::Avc420 => PictureDefaults {
                avc420: steps,
                avc444: other,
            },
            H264Codec::Avc444 => PictureDefaults {
                avc420: other,
                avc444: steps,
            },
        }
    }

    fn all_step_defaults() -> impl Iterator<Item = StepDefaults> {
        ADOPTIONS.into_iter().flat_map(|no_copy| {
            ADOPTIONS.into_iter().map(move |conversion| StepDefaults {
                no_copy,
                conversion,
            })
        })
    }

    /// Every combination of facts and override.
    fn all_facts() -> Vec<PictureFacts> {
        let mut all = Vec::new();
        for display in DISPLAYS {
            for codec in CODECS {
                for output in OUTPUTS {
                    for requested in OVERRIDES {
                        for steps in all_step_defaults() {
                            for imports in IMPORTS {
                                all.push(PictureFacts {
                                    display,
                                    codec,
                                    output,
                                    defaults: defaults(codec, steps),
                                    requested,
                                    imports,
                                });
                            }
                        }
                    }
                }
            }
        }
        all
    }

    fn choice(path: PicturePath, reason: PictureReason) -> PictureChoice {
        PictureChoice { path, reason }
    }

    // Requirement 2.4: the canvas keeps today's path, whatever is asked for.
    #[test]
    fn the_canvas_always_converts_on_the_cpu() {
        for facts in all_facts()
            .into_iter()
            .filter(|f| f.display == Path::Canvas)
        {
            assert_eq!(
                choose_picture_path(&facts),
                choice(PicturePath::CpuConversion, PictureReason::Canvas),
                "{facts:?}"
            );
        }
    }

    // Requirement 4.3: on the native layer the variable decides over the
    // defaults; `nocopy` goes on to step 1 without surfaces, or once an
    // import failed in the session (requirement 3.5, task 7.2).
    #[test]
    fn on_the_native_layer_the_variable_wins_over_the_defaults() {
        let native = all_facts()
            .into_iter()
            .filter(|f| f.display == Path::Native);
        for facts in native {
            let expected = match (facts.requested, facts.output, facts.imports) {
                (PictureOverride::Defaults, _, _) => continue,
                (PictureOverride::Cpu, _, _) => {
                    choice(PicturePath::CpuConversion, PictureReason::Requested)
                }
                (PictureOverride::Convert, _, _) => {
                    choice(PicturePath::GpuConversion, PictureReason::Requested)
                }
                (PictureOverride::NoCopy, _, Imports::Failed(error)) => choice(
                    PicturePath::GpuConversion,
                    PictureReason::ImportFailed(error),
                ),
                (PictureOverride::NoCopy, PictureOutput::Surfaces, Imports::NoneFailed) => {
                    choice(PicturePath::NoCopy, PictureReason::Requested)
                }
                (PictureOverride::NoCopy, PictureOutput::Planes, Imports::NoneFailed) => {
                    choice(PicturePath::GpuConversion, PictureReason::NoDecoderSurfaces)
                }
            };
            assert_eq!(choose_picture_path(&facts), expected, "{facts:?}");
        }
    }

    // Requirements 4.1, 9.3, 9.4: unset, the codec's defaults decide in the
    // order no copy, conversion on the GPU, conversion on the CPU.
    #[test]
    fn unset_the_defaults_of_the_codec_decide_in_order() {
        use Adoption::{Adopted, NotAdopted};
        use PictureOutput::{Planes, Surfaces};
        use PicturePath::{CpuConversion, GpuConversion, NoCopy};
        // (output, no copy, conversion) -> (path, the default decided)
        let table = [
            (Surfaces, Adopted, Adopted, NoCopy, true),
            (Surfaces, Adopted, NotAdopted, NoCopy, true),
            (Surfaces, NotAdopted, Adopted, GpuConversion, true),
            (Surfaces, NotAdopted, NotAdopted, CpuConversion, true),
            (Planes, Adopted, Adopted, GpuConversion, false),
            (Planes, Adopted, NotAdopted, CpuConversion, false),
            (Planes, NotAdopted, Adopted, GpuConversion, true),
            (Planes, NotAdopted, NotAdopted, CpuConversion, true),
        ];
        let failed = ImportError::NoHandle;
        for codec in CODECS {
            for (output, no_copy, conversion, path, by_default) in table {
                let facts = PictureFacts {
                    display: Path::Native,
                    codec,
                    output,
                    defaults: defaults(
                        codec,
                        StepDefaults {
                            no_copy,
                            conversion,
                        },
                    ),
                    requested: PictureOverride::Defaults,
                    imports: Imports::NoneFailed,
                };
                let reason = if by_default {
                    PictureReason::PlatformDefault(codec)
                } else {
                    PictureReason::NoDecoderSurfaces
                };
                assert_eq!(
                    choose_picture_path(&facts),
                    choice(path, reason),
                    "{facts:?}"
                );
                // Task 7.2: after a failed import, surfaces are as good as
                // planes, and the reason says why.
                let after_failure = PictureFacts {
                    imports: Imports::Failed(failed),
                    ..facts
                };
                let (path, reason) = match no_copy {
                    NotAdopted => (path, PictureReason::PlatformDefault(codec)),
                    Adopted => (
                        match conversion {
                            Adopted => GpuConversion,
                            NotAdopted => CpuConversion,
                        },
                        PictureReason::ImportFailed(failed),
                    ),
                };
                assert_eq!(
                    choose_picture_path(&after_failure),
                    choice(path, reason),
                    "{after_failure:?}"
                );
            }
        }
    }

    // Requirement 9.4 and the maintainer's decision of 8 December 2026: on
    // Windows no copy is the default for both codecs, and conversion on the
    // GPU is not, so a decoder of planes, or surfaces after a failed import,
    // take today's path; on every other platform no step is a default, and
    // every picture takes today's path whatever the decoder hands over. The
    // defaults are the same whichever platform the test runs on.
    #[test]
    fn each_platform_has_its_own_defaults() {
        use Adoption::{Adopted, NotAdopted};
        let windows = StepDefaults {
            no_copy: Adopted,
            conversion: NotAdopted,
        };
        let today = StepDefaults {
            no_copy: NotAdopted,
            conversion: NotAdopted,
        };
        for platform in PLATFORMS {
            let expected = match platform {
                Platform::Windows | Platform::MacOs => windows,
                Platform::Linux | Platform::Other => today,
            };
            assert_eq!(
                PictureDefaults::of(platform),
                PictureDefaults {
                    avc420: expected,
                    avc444: expected
                },
                "{platform:?}"
            );
            for codec in CODECS {
                for output in OUTPUTS {
                    for imports in IMPORTS {
                        let facts = PictureFacts {
                            display: Path::Native,
                            codec,
                            output,
                            defaults: PictureDefaults::of(platform),
                            requested: PictureOverride::Defaults,
                            imports,
                        };
                        let path = match (platform, output, imports) {
                            (
                                Platform::Windows | Platform::MacOs,
                                PictureOutput::Surfaces,
                                Imports::NoneFailed,
                            ) => choice(PicturePath::NoCopy, PictureReason::PlatformDefault(codec)),
                            (Platform::Windows | Platform::MacOs, _, Imports::Failed(error)) => {
                                choice(
                                    PicturePath::CpuConversion,
                                    PictureReason::ImportFailed(error),
                                )
                            }
                            (
                                Platform::Windows | Platform::MacOs,
                                PictureOutput::Planes,
                                Imports::NoneFailed,
                            ) => {
                                choice(PicturePath::CpuConversion, PictureReason::NoDecoderSurfaces)
                            }
                            (Platform::Linux | Platform::Other, _, _) => choice(
                                PicturePath::CpuConversion,
                                PictureReason::PlatformDefault(codec),
                            ),
                        };
                        assert_eq!(
                            choose_picture_path(&facts),
                            path,
                            "{platform:?} {codec:?} {output:?} {imports:?}"
                        );
                        // Never conversion on the GPU by default: step 1 is
                        // not a default anywhere.
                        assert_ne!(path.path, PicturePath::GpuConversion);
                        // `cpu` turns everything off, on every platform.
                        let off = PictureFacts {
                            requested: PictureOverride::Cpu,
                            ..facts
                        };
                        assert_eq!(
                            choose_picture_path(&off),
                            choice(PicturePath::CpuConversion, PictureReason::Requested),
                            "{platform:?} {codec:?} {output:?} {imports:?}"
                        );
                    }
                }
            }
        }
    }

    // Unset leaves it to the defaults. An unknown value is the off switch:
    // where no copy is a default (Windows), a misspelled `off` or `0` must
    // not turn the hardware path on (review of the Windows default,
    // 8 December 2026).
    #[test]
    fn the_variable_takes_three_values_and_an_unknown_one_is_the_off_switch() {
        let cases = [
            (None, PictureOverride::Defaults),
            (Some(""), PictureOverride::Defaults),
            (Some("  "), PictureOverride::Defaults),
            (Some("cpu"), PictureOverride::Cpu),
            (Some(" CPU "), PictureOverride::Cpu),
            (Some("convert"), PictureOverride::Convert),
            (Some("nocopy"), PictureOverride::NoCopy),
            (Some("NoCopy"), PictureOverride::NoCopy),
            (Some("off"), PictureOverride::Cpu),
            (Some("0"), PictureOverride::Cpu),
            (Some("software"), PictureOverride::Cpu),
            (Some("gpu"), PictureOverride::Cpu),
            (Some("no-copy"), PictureOverride::Cpu),
            // ASCII whitespace alone is empty. Any other space in the value
            // makes it unknown, and so the off switch (the second review of
            // the fix round).
            (Some("\t\r\n"), PictureOverride::Defaults),
            (Some(" \u{a0}"), PictureOverride::Cpu),
            (Some("\u{202f}"), PictureOverride::Cpu),
            (Some("\u{3000}"), PictureOverride::Cpu),
            (Some("\u{a0}nocopy"), PictureOverride::Cpu),
            (Some("\u{feff}convert"), PictureOverride::Cpu),
            (Some("сpu"), PictureOverride::Cpu),
            // ASCII whitespace around a word is trimmed, for each word.
            (Some(" convert "), PictureOverride::Convert),
            (Some("\tnocopy\n"), PictureOverride::NoCopy),
        ];
        for (value, expected) in cases {
            assert_eq!(PictureOverride::parse(value), expected, "{value:?}");
        }
    }

    // A value that is not text cannot say "cpu", so it is the off switch
    // too, as any unknown value is (the review of the fix round).
    #[test]
    fn a_value_that_is_not_text_is_the_off_switch() {
        assert_eq!(PictureOverride::parse_os(None), PictureOverride::Defaults);
        assert_eq!(
            PictureOverride::parse_os(Some(std::ffi::OsString::from("nocopy"))),
            PictureOverride::NoCopy
        );
        assert_eq!(
            PictureOverride::parse_os(Some(not_text())),
            PictureOverride::Cpu
        );
    }

    /// A value of the variable that is not Unicode: an unpaired surrogate
    /// on Windows, a byte outside UTF-8 elsewhere.
    fn not_text() -> std::ffi::OsString {
        #[cfg(windows)]
        let value = std::os::windows::ffi::OsStringExt::from_wide(&[0xD800]);
        #[cfg(unix)]
        let value = std::os::unix::ffi::OsStringExt::from_vec(vec![0xFF]);
        #[cfg(not(any(windows, unix)))]
        let value = std::ffi::OsString::from("off");
        value
    }

    // No picture path without H.264 in force (requirement 4.4: it follows
    // the policy, it does not make it).
    #[test]
    fn only_an_h264_choice_in_force_has_a_codec() {
        let cases = [
            (GraphicsChoice::Automatic, None),
            (GraphicsChoice::RemoteFx, None),
            (GraphicsChoice::Avc420, Some(H264Codec::Avc420)),
            (GraphicsChoice::Avc444, Some(H264Codec::Avc444)),
        ];
        for (choice, codec) in cases {
            assert_eq!(
                H264Codec::in_force(CodecPolicy::new(choice)),
                codec,
                "{choice:?}"
            );
        }
    }

    #[test]
    fn the_log_line_names_the_path_and_the_reason() {
        let cases = [
            (
                choice(
                    PicturePath::CpuConversion,
                    PictureReason::PlatformDefault(H264Codec::Avc444),
                ),
                "conversion on the CPU (the default for AVC444 on this platform)",
            ),
            (
                choice(PicturePath::CpuConversion, PictureReason::Canvas),
                "conversion on the CPU (the canvas shows the session)",
            ),
            (
                choice(PicturePath::GpuConversion, PictureReason::Requested),
                "conversion on the GPU (chosen with ONE_ONE_H264_PICTURE)",
            ),
            (
                choice(PicturePath::GpuConversion, PictureReason::NoDecoderSurfaces),
                "conversion on the GPU (the decoder hands over planes in main memory)",
            ),
            (
                choice(PicturePath::NoCopy, PictureReason::Requested),
                "no copy (chosen with ONE_ONE_H264_PICTURE)",
            ),
            (
                PictureChoice::import_failed(ImportError::NotSupported),
                "conversion on the GPU (the layer could not import the decoder's pictures (the \
                 layer cannot import decoder pictures on this platform yet))",
            ),
            (
                PictureChoice::left_gpu(GpuExit::ImportFailed(ImportError::NoHandle)),
                "conversion on the CPU (left the GPU: the layer could not import the decoder's \
                 pictures (the decoder's picture has no handle the layer can open))",
            ),
            (
                choice(
                    PicturePath::CpuConversion,
                    PictureReason::NoHardwareDecoder(HardwareAbsent::NotTried(
                        Skipped::FailedOnHost,
                    )),
                ),
                "conversion on the CPU (the hardware decoder failed earlier on this host)",
            ),
            (
                choice(
                    PicturePath::CpuConversion,
                    PictureReason::NoHardwareDecoder(HardwareAbsent::NotTried(Skipped::NoAdapter)),
                ),
                "conversion on the CPU (hardware decoder not tried: the native layer has no GPU \
                 device yet)",
            ),
            (
                choice(
                    PicturePath::GpuConversion,
                    PictureReason::NoHardwareDecoder(HardwareAbsent::NotMade(
                        NotAvailable::NotBuilt,
                    )),
                ),
                "conversion on the GPU (no hardware decoder: no hardware decoder is built for \
                 this platform yet)",
            ),
        ];
        for (choice, line) in cases {
            assert_eq!(choice.to_string(), line);
        }
    }

    // Task 7.3: where the search found no hardware decoder although no copy
    // would have been the path, the path stays what a decoder of planes
    // gets, and only its reason, "the decoder hands over planes", says why
    // there is none; every other reason is the truer one and stays.
    #[test]
    fn without_a_hardware_decoder_the_reason_says_why() {
        let why = HardwareAbsent::NotTried(Skipped::FailedOnHost);
        for path in [
            PicturePath::CpuConversion,
            PicturePath::GpuConversion,
            PicturePath::NoCopy,
        ] {
            assert_eq!(
                choice(path, PictureReason::NoDecoderSurfaces).without_hardware(why),
                choice(path, PictureReason::NoHardwareDecoder(why))
            );
            for reason in [
                PictureReason::Canvas,
                PictureReason::Requested,
                PictureReason::PlatformDefault(H264Codec::Avc420),
                PictureReason::ImportFailed(ImportError::NoHandle),
                PictureReason::RgbaOnly,
            ] {
                assert_eq!(
                    choice(path, reason).without_hardware(why),
                    choice(path, reason)
                );
            }
        }
    }

    // Task 7.3 and the Windows default: once the layer could not import a
    // hardware decoder's pictures they take the next path the override or
    // the defaults allow: conversion on the GPU with `nocopy` or where it is
    // a default, today's path where only no copy is (Windows).
    #[test]
    fn after_a_failed_import_the_pictures_take_the_next_allowed_path() {
        for codec in CODECS {
            for platform in PLATFORMS {
                let conditions = |requested| PictureConditions {
                    display: Path::Native,
                    requested,
                    defaults: PictureDefaults::of(platform),
                    ..PictureConditions::canvas()
                };
                assert_eq!(
                    conditions(PictureOverride::NoCopy).after_import_failure(codec),
                    ImportFallback::GpuConversion,
                    "{platform:?}"
                );
                // Conversion on the GPU is no platform's default: today's
                // path (on Windows, where no copy is; elsewhere no hardware
                // decoder is made by default).
                assert_eq!(
                    conditions(PictureOverride::Defaults).after_import_failure(codec),
                    ImportFallback::CpuConversion,
                    "{platform:?}"
                );
            }
            for steps in all_step_defaults() {
                let conditions = PictureConditions {
                    display: Path::Native,
                    defaults: defaults(codec, steps),
                    ..PictureConditions::canvas()
                };
                assert_eq!(
                    conditions.after_import_failure(codec),
                    match steps.conversion {
                        Adoption::Adopted => ImportFallback::GpuConversion,
                        Adoption::NotAdopted => ImportFallback::CpuConversion,
                    },
                    "{steps:?}"
                );
            }
        }
    }

    // Requirement 6.1 (tasks 3.7, 4.2 and 7.2): conversion on the GPU is in
    // effect on a session with a frame store, and no copy where the decoder
    // hands over surfaces, for AVC420 and AVC444 alike; a session without a
    // store converts on the CPU, no copy from a decoder of planes falls to
    // conversion on the GPU, and today's path stays as chosen. Each says
    // why.
    #[test]
    fn in_effect_with_a_frame_store_is_converted_on_the_gpu() {
        use FrameStore::{Absent, Present};
        use PictureOutput::{Planes, Surfaces};
        let reasons = [
            PictureReason::Canvas,
            PictureReason::Requested,
            PictureReason::NoDecoderSurfaces,
            PictureReason::PlatformDefault(H264Codec::Avc420),
            PictureReason::PlatformDefault(H264Codec::Avc444),
        ];
        for reason in reasons {
            let cpu = choice(PicturePath::CpuConversion, reason);
            let gpu = choice(PicturePath::GpuConversion, reason);
            let no_copy = choice(PicturePath::NoCopy, reason);
            for store in [Present, Absent] {
                for output in OUTPUTS {
                    assert_eq!(cpu.in_effect(store, output), cpu, "{cpu}");
                }
            }
            for output in OUTPUTS {
                assert_eq!(gpu.in_effect(Present, output), gpu);
            }
            assert_eq!(no_copy.in_effect(Present, Surfaces), no_copy);
            assert_eq!(
                no_copy.in_effect(Present, Planes),
                choice(PicturePath::GpuConversion, PictureReason::NoDecoderSurfaces)
            );
            for chosen in [gpu, no_copy] {
                for output in OUTPUTS {
                    assert_eq!(
                        chosen.in_effect(Absent, output),
                        choice(PicturePath::CpuConversion, PictureReason::NoFrameStore),
                        "{chosen}"
                    );
                }
            }
        }
        let requested = choice(PicturePath::GpuConversion, PictureReason::Requested);
        let no_copy = choice(PicturePath::NoCopy, PictureReason::Requested);
        let lines = [
            (
                requested.in_effect(Present, Planes),
                "conversion on the GPU (chosen with ONE_ONE_H264_PICTURE)",
            ),
            (
                no_copy.in_effect(Present, Surfaces),
                "no copy (chosen with ONE_ONE_H264_PICTURE)",
            ),
            (
                no_copy.in_effect(Present, Planes),
                "conversion on the GPU (the decoder hands over planes in main memory)",
            ),
            (
                requested.in_effect(Absent, Planes),
                "conversion on the CPU (the session has no frame store on the native layer)",
            ),
        ];
        for (choice, line) in lines {
            assert_eq!(choice.to_string(), line);
        }
    }

    // Task 4.2: without `ONE_ONE_H264_PICTURE`, AVC444 stays on the CPU on
    // every platform but Windows, on the native layer too, whatever the
    // decoder hands over, for the reason that is true: the platform's
    // default for AVC444, which changes only with a measurement (tasks 4.3,
    // 8.4). On Windows (maintainer, 8 December 2026) a decoder of surfaces
    // takes no copy as the default, and a decoder of planes today's path.
    // The override gives the GPU paths for AVC444 as for AVC420.
    #[test]
    fn avc444_stays_on_the_cpu_by_default_and_takes_the_gpu_when_asked() {
        for platform in PLATFORMS {
            for output in OUTPUTS {
                let facts = |requested| PictureFacts {
                    display: Path::Native,
                    codec: H264Codec::Avc444,
                    output,
                    defaults: PictureDefaults::of(platform),
                    requested,
                    imports: Imports::NoneFailed,
                };
                let default = choose_picture_path(&facts(PictureOverride::Defaults));
                let (expected, line) = match (platform, output) {
                    (Platform::Windows | Platform::MacOs, PictureOutput::Surfaces) => (
                        choice(
                            PicturePath::NoCopy,
                            PictureReason::PlatformDefault(H264Codec::Avc444),
                        ),
                        "no copy (the default for AVC444 on this platform)",
                    ),
                    (Platform::Windows | Platform::MacOs, PictureOutput::Planes) => (
                        choice(PicturePath::CpuConversion, PictureReason::NoDecoderSurfaces),
                        "conversion on the CPU (the decoder hands over planes in main memory)",
                    ),
                    (Platform::Linux | Platform::Other, _) => (
                        choice(
                            PicturePath::CpuConversion,
                            PictureReason::PlatformDefault(H264Codec::Avc444),
                        ),
                        "conversion on the CPU (the default for AVC444 on this platform)",
                    ),
                };
                assert_eq!(default, expected, "{platform:?}, {output:?}");
                assert_eq!(default.to_string(), line);
                assert_eq!(
                    choose_picture_path(&facts(PictureOverride::Convert)).path,
                    PicturePath::GpuConversion
                );
                let no_copy = choose_picture_path(&facts(PictureOverride::NoCopy)).path;
                assert_eq!(
                    no_copy,
                    match output {
                        PictureOutput::Surfaces => PicturePath::NoCopy,
                        PictureOutput::Planes => PicturePath::GpuConversion,
                    }
                );
            }
        }
    }

    // Task 7.2 (requirements 3.4, 4.1): the decoder search tries the
    // hardware decoder exactly where no copy would be the path for a decoder
    // of surfaces, with a frame store and a known adapter, and (task 7.3) on
    // a host where it did not fail earlier; AVC420 and, since task 4.2,
    // AVC444 alike.
    #[test]
    fn the_hardware_decoder_is_tried_only_where_no_copy_would_be_the_path() {
        use FrameStore::{Absent, Present};
        let adapters = [RenderAdapter::NotYet, RenderAdapter::Unnamed];
        let hosts = [HostDecoder::Usable, HostDecoder::FailedEarlier];
        for display in DISPLAYS {
            for requested in OVERRIDES {
                for steps in all_step_defaults() {
                    for imports in IMPORTS {
                        for store in [Present, Absent] {
                            for adapter in adapters {
                                for host in hosts {
                                    for codec in CODECS {
                                        let conditions = PictureConditions {
                                            display,
                                            requested,
                                            defaults: defaults(codec, steps),
                                            adapter,
                                            store,
                                            imports,
                                            host,
                                        };
                                        let no_copy = choose_picture_path(
                                            &conditions.facts(codec, PictureOutput::Surfaces),
                                        )
                                        .path
                                            == PicturePath::NoCopy;
                                        let expected = match (no_copy, host, store, adapter) {
                                            (false, _, _, _) => {
                                                HardwareSearch::Skip(Skipped::NotChosen)
                                            }
                                            (true, HostDecoder::FailedEarlier, _, _) => {
                                                HardwareSearch::Skip(Skipped::FailedOnHost)
                                            }
                                            (true, HostDecoder::Usable, Absent, _) => {
                                                HardwareSearch::Skip(Skipped::NoFrameStore)
                                            }
                                            (
                                                true,
                                                HostDecoder::Usable,
                                                Present,
                                                RenderAdapter::NotYet,
                                            ) => HardwareSearch::Skip(Skipped::NoAdapter),
                                            (true, HostDecoder::Usable, Present, adapter) => {
                                                HardwareSearch::Try(adapter)
                                            }
                                        };
                                        assert_eq!(
                                            conditions.hardware_search(codec),
                                            expected,
                                            "{conditions:?} {codec:?}"
                                        );
                                        if let HardwareSearch::Try(_) = expected {
                                            assert_eq!(display, Path::Native);
                                            assert_eq!(imports, Imports::NoneFailed);
                                            assert_eq!(host, HostDecoder::Usable);
                                            assert!(
                                                requested == PictureOverride::NoCopy
                                                    || (requested == PictureOverride::Defaults
                                                        && steps.no_copy == Adoption::Adopted)
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Unset, each platform's defaults decide: Windows and macOS try it
        // (the maintainer's decisions of 8 and 10 December 2026), the
        // others never.
        let native = |platform| PictureConditions {
            display: Path::Native,
            store: Present,
            adapter: RenderAdapter::Unnamed,
            defaults: PictureDefaults::of(platform),
            ..PictureConditions::canvas()
        };
        for platform in PLATFORMS {
            let expected = match platform {
                Platform::Windows | Platform::MacOs => HardwareSearch::Try(RenderAdapter::Unnamed),
                Platform::Linux | Platform::Other => HardwareSearch::Skip(Skipped::NotChosen),
            };
            for codec in CODECS {
                assert_eq!(
                    native(platform).hardware_search(codec),
                    expected,
                    "{platform:?} {codec:?}"
                );
                // `cpu` turns it off everywhere.
                let off = PictureConditions {
                    requested: PictureOverride::Cpu,
                    ..native(platform)
                };
                assert_eq!(
                    off.hardware_search(codec),
                    HardwareSearch::Skip(Skipped::NotChosen),
                    "{platform:?} {codec:?}"
                );
                // Asked for no copy, AVC444 tries it as AVC420 does (task
                // 4.2), on every platform.
                let asked = PictureConditions {
                    requested: PictureOverride::NoCopy,
                    ..native(platform)
                };
                assert_eq!(
                    asked.hardware_search(codec),
                    HardwareSearch::Try(RenderAdapter::Unnamed)
                );
            }
        }
    }

    // Task 7.2: a connection reads its session's frame store for a failed
    // import; the store keeps it, so every later connection reads it too.
    // Task 7.3: and it takes its host's hardware decoder as it is given.
    #[test]
    fn a_connection_reads_the_imports_and_the_adapter_where_it_starts() {
        let showing = Showing {
            path: Path::Native,
            adapter: RenderAdapter::Unnamed,
        };
        let without = PictureConditions::for_connection(showing, None, HostDecoder::Usable);
        assert_eq!(
            (
                without.display,
                without.adapter,
                without.store,
                without.imports,
                without.host,
                without.defaults
            ),
            (
                Path::Native,
                RenderAdapter::Unnamed,
                FrameStore::Absent,
                Imports::NoneFailed,
                HostDecoder::Usable,
                PictureDefaults::of(Platform::current())
            )
        );
        let failed = PictureConditions::for_connection(showing, None, HostDecoder::FailedEarlier);
        assert_eq!(failed.host, HostDecoder::FailedEarlier);
        let store = SharedFrame::new(4, 4);
        let weak = std::sync::Arc::downgrade(&store);
        let fresh = PictureConditions::for_connection(showing, Some(&weak), HostDecoder::Usable);
        assert_eq!(
            (fresh.store, fresh.imports),
            (FrameStore::Present, Imports::NoneFailed)
        );
        store.record_import_failure(ImportError::NoHandle);
        store.record_import_failure(ImportError::NotSupported);
        for _ in 0..2 {
            let after =
                PictureConditions::for_connection(showing, Some(&weak), HostDecoder::Usable);
            assert_eq!(after.imports, Imports::Failed(ImportError::NoHandle));
        }
        drop(store);
        let gone = PictureConditions::for_connection(showing, Some(&weak), HostDecoder::Usable);
        assert_eq!(
            (gone.store, gone.imports),
            (FrameStore::Absent, Imports::NoneFailed)
        );
    }

    // Requirement 5.4: a connection that leaves the GPU converts on the CPU
    // and the details say why.
    #[test]
    fn leaving_the_gpu_converts_on_the_cpu_and_says_why() {
        let lines = [
            (
                GpuExit::TooManyReadBacks,
                "conversion on the CPU (left the GPU: too many read-backs)",
            ),
            (
                GpuExit::ReadBack(ReadBackFailure::TimedOut),
                "conversion on the CPU (left the GPU: a read-back failed (the renderer did not \
                 answer in time))",
            ),
            (
                GpuExit::PicturesRefused,
                "conversion on the CPU (left the GPU: the frame store refused pictures)",
            ),
            (
                GpuExit::FrameStoreGone,
                "conversion on the CPU (left the GPU: the session's frame store is gone)",
            ),
            (
                GpuExit::Canvas,
                "conversion on the CPU (left the GPU: the canvas shows the session)",
            ),
        ];
        for (exit, line) in lines {
            let left = PictureChoice::left_gpu(exit);
            assert_eq!(left.path, PicturePath::CpuConversion);
            assert_eq!(left.reason, PictureReason::LeftGpu(exit));
            assert_eq!(left.to_string(), line);
        }
        let failures = [
            (ReadBackError::NoRenderer, ReadBackFailure::NoRenderer),
            (ReadBackError::NoPicture, ReadBackFailure::NoPicture),
            (ReadBackError::TimedOut, ReadBackFailure::TimedOut),
            (ReadBackError::Gpu("lost".into()), ReadBackFailure::Gpu),
        ];
        for (error, failure) in failures {
            assert_eq!(ReadBackFailure::from(&error), failure);
        }
    }

    // Tasks 2.4 and 2.5: with a decoder that returns RGBA only the tap does
    // not take the pictures; the upstream client converts them on the CPU
    // and the reason says why. A choice of today's path keeps its own
    // reason.
    #[test]
    fn with_an_rgba_only_decoder_the_reason_says_why_the_cpu_converts() {
        let today = choice(PicturePath::CpuConversion, PictureReason::Canvas);
        assert_eq!(today.for_rgba_only_decoder(), today);
        for chosen in [PicturePath::GpuConversion, PicturePath::NoCopy] {
            assert_eq!(
                choice(chosen, PictureReason::Requested).for_rgba_only_decoder(),
                choice(PicturePath::CpuConversion, PictureReason::RgbaOnly)
            );
        }
        assert_eq!(
            choice(PicturePath::GpuConversion, PictureReason::Requested)
                .for_rgba_only_decoder()
                .to_string(),
            "conversion on the CPU (the decoder returns RGBA only)"
        );
    }
}

//! The differential harness of the graphics tap (spec rdp-h264-zero-copy,
//! design "GfxTap", Validation): the same channel payloads go to an upstream
//! `GraphicsPipelineClient` alone and to a [`GfxTap`] in front of an
//! identically built client, and the outcome of every step is compared.
//!
//! An outcome is everything a user of the channel can observe: the replies as
//! encoded bytes (or the kind and cause of the error), what
//! `composite_graphics_pipeline` puts into a session image, the handler's
//! callbacks with their arguments, the H.264 decoder's calls, and the count
//! of dropped updates.
//!
//! One part is normalized: the codec of a bitmap callback is recorded as the
//! handler reports it, through [`UpdateCodec`], as 1-1's handler does. The tap
//! writes the H.264 pictures it decodes into the upstream surfaces as
//! uncompressed updates, which upstream tags `Uncompressed`; the surface,
//! the rectangle, the pixels and the order of those callbacks are compared as
//! they come.
//!
//! No recorded graphics streams exist in the repository (the spike's H.264
//! files are bitstreams, not graphics channel messages), so the streams are
//! built with upstream's encoders and ZGFX compressor ([`ServerStream`]).

use std::sync::{Arc, Mutex};

use ironrdp_core::{WriteBuf, encode_buf};
use ironrdp_dvc::{DvcMessage, DvcProcessor};
use ironrdp_egfx::client::{
    BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler, Surface,
};
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{
    CacheImportReplyPdu, CacheToSurfacePdu, CapabilitySet, Codec1Type, DeleteEncodingContextPdu,
    EvictCacheEntryPdu, GfxPdu, MapSurfaceToScaledOutputPdu, MapSurfaceToScaledWindowPdu,
    MapSurfaceToWindowPdu, PixelFormat, SolidFillPdu, SurfaceToCachePdu, SurfaceToSurfacePdu,
    WireToSurface2Pdu,
};
use ironrdp_graphics::image_processing::PixelFormat as ImageFormat;
use ironrdp_graphics::zgfx::{
    CompressionMode, Compressor, compress_and_wrap_egfx, wrap_uncompressed_recorded,
};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use ironrdp_session::composite_graphics_pipeline;
use ironrdp_session::image::DecodedImage;

use super::tap::{GfxTap, UpdateCodec};
use crate::rdp::codec_policy::CodecPolicy;
use crate::rdp::h264::connection::ReadyDecoder;
use crate::rdp::h264::picture::{PictureDecoder, PlanesDecoder};
use crate::store::connections::GraphicsChoice;

/// The dynamic channel id the scripted server gives the graphics channel.
const CHANNEL_ID: u32 = 7;
/// The session image before the first graphics reset sizes it.
const INITIAL_IMAGE: (u16, u16) = (64, 64);

/// A log shared between a recorder inside a pipeline and the harness.
#[derive(Debug)]
pub(crate) struct Log<T>(Arc<Mutex<Vec<T>>>);

impl<T> Log<T> {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    fn share(&self) -> Self {
        Self(Arc::clone(&self.0))
    }

    fn push(&self, entry: T) {
        self.0.lock().expect("log lock").push(entry);
    }

    /// Everything logged since the last call.
    fn take(&self) -> Vec<T> {
        std::mem::take(&mut *self.0.lock().expect("log lock"))
    }
}

/// Pixel bytes: compared in full, shown by length and checksum.
#[derive(Clone, PartialEq)]
pub(crate) struct Pixels(pub(crate) Vec<u8>);

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let checksum = self.0.iter().fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
        });
        write!(f, "{} bytes, FNV-1a {checksum:#010x}", self.0.len())
    }
}

/// One callback of `GraphicsPipelineHandler`, with its arguments.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Call {
    CapabilitiesConfirmed(CapabilitySet),
    ResetGraphics {
        width: u32,
        height: u32,
    },
    ResetGraphicsRejected {
        width: u32,
        height: u32,
    },
    SurfaceCreated {
        id: u16,
        width: u16,
        height: u16,
        pixel_format: PixelFormat,
        is_mapped: bool,
        origin: (u32, u32),
    },
    SurfaceDeleted(u16),
    SurfaceMapped {
        id: u16,
        x: u32,
        y: u32,
    },
    BitmapUpdated {
        surface_id: u16,
        destination: ExclusiveRectangle,
        codec: Codec1Type,
        rgba: Pixels,
        width: u16,
        height: u16,
    },
    FrameComplete(u32),
    Close,
    /// A callback that hands over a PDU, as the matching `GfxPdu` variant.
    Pdu(GfxPdu),
    /// `on_unhandled_pdu`.
    Unhandled(GfxPdu),
}

/// One call of the H.264 decoder, with the access unit it was given.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DecoderCall {
    Decode(Vec<u8>),
    DecodeYuv420(Vec<u8>),
    WaitUntilReady,
    Reset,
}

/// What a side's handler advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Advertised {
    /// Upstream's default sets.
    UpstreamDefault,
    /// The sets 1-1 advertises for a host set to this value.
    Policy(GraphicsChoice),
}

/// A handler that logs every callback, the bitmaps' codecs as
/// [`UpdateCodec`] reports them, and advertises `advertised`.
struct RecordingHandler {
    calls: Log<Call>,
    codec: UpdateCodec,
    advertised: Advertised,
}

impl GraphicsPipelineHandler for RecordingHandler {
    fn capabilities(&self) -> Vec<CapabilitySet> {
        match self.advertised {
            Advertised::UpstreamDefault => {
                struct Default;
                impl GraphicsPipelineHandler for Default {}
                Default.capabilities()
            }
            Advertised::Policy(choice) => CodecPolicy::new(choice).egfx_caps(),
        }
    }

    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        self.calls.push(Call::CapabilitiesConfirmed(caps.clone()));
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        self.calls.push(Call::ResetGraphics { width, height });
    }

    fn on_reset_graphics_rejected(&mut self, width: u32, height: u32) {
        self.calls
            .push(Call::ResetGraphicsRejected { width, height });
    }

    fn on_surface_created(&mut self, surface: &Surface) {
        self.calls.push(Call::SurfaceCreated {
            id: surface.id,
            width: surface.width,
            height: surface.height,
            pixel_format: surface.pixel_format,
            is_mapped: surface.is_mapped,
            origin: (surface.output_origin_x, surface.output_origin_y),
        });
    }

    fn on_surface_deleted(&mut self, surface_id: u16) {
        self.calls.push(Call::SurfaceDeleted(surface_id));
    }

    fn on_surface_mapped(&mut self, surface_id: u16, origin_x: u32, origin_y: u32) {
        self.calls.push(Call::SurfaceMapped {
            id: surface_id,
            x: origin_x,
            y: origin_y,
        });
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        self.calls.push(Call::BitmapUpdated {
            surface_id: update.surface_id,
            destination: update.destination_rectangle.clone(),
            codec: self.codec.of(update),
            rgba: Pixels(update.data.clone()),
            width: update.width,
            height: update.height,
        });
    }

    fn on_frame_complete(&mut self, frame_id: u32) {
        self.calls.push(Call::FrameComplete(frame_id));
    }

    fn on_close(&mut self) {
        self.calls.push(Call::Close);
    }

    fn on_solid_fill(&mut self, pdu: &SolidFillPdu) {
        self.calls.push(Call::Pdu(GfxPdu::SolidFill(pdu.clone())));
    }

    fn on_surface_to_surface(&mut self, pdu: &SurfaceToSurfacePdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::SurfaceToSurface(pdu.clone())));
    }

    fn on_surface_to_cache(&mut self, pdu: &SurfaceToCachePdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::SurfaceToCache(pdu.clone())));
    }

    fn on_cache_to_surface(&mut self, pdu: &CacheToSurfacePdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::CacheToSurface(pdu.clone())));
    }

    fn on_evict_cache_entry(&mut self, pdu: &EvictCacheEntryPdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::EvictCacheEntry(pdu.clone())));
    }

    fn on_map_surface_to_window(&mut self, pdu: &MapSurfaceToWindowPdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::MapSurfaceToWindow(pdu.clone())));
    }

    fn on_map_surface_to_scaled_output(&mut self, pdu: &MapSurfaceToScaledOutputPdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::MapSurfaceToScaledOutput(pdu.clone())));
    }

    fn on_map_surface_to_scaled_window(&mut self, pdu: &MapSurfaceToScaledWindowPdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::MapSurfaceToScaledWindow(pdu.clone())));
    }

    fn on_wire_to_surface2(&mut self, pdu: &WireToSurface2Pdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::WireToSurface2(pdu.clone())));
    }

    fn on_delete_encoding_context(&mut self, pdu: &DeleteEncodingContextPdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::DeleteEncodingContext(pdu.clone())));
    }

    fn on_cache_import_reply(&mut self, pdu: &CacheImportReplyPdu) {
        self.calls
            .push(Call::Pdu(GfxPdu::CacheImportReply(pdu.clone())));
    }

    fn on_unhandled_pdu(&mut self, pdu: &GfxPdu) {
        self.calls.push(Call::Unhandled(pdu.clone()));
    }
}

/// An access unit the fake decoder fails on: its first byte.
pub(crate) const FAILING: u8 = 0xEE;

/// Whether a fake decoder is ready when the channel opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    Ready,
    NotReady,
}

/// A fake H.264 decoder that returns YUV 4:2:0 planes (`decode_yuv420`), as
/// Cisco's decoder does: the only kind the tap owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fake {
    /// The size of every picture, which may differ from any surface's.
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) readiness: Readiness,
}

impl Fake {
    /// A ready decoder of `width` x `height` planes.
    pub(crate) fn planes(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            readiness: Readiness::Ready,
        }
    }
}

/// A stand-in for an H.264 decoder that logs its calls. Each picture's
/// samples depend on the access unit and on the number of pictures before
/// it, as a real decoder's state does, so a reordered, repeated or skipped
/// call changes the pixels as well as the log. Planes have rows padded past
/// the picture's width, as decoders align them. An access unit starting with
/// [`FAILING`] fails.
struct RecordingDecoder {
    calls: Log<DecoderCall>,
    fake: Fake,
    pictures: usize,
}

impl RecordingDecoder {
    /// The next picture's seed; `None` for a failing access unit.
    fn next(&mut self, data: &[u8]) -> Option<usize> {
        self.pictures += 1;
        if data.first() == Some(&FAILING) {
            return None;
        }
        Some(data.iter().fold(self.pictures, |seed, byte| {
            seed.wrapping_mul(31).wrapping_add(usize::from(*byte))
        }))
    }
}

impl H264Decoder for RecordingDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.calls.push(DecoderCall::Decode(data.to_vec()));
        let seed = self
            .next(data)
            .ok_or_else(|| DecoderError::msg("fake decoder failure"))?;
        let len = usize::from(self.fake.width) * usize::from(self.fake.height) * 4;
        let rgba = (0..len)
            .map(|i| {
                if i % 4 == 3 {
                    255
                } else {
                    (seed.wrapping_add(i * 7) % 256) as u8
                }
            })
            .collect();
        Ok(DecodedFrame::new(
            rgba,
            u32::from(self.fake.width),
            u32::from(self.fake.height),
        ))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.calls.push(DecoderCall::DecodeYuv420(data.to_vec()));
        let seed = self
            .next(data)
            .ok_or_else(|| DecoderError::msg("fake decoder failure"))?;
        let (w, h) = (usize::from(self.fake.width), usize::from(self.fake.height));
        let (luma_stride, chroma_stride) = (w + 7, w.div_ceil(2) + 3);
        let plane = |len: usize, step: usize| -> Vec<u8> {
            (0..len)
                .map(|i| (seed.wrapping_add(i * step) % 256) as u8)
                .collect()
        };
        let chroma_len = chroma_stride * h.div_ceil(2);
        Yuv420Frame::new(
            self.fake.width,
            self.fake.height,
            plane(luma_stride * h, 7),
            luma_stride,
            plane(chroma_len, 13),
            plane(chroma_len, 29),
            chroma_stride,
        )
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    fn wait_until_ready(&mut self) -> bool {
        self.calls.push(DecoderCall::WaitUntilReady);
        self.fake.readiness == Readiness::Ready
    }

    fn reset(&mut self) {
        self.calls.push(DecoderCall::Reset);
    }
}

/// The H.264 decoder of each side: upstream alone owns one, the tap an
/// identical one wrapped as a picture decoder.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Decoder {
    None,
    /// The same fake on both sides.
    Same(Fake),
}

/// Why a step was rejected: the error kind and the cause upstream gave.
#[derive(Debug, PartialEq)]
pub(crate) struct Rejection {
    pub(crate) kind: String,
    pub(crate) cause: Option<String>,
}

/// What `composite_graphics_pipeline` did to the session image.
#[derive(Debug, PartialEq)]
pub(crate) struct Composited {
    pub(crate) reset: bool,
    pub(crate) region: Option<InclusiveRectangle>,
    pub(crate) regions: Vec<InclusiveRectangle>,
    pub(crate) window_updates: String,
    pub(crate) size: (u16, u16),
    pub(crate) image: Pixels,
}

/// Everything observable after one step on one side.
#[derive(Debug, PartialEq)]
pub(crate) struct Outcome {
    /// The replies, each encoded on its own.
    pub(crate) replies: Result<Vec<Vec<u8>>, Rejection>,
    pub(crate) composited: Composited,
    pub(crate) calls: Vec<Call>,
    pub(crate) decoder_calls: Vec<DecoderCall>,
    /// The lifetime count of updates dropped after a decoding failure.
    pub(crate) dropped: u64,
}

/// The outcomes of one step on both sides.
#[derive(Debug)]
pub(crate) struct Step {
    pub(crate) direct: Outcome,
    pub(crate) tap: Outcome,
}

impl Step {
    /// Asserts that the tap behaved as the upstream client alone; returns the
    /// common outcome.
    #[track_caller]
    pub(crate) fn assert_same(&self) -> &Outcome {
        assert_eq!(self.direct, self.tap, "the tap differs from upstream alone");
        &self.direct
    }
}

/// What one side's recorders saw, and its session image.
struct Observed {
    calls: Log<Call>,
    decoder_calls: Log<DecoderCall>,
    image: DecodedImage,
}

impl Observed {
    fn new() -> Self {
        let (width, height) = INITIAL_IMAGE;
        Self {
            calls: Log::new(),
            decoder_calls: Log::new(),
            image: DecodedImage::new(ImageFormat::RgbA32, width, height),
        }
    }

    /// A handler that logs into these recorders.
    fn handler(
        &self,
        codec: UpdateCodec,
        advertised: Advertised,
    ) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(RecordingHandler {
            calls: self.calls.share(),
            codec,
            advertised,
        })
    }

    /// A fake decoder that logs into these recorders.
    fn decoder(&self, fake: Fake) -> RecordingDecoder {
        RecordingDecoder {
            calls: self.decoder_calls.share(),
            fake,
            pictures: 0,
        }
    }

    fn outcome(
        &mut self,
        replies: PduResult<Vec<DvcMessage>>,
        pipeline: &mut GraphicsPipelineClient,
        dropped: u64,
    ) -> Outcome {
        let composited = composite_graphics_pipeline(pipeline, &mut self.image)
            .expect("the pipeline composites into the image");
        Outcome {
            replies: replies
                .map(|messages| messages.iter().map(encoded).collect())
                .map_err(|error| Rejection {
                    kind: format!("{:?}", error.kind()),
                    cause: std::error::Error::source(&error).map(ToString::to_string),
                }),
            composited: Composited {
                reset: composited.reset,
                region: composited.region,
                regions: composited.regions,
                window_updates: format!("{:?}", composited.window_updates),
                size: (self.image.width(), self.image.height()),
                image: Pixels(self.image.data().to_vec()),
            },
            calls: self.calls.take(),
            decoder_calls: self.decoder_calls.take(),
            dropped,
        }
    }
}

fn encoded(message: &DvcMessage) -> Vec<u8> {
    let mut buf = WriteBuf::new();
    encode_buf(message.as_ref(), &mut buf).expect("a reply encodes");
    buf.filled().to_vec()
}

/// `decoder` as the tap owns it.
pub(crate) fn picture_decoder(decoder: Box<dyn H264Decoder>) -> Box<dyn PictureDecoder> {
    let ready = ReadyDecoder {
        name: "Test decoder".into(),
        decoder,
    };
    match PlanesDecoder::new(ready) {
        Ok(planes) => Box::new(planes),
        Err(refused) => panic!("the tap owns only a decoder with planes: {refused}"),
    }
}

/// An upstream client alone and a tap in front of an identical one.
pub(crate) struct Differential {
    direct: GraphicsPipelineClient,
    direct_observed: Observed,
    tap: GfxTap,
    tap_observed: Observed,
}

impl Differential {
    /// Upstream alone owns the direct fake, the tap its own. With a decoder,
    /// both handlers advertise 1-1's AVC420 sets, otherwise upstream's
    /// default sets.
    pub(crate) fn new(decoder: Decoder) -> Self {
        let advertised = match decoder {
            Decoder::None => Advertised::UpstreamDefault,
            Decoder::Same(_) => Advertised::Policy(GraphicsChoice::Avc420),
        };
        Self::observing(decoder, advertised)
    }

    /// As [`Differential::new`], with both handlers advertising 1-1's sets
    /// for a host set to `choice`.
    pub(crate) fn advertising(decoder: Decoder, choice: GraphicsChoice) -> Self {
        Self::observing(decoder, Advertised::Policy(choice))
    }

    fn observing(decoder: Decoder, advertised: Advertised) -> Self {
        let (direct_observed, tap_observed) = (Observed::new(), Observed::new());
        let fake = match decoder {
            Decoder::None => None,
            Decoder::Same(fake) => Some(fake),
        };
        let direct =
            fake.map(|fake| -> Box<dyn H264Decoder> { Box::new(direct_observed.decoder(fake)) });
        let tap = fake.map(|fake| picture_decoder(Box::new(tap_observed.decoder(fake))));
        Self::with_observed(direct_observed, direct, tap_observed, tap, advertised)
    }

    /// Upstream alone owns `direct`, the tap `tap`, both unobserved (their
    /// calls are not logged); the handlers advertise 1-1's sets for a host
    /// set to `choice`.
    pub(crate) fn with_decoders(
        direct: Box<dyn H264Decoder>,
        tap: Box<dyn PictureDecoder>,
        choice: GraphicsChoice,
    ) -> Self {
        Self::with_observed(
            Observed::new(),
            Some(direct),
            Observed::new(),
            Some(tap),
            Advertised::Policy(choice),
        )
    }

    fn with_observed(
        direct_observed: Observed,
        direct: Option<Box<dyn H264Decoder>>,
        tap_observed: Observed,
        tap: Option<Box<dyn PictureDecoder>>,
        advertised: Advertised,
    ) -> Self {
        let direct_handler = direct_observed.handler(UpdateCodec::default(), advertised);
        let tap = GfxTap::new(|codec| tap_observed.handler(codec, advertised), tap, None);
        Self {
            direct: GraphicsPipelineClient::new(direct_handler, direct),
            direct_observed,
            tap,
            tap_observed,
        }
    }

    /// The channel opens: both advertise their capabilities.
    pub(crate) fn start(&mut self) -> Step {
        let direct = self.direct.start(CHANNEL_ID);
        let tap = self.tap.start(CHANNEL_ID);
        self.step(direct, tap)
    }

    /// One message of the server, as it arrives on the channel.
    pub(crate) fn send(&mut self, payload: &[u8]) -> Step {
        self.send_timed(payload).0
    }

    /// [`Differential::send`], with the time upstream alone and the tap
    /// each took to process the message.
    pub(crate) fn send_timed(
        &mut self,
        payload: &[u8],
    ) -> (Step, std::time::Duration, std::time::Duration) {
        let started = std::time::Instant::now();
        let direct = self.direct.process(CHANNEL_ID, payload);
        let direct_time = started.elapsed();
        let started = std::time::Instant::now();
        let tap = self.tap.process(CHANNEL_ID, payload);
        let tap_time = started.elapsed();
        (self.step(direct, tap), direct_time, tap_time)
    }

    /// The channel closes.
    pub(crate) fn close(&mut self) -> Step {
        self.direct.close(CHANNEL_ID);
        self.tap.close(CHANNEL_ID);
        self.step(Ok(Vec::new()), Ok(Vec::new()))
    }

    /// Both upstream clients, the direct one first, for calls of the
    /// application such as `request_protocol_reset`.
    pub(crate) fn pipelines(
        &mut self,
    ) -> (&mut GraphicsPipelineClient, &mut GraphicsPipelineClient) {
        (&mut self.direct, self.tap.pipeline_mut())
    }

    /// The sizes of the payloads of pictures the tap handed to its upstream
    /// client since the last call, in order.
    pub(crate) fn picture_payloads(&mut self) -> Vec<usize> {
        self.tap.take_picture_payloads()
    }

    fn step(
        &mut self,
        direct: PduResult<Vec<DvcMessage>>,
        tap: PduResult<Vec<DvcMessage>>,
    ) -> Step {
        let direct_dropped = self.direct.dropped_updates();
        let tap_dropped = self.tap.dropped_updates();
        Step {
            direct: self
                .direct_observed
                .outcome(direct, &mut self.direct, direct_dropped),
            tap: self
                .tap_observed
                .outcome(tap, self.tap.pipeline_mut(), tap_dropped),
        }
    }
}

/// The server's side of a graphics channel: PDUs in, channel payloads out.
///
/// One ZGFX compressor serves the whole stream, and uncompressed messages are
/// recorded in its history as well, as the receiver's history holds them.
pub(crate) struct ServerStream {
    compressor: Compressor,
}

impl ServerStream {
    pub(crate) fn new() -> Self {
        Self {
            compressor: Compressor::new(),
        }
    }

    /// `pdus` encoded one after another: the content of one message.
    pub(crate) fn message(pdus: &[GfxPdu]) -> Vec<u8> {
        let mut buf = WriteBuf::new();
        for pdu in pdus {
            encode_buf(pdu, &mut buf).expect("a graphics PDU encodes");
        }
        buf.filled().to_vec()
    }

    /// One payload holding `pdus` in uncompressed segments.
    pub(crate) fn uncompressed(&mut self, pdus: &[GfxPdu]) -> Vec<u8> {
        self.uncompressed_bytes(&Self::message(pdus))
    }

    /// One payload holding `bytes` in uncompressed segments.
    pub(crate) fn uncompressed_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        wrap_uncompressed_recorded(bytes, &mut self.compressor)
    }

    /// One payload holding `pdus` ZGFX-compressed (segments that compression
    /// would grow by more than upstream allows go uncompressed).
    pub(crate) fn compressed(&mut self, pdus: &[GfxPdu]) -> Vec<u8> {
        compress_and_wrap_egfx(
            &Self::message(pdus),
            &mut self.compressor,
            CompressionMode::Always,
        )
        .expect("ZGFX compression")
    }
}

pub(crate) mod three_way;

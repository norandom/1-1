//! Tests of the decoder seam and its adapter (design "PictureDecoder").

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use ironrdp_egfx::decode::DecodedFrame;

use crate::renderer::picture::PictureSize;

/// Odd and even sizes, a single pixel, single rows and columns.
const SIZES: [(u16, u16); 6] = [(64, 32), (37, 21), (1, 1), (17, 2), (2, 17), (33, 1)];

/// Stands in for an upstream decoder that returns planes: the picture of
/// each access unit has the next of `SIZES`, rows padded past the
/// picture's width as decoders align them, and samples that depend on
/// the unit's bytes and on the units before, as a real decoder's state
/// does. Past the last size it fails.
struct ScriptedDecoder {
    decoded: usize,
}

impl ScriptedDecoder {
    fn new() -> Self {
        Self { decoded: 0 }
    }
}

impl H264Decoder for ScriptedDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(self.decode_yuv420(data)?.to_rgba())
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let Some(&(width, height)) = SIZES.get(self.decoded) else {
            return Err(DecoderError::msg("no picture scripted"));
        };
        let seed = data.iter().fold(self.decoded, |seed, byte| {
            seed.wrapping_mul(31).wrapping_add(usize::from(*byte))
        });
        self.decoded += 1;
        let (w, h) = (usize::from(width), usize::from(height));
        let (luma_stride, chroma_stride) = (w + 7, w.div_ceil(2) + 3);
        let plane = |len: usize, step: usize| -> Vec<u8> {
            (0..len)
                .map(|i| (seed.wrapping_add(i * step) % 256) as u8)
                .collect()
        };
        let chroma_len = chroma_stride * h.div_ceil(2);
        Yuv420Frame::new(
            width,
            height,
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
}

/// An upstream decoder on the RGBA path only.
struct RgbaDecoder;

impl H264Decoder for RgbaDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(DecodedFrame::new(vec![0; 4], 1, 1))
    }
}

fn ready(decoder: impl H264Decoder + 'static) -> ReadyDecoder {
    ReadyDecoder {
        name: "Test decoder".into(),
        decoder: Box::new(decoder),
    }
}

fn adapter() -> PlanesDecoder {
    match PlanesDecoder::new(ready(ScriptedDecoder::new())) {
        Ok(adapter) => adapter,
        Err(refused) => panic!("refused: {refused}"),
    }
}

/// One access unit per scripted picture, each with different bytes.
fn access_units() -> Vec<Vec<u8>> {
    (0..SIZES.len() as u8)
        .map(|i| vec![0, 0, 0, 1, 0x65, i, i.wrapping_mul(97)])
        .collect()
}

#[test]
fn the_adapters_planes_convert_to_upstreams_rgba() {
    let mut upstream = ScriptedDecoder::new();
    let mut adapter = adapter();
    for (unit, (width, height)) in access_units().iter().zip(SIZES) {
        let expected = upstream.decode_yuv420(unit).expect("upstream decodes");
        let picture = adapter.decode(unit).expect("the adapter decodes");
        assert_eq!(
            picture.size(),
            PictureSize {
                width: u32::from(width),
                height: u32::from(height),
            }
        );
        let Picture::Planes(frame) = &picture else {
            panic!("the adapter hands over planes");
        };
        assert_eq!(frame.matrix, YuvMatrix::Bt709FullRdpegfx);
        assert!(matches!(frame.chroma, Chroma::Planar { .. }));
        assert_eq!(
            frame.reference_rgba(),
            expected.to_rgba().data(),
            "{width}x{height}"
        );
    }
}

#[test]
fn the_adapter_passes_on_a_decoder_error() {
    let mut adapter = adapter();
    for unit in access_units() {
        adapter.decode(&unit).expect("a scripted picture");
    }
    let error = adapter.decode(&[0, 0, 0, 1, 0x65]).err();
    assert!(
        error.is_some_and(|error| error.to_string().contains("no picture scripted")),
        "the upstream decoder's error"
    );
}

#[test]
fn the_adapter_keeps_the_name_and_hands_over_planes() {
    let mut adapter = adapter();
    assert_eq!(adapter.name(), "Test decoder");
    assert_eq!(adapter.output(), PictureOutput::Planes);
    assert_eq!(adapter.use_planes(), PictureOutput::Planes);
    assert_eq!(adapter.output(), PictureOutput::Planes);
    let Picture::Planes(frame) = adapter.decode(&access_units()[0]).expect("decodes") else {
        panic!("the adapter hands over planes");
    };
    assert_eq!((frame.width, frame.height), (64, 32));
}

/// Counts the calls that reach it and answers readiness with `answer`.
struct ObservedDecoder {
    answer: bool,
    waits: Arc<AtomicUsize>,
    resets: Arc<AtomicUsize>,
}

impl H264Decoder for ObservedDecoder {
    fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
        Err(DecoderError::msg("not decoding"))
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    fn wait_until_ready(&mut self) -> bool {
        self.waits.fetch_add(1, Ordering::SeqCst);
        self.answer
    }

    fn reset(&mut self) {
        self.resets.fetch_add(1, Ordering::SeqCst);
    }
}

/// The adapter over an `ObservedDecoder` answering `answer`, and its counters
/// of readiness waits and resets.
fn observed(answer: bool) -> (PlanesDecoder, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let (waits, resets) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let decoder = ObservedDecoder {
        answer,
        waits: Arc::clone(&waits),
        resets: Arc::clone(&resets),
    };
    match PlanesDecoder::new(ready(decoder)) {
        Ok(adapter) => (adapter, waits, resets),
        Err(refused) => panic!("refused: {refused}"),
    }
}

#[test]
fn the_adapter_passes_the_readiness_answer_on_unchanged() {
    for answer in [true, false] {
        let (mut adapter, waits, resets) = observed(answer);
        assert_eq!(adapter.wait_until_ready(), answer);
        assert_eq!(
            waits.load(Ordering::SeqCst),
            1,
            "the wait reached the decoder"
        );
        assert_eq!(resets.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn a_reset_reaches_the_wrapped_decoder() {
    let (mut adapter, waits, resets) = observed(true);
    adapter.reset();
    assert_eq!(resets.load(Ordering::SeqCst), 1);
    adapter.reset();
    assert_eq!(resets.load(Ordering::SeqCst), 2);
    assert_eq!(waits.load(Ordering::SeqCst), 0);
}

#[test]
fn a_decoder_without_planes_is_handed_back() {
    let Err(RgbaOnly(refused)) = PlanesDecoder::new(ready(RgbaDecoder)) else {
        panic!("an RGBA-only decoder cannot yield planes");
    };
    assert_eq!(refused.name, "Test decoder");
    assert!(!refused.decoder.supports_yuv420());
}

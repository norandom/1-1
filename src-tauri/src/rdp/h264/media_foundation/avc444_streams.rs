//! AVC444 and AVC444v2 streams for tests of the hardware decoder (spec
//! rdp-h264-zero-copy, task 4.2). No recorded AVC444 stream exists, so they
//! are made the honest way, with a scratch tool (`make-avc444`, its source
//! kept under `D:\BuildArtifacts\drift-rdp\task-4.2\make-avc444`): a 4:4:4
//! picture per update made with upstream's forward transform
//! (`Yuv444Frame::from_rgba`), split into the two views by upstream's own
//! `Yuv444Frame::split` for the layout (checked there: the views applied by
//! upstream's decoder path give the picture back exactly), and both views
//! encoded with Cisco's OpenH264 2.7.0 by one encoder, main then auxiliary,
//! as one H.264 stream whose pictures alternate (MS-RDPEGFX 2.2.4.5).
//! Luma-only updates carry the main view alone, chroma-only ones the
//! auxiliary view alone. Each stream also holds the size and hash of every
//! picture Cisco's decoder gives for it.
//!
//! The format (little endian): `A444`, a version byte (1), the surface's
//! width and height and the views' (u16 each), the layout (1 AVC444, 2
//! AVC444v2), the update count (u32); per update the LC byte (0 both views,
//! 1 luma only, 2 chroma only) and per view carried, main first, its
//! rectangle count (u16), the rectangles (left, top, right, bottom, u16
//! each) and its access unit (u32 length, bytes); then the picture count
//! (u32) and per picture Cisco's width, height (u16) and hash (u64).

use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc444BitmapStream, Codec1Type, Encoding, QuantQuality,
};
use ironrdp_pdu::encode_vec;
use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::renderer::picture::PictureSize;
use crate::renderer::yuv::{Chroma, YuvFrame};

/// 70x50, views of the padded 80x64, AVC444: 6 updates, 10 pictures.
pub(crate) const AVC444_70X50: &[u8] = include_bytes!("fixtures/avc444-70x50.a444");

/// 74x42, views cropped to the surface's size from a coded 80x48, AVC444v2:
/// 6 updates, 10 pictures.
pub(crate) const AVC444V2_74X42: &[u8] = include_bytes!("fixtures/avc444v2-74x42.a444");

/// The directory of the larger streams the scratch tool writes (the user's
/// session size, 3150x1305, and 1920x1080 with views of 1080 and of 1088
/// rows), for the ignored tests.
pub(crate) const STREAMS_ENV: &str = "ONE_ONE_AVC444_STREAMS";

/// One view of an update: its region rectangles and access unit.
#[derive(Debug, Clone)]
pub(crate) struct View {
    pub rects: Vec<ExclusiveRectangle>,
    pub unit: Vec<u8>,
}

/// One update: the views it carries.
#[derive(Debug, Clone)]
pub(crate) struct Update {
    pub main: Option<View>,
    pub auxiliary: Option<View>,
}

impl Update {
    /// The update's `RFX_AVC444_BITMAP_STREAM`, as a host sends it.
    pub(crate) fn bitmap(&self) -> Vec<u8> {
        fn stream(view: &View) -> Avc420BitmapStream<'_> {
            Avc420BitmapStream {
                rectangles: view.rects.clone(),
                quant_qual_vals: view
                    .rects
                    .iter()
                    .map(|_| QuantQuality {
                        quantization_parameter: 22,
                        progressive: false,
                        quality: 100,
                    })
                    .collect(),
                data: &view.unit,
            }
        }
        let bitmap = match (&self.main, &self.auxiliary) {
            (Some(main), Some(auxiliary)) => Avc444BitmapStream {
                encoding: Encoding::LUMA_AND_CHROMA,
                stream1: stream(main),
                stream2: Some(stream(auxiliary)),
            },
            (Some(main), None) => Avc444BitmapStream {
                encoding: Encoding::LUMA,
                stream1: stream(main),
                stream2: None,
            },
            (None, Some(auxiliary)) => Avc444BitmapStream {
                encoding: Encoding::CHROMA,
                stream1: stream(auxiliary),
                stream2: None,
            },
            (None, None) => unreachable!("an update carries a view"),
        };
        encode_vec(&bitmap).expect("the stream encodes")
    }

    /// The access units in decoding order: the main view's first.
    pub(crate) fn units(&self) -> impl Iterator<Item = &[u8]> {
        self.main
            .iter()
            .chain(&self.auxiliary)
            .map(|view| view.unit.as_slice())
    }
}

/// A stream the scratch tool wrote.
#[derive(Debug, Clone)]
pub(crate) struct Stream {
    pub surface: (u16, u16),
    pub view: (u16, u16),
    pub codec: Codec1Type,
    pub updates: Vec<Update>,
    /// Cisco's pictures, in decoding order: size and [`plane_hash`].
    pub cisco: Vec<(PictureSize, u64)>,
}

/// Reads the format; panics on anything else (test data).
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> &'a [u8] {
        let (taken, rest) = self.bytes.split_at(count);
        self.bytes = rest;
        taken
    }

    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take(2).try_into().expect("two bytes"))
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take(4).try_into().expect("four bytes"))
    }

    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take(8).try_into().expect("eight bytes"))
    }

    fn view(&mut self) -> View {
        let count = self.u16();
        let rects = (0..count)
            .map(|_| ExclusiveRectangle {
                left: self.u16(),
                top: self.u16(),
                right: self.u16(),
                bottom: self.u16(),
            })
            .collect();
        let length = self.u32() as usize;
        View {
            rects,
            unit: self.take(length).to_vec(),
        }
    }
}

impl Stream {
    pub(crate) fn parse(bytes: &[u8]) -> Self {
        let mut reader = Reader { bytes };
        assert_eq!(reader.take(4), b"A444", "an AVC444 stream of the tool");
        assert_eq!(reader.u8(), 1, "version 1");
        let surface = (reader.u16(), reader.u16());
        let view = (reader.u16(), reader.u16());
        let codec = match reader.u8() {
            1 => Codec1Type::Avc444,
            2 => Codec1Type::Avc444v2,
            other => panic!("layout {other}"),
        };
        let updates = (0..reader.u32())
            .map(|_| {
                let lc = reader.u8();
                let main = (lc != 2).then(|| reader.view());
                let auxiliary = (lc != 1).then(|| reader.view());
                Update { main, auxiliary }
            })
            .collect();
        let cisco = (0..reader.u32())
            .map(|_| {
                let width = u32::from(reader.u16());
                let height = u32::from(reader.u16());
                (PictureSize { width, height }, reader.u64())
            })
            .collect();
        assert!(reader.bytes.is_empty(), "nothing after the hashes");
        Self {
            surface,
            view,
            codec,
            updates,
            cisco,
        }
    }

    /// Every access unit in decoding order.
    pub(crate) fn units(&self) -> Vec<&[u8]> {
        self.updates.iter().flat_map(Update::units).collect()
    }
}

/// The hash the scratch tool keeps of a picture: FNV-1a over the Y rows,
/// then the U rows, then the V rows, each of the visible width (chroma
/// rounded up), as the decoder's fixtures of task 8.2 hash them.
pub(crate) fn plane_hash(frame: &YuvFrame) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut add = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let (width, height) = (frame.width as usize, frame.height as usize);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let stride = frame.y_stride as usize;
    for row in 0..height {
        add(&frame.y[row * stride..row * stride + width]);
    }
    let chroma_stride = frame.chroma_stride as usize;
    match &frame.chroma {
        Chroma::Planar { u, v } => {
            for plane in [u, v] {
                for row in 0..chroma_height {
                    add(&plane[row * chroma_stride..row * chroma_stride + chroma_width]);
                }
            }
        }
        Chroma::Interleaved(uv) => {
            for offset in [0, 1] {
                for row in 0..chroma_height {
                    let line = &uv[row * chroma_stride..row * chroma_stride + 2 * chroma_width];
                    let samples: Vec<u8> = line.iter().skip(offset).step_by(2).copied().collect();
                    add(&samples);
                }
            }
        }
    }
    hash
}

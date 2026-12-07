//! The tap's CPU mode (spec rdp-h264-zero-copy, design "Two modes per
//! update"): the picture of an AVC420 update converted with upstream's own
//! function and written into the upstream surface as ordinary uncompressed
//! updates, rectangle for rectangle and byte for byte what upstream's
//! `decode_avc420` paints (ironrdp-egfx 0.5.0, `client.rs` 1250-1360,
//! `crop_decoded_frame`, `copy_frame_region`). Re-check against upstream on
//! a version change. AVC444 updates are combined in `super::avc444` and
//! written the same way, one piece per painted rectangle.

use std::fmt;
use std::sync::Arc;

use ironrdp_core::DecodeError;
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, Yuv420Frame};
use ironrdp_egfx::pdu::{Codec1Type, GfxPdu, PixelFormat, WireToSurface1Pdu};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::renderer::picture::{DecoderSurface, Picture, checked_download};
use crate::renderer::yuv::{Chroma, YuvFrame};

const BYTES_PER_PIXEL: usize = 4;

/// The bytes of an uncompressed `WireToSurface1` PDU besides its pixels: the
/// graphics header and the fixed fields (MS-RDPEGFX 2.2.1.5, 2.2.2.1).
pub(super) const UPDATE_OVERHEAD: usize = 8 + 17;

/// Why the tap drops an H.264 update, as upstream drops it.
#[derive(Debug)]
pub(super) enum Dropped {
    /// The update's bitmap stream (AVC420, or AVC444 with its sub-streams)
    /// does not parse.
    Stream(DecodeError),
    /// The decoder failed on an access unit, or its picture has no valid
    /// planes.
    Decoder(DecoderError),
    /// An AVC420 picture is smaller than the update's destination.
    TooSmall {
        picture: (u32, u32),
        destination: (u16, u16),
    },
    /// The surface gets no AVC444 picture: upstream's compositor would not
    /// hold it.
    OverBudget,
}

impl fmt::Display for Dropped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stream(error) => write!(f, "H.264 bitmap stream: {error}"),
            Self::Decoder(error) => write!(f, "H.264 decode: {error}"),
            Self::TooSmall {
                picture: (picture_width, picture_height),
                destination: (width, height),
            } => write!(
                f,
                "decoded frame smaller than destination rectangle: \
                 frame_width={picture_width}, frame_height={picture_height}, \
                 dest_width={width}, dest_height={height}"
            ),
            Self::OverBudget => f.write_str("AVC444 picture exceeds the compositor budget"),
        }
    }
}

/// `picture` as upstream's 4:2:0 frame, whose `to_rgba` is upstream's AVC420
/// conversion and which upstream's `Yuv444Frame` takes as an AVC444 view.
/// Upstream converts every AVC420 picture with MS-RDPEGFX's full-range
/// BT.709, whatever matrix the decoder would use; so does the CPU mode, so
/// the frame's matrix is not read. NV12 chroma is split into its two planes,
/// which changes no sample.
///
/// A hardware decoder's surface is downloaded first.
pub(super) fn upstream_frame(picture: Picture) -> DecoderResult<Yuv420Frame> {
    let YuvFrame {
        width,
        height,
        y,
        y_stride,
        chroma,
        chroma_stride,
        matrix: _,
    } = match picture {
        Picture::Planes(frame) => frame,
        Picture::Surface(surface) => download(surface.as_ref())?,
    };
    let size = |value: u32| {
        u16::try_from(value).map_err(|_| DecoderError::msg("picture larger than 65535 pixels"))
    };
    let (width, height) = (size(width)?, size(height)?);
    let stride = |value: u32| {
        usize::try_from(value).map_err(|_| DecoderError::msg("plane stride out of range"))
    };
    let (y_stride, chroma_stride) = (stride(y_stride)?, stride(chroma_stride)?);
    match chroma {
        Chroma::Planar { u, v } => {
            Yuv420Frame::new(width, height, y, y_stride, u, v, chroma_stride)
        }
        Chroma::Interleaved(uv) => {
            let chroma_width = usize::from(width.div_ceil(2));
            let rows = usize::from(height.div_ceil(2));
            let (u, v) = split_chroma(&uv, chroma_stride, chroma_width, rows)
                .ok_or_else(|| DecoderError::msg("NV12 chroma plane shorter than its rows"))?;
            Yuv420Frame::new(width, height, y, y_stride, u, v, chroma_width)
        }
    }
}

/// A hardware decoder's surface in main memory, for the CPU mode (spec
/// rdp-h264-zero-copy, task 7.1), held to the download's contract: planes
/// of another size than the surface announced, by which the update's
/// rectangles were placed, fail as a failed download does. An update that
/// takes the CPU mode was decoded already, and a decoder cannot decode an
/// access unit twice, so its surface is downloaded; once the tap converts
/// every update on the CPU it asks the decoder for planes (task 7.2).
fn download(surface: &dyn DecoderSurface) -> DecoderResult<YuvFrame> {
    checked_download(surface)
        .map_err(|error| DecoderError::new("the decoder's picture was not downloaded", error))
}

/// A copy of `picture`'s planes; a decoder's surface is downloaded.
pub(super) fn copy_planes(picture: &Picture) -> DecoderResult<YuvFrame> {
    match picture {
        Picture::Planes(frame) => Ok(frame.clone()),
        Picture::Surface(surface) => download(surface.as_ref()),
    }
}

/// `picture` for [`upstream_frame`]: itself when nothing else holds it,
/// otherwise a copy of its planes.
pub(super) fn unshared(picture: Arc<Picture>) -> DecoderResult<Picture> {
    Arc::try_unwrap(picture).or_else(|shared| copy_planes(&shared).map(Picture::Planes))
}

/// Whether [`upstream_frame`] takes `frame`, by the same checks and without
/// copying its planes (spec rdp-h264-zero-copy, task 3.7). The GPU mode
/// sends only such pictures, so every later conversion on the CPU (a
/// pay-back, the CPU model of the render side) succeeds.
pub(super) fn check_planes(frame: &YuvFrame) -> DecoderResult<()> {
    let size = |value: u32| {
        u16::try_from(value).map_err(|_| DecoderError::msg("picture larger than 65535 pixels"))
    };
    let (width, height) = (size(frame.width)?, size(frame.height)?);
    let stride = |value: u32| {
        usize::try_from(value).map_err(|_| DecoderError::msg("plane stride out of range"))
    };
    let (y_stride, chroma_stride) = (stride(frame.y_stride)?, stride(frame.chroma_stride)?);
    let chroma_width = usize::from(width.div_ceil(2));
    let chroma_rows = usize::from(height.div_ceil(2));
    let fits = |plane: &[u8], stride: usize, rows: usize| {
        stride
            .checked_mul(rows)
            .is_some_and(|size| size <= plane.len())
    };
    // `Yuv420Frame::new`'s checks; NV12 is split into planes `chroma_width`
    // wide first, which fit by construction.
    let chroma_fits = match &frame.chroma {
        Chroma::Planar { u, v } => {
            if chroma_width > chroma_stride {
                return Err(DecoderError::msg(
                    "YUV 4:2:0 stride narrower than its plane",
                ));
            }
            fits(u, chroma_stride, chroma_rows) && fits(v, chroma_stride, chroma_rows)
        }
        // `split_chroma` reads `2 * chroma_width` bytes of every row.
        Chroma::Interleaved(uv) => chroma_rows.checked_sub(1).is_none_or(|last| {
            last.checked_mul(chroma_stride)
                .and_then(|start| start.checked_add(chroma_width.checked_mul(2)?))
                .is_some_and(|end| end <= uv.len())
        }),
    };
    if usize::from(width) > y_stride {
        return Err(DecoderError::msg(
            "YUV 4:2:0 stride narrower than its plane",
        ));
    }
    if !(fits(&frame.y, y_stride, usize::from(height)) && chroma_fits) {
        return Err(DecoderError::msg("YUV 4:2:0 plane shorter than its rows"));
    }
    Ok(())
}

/// The U and V planes of NV12 chroma with `stride`-byte rows, each plane
/// `width` samples wide; `None` when a row is missing.
fn split_chroma(uv: &[u8], stride: usize, width: usize, rows: usize) -> Option<(Vec<u8>, Vec<u8>)> {
    let samples = width.checked_mul(rows)?;
    let (mut u, mut v) = (Vec::with_capacity(samples), Vec::with_capacity(samples));
    for row in 0..rows {
        let line = uv
            .get(row.checked_mul(stride)?..)?
            .get(..width.checked_mul(2)?)?;
        for [u_sample, v_sample] in line.as_chunks::<2>().0 {
            u.push(*u_sample);
            v.push(*v_sample);
        }
    }
    Some((u, v))
}

/// Where the pixels of a painted rectangle start in the decoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    /// At the rectangle's own position: the picture and the surface share
    /// coordinates (MS-RDPEGFX 2.2.4.4, `regionRects`).
    SameAsDestination,
    /// At the picture's top-left corner, row `0` of the rectangle at picture
    /// row `first_row`: an update without region rectangles.
    PictureOrigin { first_row: u16 },
}

/// One rectangle of a surface that upstream paints for an AVC420 update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Piece {
    /// Surface coordinates.
    pub(super) destination: ExclusiveRectangle,
    pub(super) source: Source,
}

impl Piece {
    fn width(&self) -> u16 {
        self.destination.right.saturating_sub(self.destination.left)
    }

    fn height(&self) -> u16 {
        self.destination.bottom.saturating_sub(self.destination.top)
    }

    /// The piece in bands of at most `rows` rows, top to bottom; a piece
    /// without rows is one band.
    pub(super) fn bands(&self, rows: u16) -> Vec<Piece> {
        let rows = rows.max(1);
        let height = self.height();
        if height <= rows {
            return vec![self.clone()];
        }
        (0..height)
            .step_by(usize::from(rows))
            .map(|offset| {
                let band = rows.min(height - offset);
                let top = self.destination.top + offset;
                Piece {
                    destination: ExclusiveRectangle {
                        left: self.destination.left,
                        top,
                        right: self.destination.right,
                        bottom: top + band,
                    },
                    source: match self.source {
                        Source::SameAsDestination => Source::SameAsDestination,
                        Source::PictureOrigin { first_row } => Source::PictureOrigin {
                            first_row: first_row.saturating_add(offset),
                        },
                    },
                }
            })
            .collect()
    }

    /// The most rows of this piece whose uncompressed PDU stays within
    /// `limit` bytes.
    pub(super) fn rows_within(&self, limit: usize) -> u16 {
        let row_bytes = usize::from(self.width()) * BYTES_PER_PIXEL;
        let rows = limit.saturating_sub(UPDATE_OVERHEAD) / row_bytes.max(1);
        u16::try_from(rows).unwrap_or(u16::MAX)
    }
}

/// The rectangles upstream's `decode_avc420` paints for an update to
/// `destination` with the region rectangles `regions`, on a surface of
/// `surface` size, from a picture of `picture` size, in order; the update is
/// dropped where upstream drops it. `destination` is ordered (upstream
/// refuses the PDU otherwise before decoding).
///
/// Without region rectangles upstream paints the destination as given, from
/// the picture's origin. With them it paints each rectangle clipped to the
/// surface and the picture, from the same position, and skips one that
/// clips to nothing.
pub(super) fn pieces(
    destination: &ExclusiveRectangle,
    regions: &[ExclusiveRectangle],
    surface: (u16, u16),
    picture: (u32, u32),
) -> Result<Vec<Piece>, Dropped> {
    let width = destination.right.saturating_sub(destination.left);
    let height = destination.bottom.saturating_sub(destination.top);
    if picture.0 < u32::from(width) || picture.1 < u32::from(height) {
        return Err(Dropped::TooSmall {
            picture,
            destination: (width, height),
        });
    }
    if regions.is_empty() {
        return Ok(vec![Piece {
            destination: destination.clone(),
            source: Source::PictureOrigin { first_row: 0 },
        }]);
    }
    let picture_width = u16::try_from(picture.0).unwrap_or(u16::MAX);
    let picture_height = u16::try_from(picture.1).unwrap_or(u16::MAX);
    let mut pieces = Vec::with_capacity(regions.len());
    for region in regions {
        let right = region.right.min(surface.0).min(picture_width);
        let bottom = region.bottom.min(surface.1).min(picture_height);
        if region.left >= right || region.top >= bottom {
            log::warn!(
                "AVC420 region ({}, {}, {}, {}) is empty after clipping to the surface \
                 {}x{} and the picture {}x{}; skipped as upstream skips it",
                region.left,
                region.top,
                region.right,
                region.bottom,
                surface.0,
                surface.1,
                picture.0,
                picture.1
            );
            continue;
        }
        pieces.push(Piece {
            destination: ExclusiveRectangle {
                left: region.left,
                top: region.top,
                right,
                bottom,
            },
            source: Source::SameAsDestination,
        });
    }
    Ok(pieces)
}

/// The uncompressed update that paints `piece` of surface `surface_id` with
/// its pixels from `frame`. `pixels` is a buffer to reuse: its contents are
/// replaced and it becomes the PDU's bitmap.
///
/// The pixels are upstream's RGBA rows (`copy_frame_region`, which stops at
/// a row the picture does not hold) in the uncompressed wire format, a
/// little-endian 0xAARRGGBB per pixel (bytes B, G, R, A). Upstream turns
/// them back into the same RGBA with an opaque alpha, which `to_rgba`
/// produced in the first place.
pub(super) fn uncompressed_update(
    surface_id: u16,
    piece: &Piece,
    frame: &DecodedFrame,
    mut pixels: Vec<u8>,
) -> GfxPdu {
    pixels.clear();
    let (left, top) = match piece.source {
        Source::SameAsDestination => (piece.destination.left, piece.destination.top),
        Source::PictureOrigin { first_row } => (0, first_row),
    };
    let stride = usize::try_from(frame.width())
        .unwrap_or(usize::MAX)
        .saturating_mul(BYTES_PER_PIXEL);
    let row_bytes = usize::from(piece.width()) * BYTES_PER_PIXEL;
    let left_offset = usize::from(left) * BYTES_PER_PIXEL;
    let data = frame.data();
    pixels.reserve(row_bytes.saturating_mul(usize::from(piece.height())));
    for row in 0..usize::from(piece.height()) {
        let start = (usize::from(top) + row)
            .saturating_mul(stride)
            .saturating_add(left_offset);
        let Some(line) = data.get(start..start.saturating_add(row_bytes)) else {
            break;
        };
        for [red, green, blue, alpha] in line.as_chunks::<BYTES_PER_PIXEL>().0 {
            pixels.extend_from_slice(&[*blue, *green, *red, *alpha]);
        }
    }
    GfxPdu::WireToSurface1(WireToSurface1Pdu {
        surface_id,
        codec_id: Codec1Type::Uncompressed,
        pixel_format: PixelFormat::XRgb,
        destination_rectangle: piece.destination.clone(),
        bitmap_data: pixels,
    })
}

/// The bitmap of an update made by [`uncompressed_update`], for reuse.
pub(super) fn into_pixels(update: GfxPdu) -> Vec<u8> {
    match update {
        GfxPdu::WireToSurface1(pdu) => pdu.bitmap_data,
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_core::{Encode, WriteBuf, encode_buf};

    use super::*;
    use crate::renderer::yuv::YuvMatrix;

    fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
        ExclusiveRectangle {
            left,
            top,
            right,
            bottom,
        }
    }

    /// A `width` x `height` RGBA picture whose every byte differs by place.
    fn frame(width: u32, height: u32) -> DecodedFrame {
        let len = (width * height) as usize * 4;
        let data = (0..len)
            .map(|i| if i % 4 == 3 { 255 } else { (i * 7 % 251) as u8 })
            .collect();
        DecodedFrame::new(data, width, height)
    }

    /// Upstream's `copy_frame_region` for an RGBA picture.
    fn upstream_rgba(frame: &DecodedFrame, region: &ExclusiveRectangle) -> Vec<u8> {
        let stride = frame.width() as usize * 4;
        let mut out = Vec::new();
        for row in usize::from(region.top)..usize::from(region.bottom) {
            let start = row * stride + usize::from(region.left) * 4;
            let end = start + usize::from(region.right - region.left) * 4;
            out.extend_from_slice(&frame.data()[start..end]);
        }
        out
    }

    /// What upstream's uncompressed path makes of the PDU's pixels.
    fn as_upstream_reads_it(update: &GfxPdu) -> Vec<u8> {
        let GfxPdu::WireToSurface1(pdu) = update else {
            panic!("not a WireToSurface1: {update:?}");
        };
        assert_eq!(pdu.codec_id, Codec1Type::Uncompressed);
        pdu.bitmap_data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|[blue, green, red, _]| [*red, *green, *blue, 0xFF])
            .collect()
    }

    // The overhead the payload limit counts is the PDU's encoded size
    // without pixels.
    #[test]
    fn the_overhead_is_the_encoded_size_of_an_update_without_pixels() {
        let piece = Piece {
            destination: rect(0, 0, 0, 0),
            source: Source::SameAsDestination,
        };
        let update = uncompressed_update(1, &piece, &frame(1, 1), Vec::new());
        assert_eq!(update.size(), UPDATE_OVERHEAD);
        let mut buf = WriteBuf::new();
        assert_eq!(encode_buf(&update, &mut buf).unwrap(), UPDATE_OVERHEAD);
    }

    // Region rectangles are clipped to the surface and the picture, empty
    // ones skipped; without them the destination is painted from the
    // picture's origin, unclipped.
    #[test]
    fn the_rectangles_are_upstreams() {
        let destination = rect(0, 0, 64, 48);
        let regions = [
            rect(0, 0, 16, 16),
            rect(60, 40, 80, 70),
            rect(10, 10, 10, 20),
            rect(30, 5, 20, 9),
            rect(70, 0, 90, 10),
        ];
        let painted = pieces(&destination, &regions, (64, 48), (64, 64)).unwrap();
        assert_eq!(
            painted
                .iter()
                .map(|piece| (piece.destination.clone(), piece.source))
                .collect::<Vec<_>>(),
            [
                (rect(0, 0, 16, 16), Source::SameAsDestination),
                (rect(60, 40, 64, 48), Source::SameAsDestination),
            ]
        );
        // Clipped to the picture where it is smaller than the surface.
        let painted = pieces(
            &rect(0, 0, 20, 20),
            &[rect(0, 0, 64, 64)],
            (64, 64),
            (40, 30),
        );
        assert_eq!(painted.unwrap()[0].destination, rect(0, 0, 40, 30));

        let whole = pieces(&rect(8, 4, 40, 36), &[], (32, 32), (48, 48)).unwrap();
        assert_eq!(
            whole,
            [Piece {
                destination: rect(8, 4, 40, 36),
                source: Source::PictureOrigin { first_row: 0 },
            }]
        );
    }

    #[test]
    fn a_picture_smaller_than_the_destination_is_dropped() {
        let dropped = pieces(&rect(0, 0, 64, 64), &[], (64, 64), (64, 48));
        assert!(matches!(
            dropped,
            Err(Dropped::TooSmall {
                picture: (64, 48),
                destination: (64, 64)
            })
        ));
        assert!(
            dropped
                .unwrap_err()
                .to_string()
                .starts_with("decoded frame smaller than destination rectangle")
        );
    }

    // The pixels are upstream's, from the matching position or from the
    // origin, and read back to upstream's RGBA.
    #[test]
    fn the_pixels_are_upstreams() {
        let picture = frame(37, 21);
        let region = Piece {
            destination: rect(3, 5, 30, 19),
            source: Source::SameAsDestination,
        };
        let update = uncompressed_update(7, &region, &picture, Vec::new());
        assert_eq!(
            as_upstream_reads_it(&update),
            upstream_rgba(&picture, &rect(3, 5, 30, 19))
        );
        let origin = Piece {
            destination: rect(5, 2, 25, 12),
            source: Source::PictureOrigin { first_row: 0 },
        };
        let update = uncompressed_update(7, &origin, &picture, Vec::new());
        assert_eq!(
            as_upstream_reads_it(&update),
            upstream_rgba(&picture, &rect(0, 0, 20, 10))
        );
        let GfxPdu::WireToSurface1(pdu) = update else {
            unreachable!()
        };
        assert_eq!(pdu.surface_id, 7);
        assert_eq!(pdu.destination_rectangle, rect(5, 2, 25, 12));
        assert_eq!(pdu.pixel_format, PixelFormat::XRgb);
    }

    // Bands cover the piece row by row and carry the same pixels.
    #[test]
    fn bands_cover_the_piece_with_the_same_pixels() {
        let picture = frame(40, 33);
        for source in [
            Source::SameAsDestination,
            Source::PictureOrigin { first_row: 0 },
        ] {
            let piece = Piece {
                destination: rect(2, 1, 38, 31),
                source,
            };
            let whole = as_upstream_reads_it(&uncompressed_update(1, &piece, &picture, Vec::new()));
            let limit = UPDATE_OVERHEAD + 36 * 4 * 7 + 3;
            assert_eq!(piece.rows_within(limit), 7);
            let bands = piece.bands(piece.rows_within(limit));
            assert_eq!(bands.len(), 5, "30 rows in bands of 7");
            let mut banded = Vec::new();
            let mut next_top = 1;
            for band in &bands {
                assert_eq!(band.destination.top, next_top);
                next_top = band.destination.bottom;
                let update = uncompressed_update(1, band, &picture, Vec::new());
                assert!(update.size() <= limit);
                banded.extend(as_upstream_reads_it(&update));
            }
            assert_eq!(next_top, 31);
            assert_eq!(banded, whole, "{source:?}");
        }
        let empty = Piece {
            destination: rect(4, 4, 4, 4),
            source: Source::PictureOrigin { first_row: 0 },
        };
        assert_eq!(empty.bands(1), std::slice::from_ref(&empty));
    }

    fn planes(width: u16, height: u16) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let (w, h) = (usize::from(width), usize::from(height));
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let y = (0..w * h).map(|i| (i * 3 % 256) as u8).collect();
        let u = (0..cw * ch).map(|i| (i * 5 % 256) as u8).collect();
        let v = (0..cw * ch).map(|i| (255 - i * 11 % 256) as u8).collect();
        (y, u, v)
    }

    // Planar and NV12 pictures become the frame upstream converts.
    #[test]
    fn both_chroma_layouts_convert_as_upstream_converts_them() {
        let (width, height) = (37_u16, 21_u16);
        let (y, u, v) = planes(width, height);
        let cw = usize::from(width.div_ceil(2));
        let expected = Yuv420Frame::new(
            width,
            height,
            y.clone(),
            usize::from(width),
            u.clone(),
            v.clone(),
            cw,
        )
        .unwrap()
        .to_rgba();
        let planar = Picture::Planes(YuvFrame {
            width: u32::from(width),
            height: u32::from(height),
            y: y.clone(),
            y_stride: u32::from(width),
            chroma: Chroma::Planar {
                u: u.clone(),
                v: v.clone(),
            },
            chroma_stride: cw as u32,
            matrix: YuvMatrix::Bt709FullRdpegfx,
        });
        assert_eq!(
            upstream_frame(planar).unwrap().to_rgba().data(),
            expected.data()
        );
        let padding = 3;
        let mut uv = Vec::new();
        for row in 0..usize::from(height.div_ceil(2)) {
            for col in 0..cw {
                uv.extend([u[row * cw + col], v[row * cw + col]]);
            }
            uv.extend(std::iter::repeat_n(0xEE, padding));
        }
        let nv12 = Picture::Planes(YuvFrame {
            width: u32::from(width),
            height: u32::from(height),
            y,
            y_stride: u32::from(width),
            chroma: Chroma::Interleaved(uv.clone()),
            chroma_stride: (cw * 2 + padding) as u32,
            matrix: YuvMatrix::Bt709FullRdpegfx,
        });
        assert_eq!(
            upstream_frame(nv12).unwrap().to_rgba().data(),
            expected.data()
        );
        uv.truncate(uv.len() - padding - 1);
        let short = Picture::Planes(YuvFrame {
            width: u32::from(width),
            height: u32::from(height),
            y: vec![0; usize::from(width) * usize::from(height)],
            y_stride: u32::from(width),
            chroma: Chroma::Interleaved(uv),
            chroma_stride: (cw * 2 + padding) as u32,
            matrix: YuvMatrix::Bt709FullRdpegfx,
        });
        assert!(upstream_frame(short).is_err());
    }

    // Task 7.1: a hardware decoder's surface takes the CPU mode as its
    // download; shared or not, it converts as its planes do, and a failed
    // download fails the conversion instead of painting.
    #[test]
    fn a_decoder_surface_converts_as_its_download() {
        use crate::renderer::session_picture::testing::{Download, FakeSurface, i420, nv12};

        let frame = nv12(&i420(37, 21, 5));
        let expected = upstream_frame(Picture::Planes(frame.clone()))
            .unwrap()
            .to_rgba();
        let surface = || Picture::Surface(Box::new(FakeSurface::new(frame.clone())));
        assert_eq!(
            upstream_frame(surface()).unwrap().to_rgba().data(),
            expected.data()
        );
        let shared = Arc::new(surface());
        let _other_holder = Arc::clone(&shared);
        let unshared = unshared(shared).expect("downloaded");
        assert!(matches!(unshared, Picture::Planes(_)), "a copy of planes");
        assert_eq!(
            upstream_frame(unshared).unwrap().to_rgba().data(),
            expected.data()
        );
        let failing = Picture::Surface(Box::new(
            FakeSurface::new(frame).with_download(Download::Fails),
        ));
        let Err(error) = upstream_frame(failing) else {
            panic!("a failed download gives no planes");
        };
        assert!(error.to_string().contains("not downloaded"), "{error}");
        // A download of another size than announced (task 7.1 review): the
        // update's rectangles were placed by the announced size, so it fails
        // as a failed download does, without a panic.
        let resized = Picture::Surface(Box::new(
            FakeSurface::new(nv12(&i420(37, 21, 5)))
                .with_download(Download::Gives(nv12(&i420(20, 21, 5)))),
        ));
        let Err(error) = upstream_frame(resized) else {
            panic!("a download of another size gives no planes");
        };
        assert!(error.to_string().contains("announced"), "{error:?}");
    }

    // Task 3.7: the GPU mode's check of a picture's planes accepts exactly
    // what `upstream_frame` accepts, for I420 and NV12, odd sizes, padded
    // rows, a stride narrower than its plane and planes one byte short.
    #[test]
    fn the_planes_check_accepts_what_upstream_frame_accepts() {
        let i420 = |width: u32, height: u32, y_stride: u32, chroma_stride: u32, short: usize| {
            let rows = height.div_ceil(2) as usize;
            let plane =
                |stride: u32, rows: usize| vec![7; (stride as usize * rows).saturating_sub(short)];
            YuvFrame {
                width,
                height,
                y: plane(y_stride, height as usize),
                y_stride,
                chroma: Chroma::Planar {
                    u: plane(chroma_stride, rows),
                    v: plane(chroma_stride, rows),
                },
                chroma_stride,
                matrix: YuvMatrix::Bt709FullRdpegfx,
            }
        };
        let nv12 = |width: u32, height: u32, stride: u32, short: usize| {
            let rows = height.div_ceil(2) as usize;
            let len = if rows == 0 {
                0
            } else {
                (rows - 1) * stride as usize + width.div_ceil(2) as usize * 2
            };
            YuvFrame {
                width,
                height,
                y: vec![3; (width * height) as usize],
                y_stride: width,
                chroma: Chroma::Interleaved(vec![9; len.saturating_sub(short)]),
                chroma_stride: stride,
                matrix: YuvMatrix::Bt709FullRdpegfx,
            }
        };
        let frames = [
            i420(16, 8, 16, 8, 0),
            i420(17, 9, 24, 12, 0),
            i420(17, 9, 17, 9, 0),
            i420(17, 9, 16, 9, 0),
            i420(17, 9, 17, 8, 0),
            i420(17, 9, 17, 9, 1),
            i420(70_000, 1, 70_000, 35_000, 0),
            i420(0, 0, 0, 0, 0),
            nv12(17, 9, 18, 0),
            nv12(17, 9, 20, 0),
            nv12(17, 9, 20, 1),
            nv12(16, 1, 16, 0),
            nv12(17, 9, 10, 0),
        ];
        for frame in frames {
            assert_eq!(
                check_planes(&frame).is_ok(),
                upstream_frame(Picture::Planes(frame.clone())).is_ok(),
                "{}x{}, strides {} and {}",
                frame.width,
                frame.height,
                frame.y_stride,
                frame.chroma_stride
            );
        }
    }
}

//! Pixels into the session's image at a switch to the canvas (spec
//! rdp-h264-zero-copy, task 3.8; requirement 5.3).
//!
//! When the tap leaves the GPU it pays every held pixel back into upstream's
//! surfaces, but upstream's compositor puts surface pixels into the session's
//! image only at a frame's end, which may not come for a while on a still
//! desktop. The canvas takes the image as it is, so the pixels go into it at
//! once. `DecodedImage` has no public writer: the one writer of the image the
//! graphics channel has is upstream's compositor, through
//! `composite_graphics_pipeline`. So a graphics client of its own, which
//! never sees the network, paints them, tile by tile ([`TILE`]): one surface
//! over their bounds within the tile, one uncompressed update per rectangle
//! (as the pay-back wrote them into the real surfaces), a frame's end, and a
//! composite into the image. Only the updates reach the image: the client's
//! output reset, which would clear it, and the blank surface its mapping
//! shows are dropped before. What the composite did not put into the image
//! is given back, for the session to ask the host for it.

use std::collections::BTreeMap;

use ironrdp_core::encode_vec;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_egfx::decode::DecodedFrame;
use ironrdp_egfx::pdu::{
    Codec1Type, CreateSurfacePdu, EndFramePdu, GfxPdu, MapSurfaceToOutputPdu, PixelFormat,
    ResetGraphicsPdu,
};
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use ironrdp_pdu::{PduResult, encode_err};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{SessionError, SessionErrorExt as _, SessionResult};

use super::cpu::{Piece, Source};
use super::{UpdateCodec, Upstream};
use crate::renderer::picture::OutputRect;
use crate::renderer::shared_frame::RectPixels;

/// The painter's channel; it sends nothing anywhere.
const CHANNEL: u32 = 0;

/// The painter's one surface.
const SURFACE: u16 = 1;

/// The painter's handler: it reports nothing.
struct Silent;

impl GraphicsPipelineHandler for Silent {}

/// The edge of the square tiles the paint is cut into (task 3.8 review).
/// Upstream's compositor holds a surface of at most 16,384 pixels a side,
/// and at most 256 MiB for the surface and what it puts into the image
/// together, about 33.5 million pixels each; past either it draws nothing.
/// A tile of 2,048 a side takes 16 MiB of each, and a 4K desktop four tiles.
const TILE: u32 = 2_048;

/// Paints `pixels`, rectangles of the output with tight RGBA rows, into
/// `image`, as upstream's compositor would put them there at a frame's end,
/// tile by tile, so that every image size works. Gives what it could not
/// paint, in the order given: rectangles outside the image or whose pixels
/// do not fill them (not reachable: they are what the store held, within
/// its frame), and parts the compositor did not put into the image.
///
/// # Errors
///
/// The painter's client refused an update, or the composite failed.
pub(super) fn paint(
    image: &mut DecodedImage,
    pixels: Vec<RectPixels>,
) -> SessionResult<Vec<OutputRect>> {
    paint_in_tiles(image, pixels, TILE)
}

/// [`paint`], in square tiles of `tile` pixels a side.
fn paint_in_tiles(
    image: &mut DecodedImage,
    pixels: Vec<RectPixels>,
    tile: u32,
) -> SessionResult<Vec<OutputRect>> {
    let output = (u32::from(image.width()), u32::from(image.height()));
    let (fit, unfit): (Vec<RectPixels>, Vec<RectPixels>) =
        pixels.into_iter().partition(|piece| fits(piece, output));
    let mut not_painted: Vec<OutputRect> = unfit.into_iter().map(|piece| piece.rect).collect();
    for parts in tiles(fit, tile.max(1)).into_values() {
        not_painted.extend(paint_tile(image, output, parts)?);
    }
    Ok(not_painted)
}

/// Whether `piece` lies within an `output` of that size, not empty, and its
/// pixels fill its rectangle.
fn fits(piece: &RectPixels, output: (u32, u32)) -> bool {
    let rect = piece.rect;
    let bytes = u64::from(rect.width())
        .checked_mul(u64::from(rect.height()))
        .and_then(|pixels| pixels.checked_mul(4));
    !rect.is_empty()
        && rect.right() <= output.0
        && rect.bottom() <= output.1
        && bytes.is_some_and(|bytes| u64::try_from(piece.rgba.len()) == Ok(bytes))
}

/// `pixels`, rectangles that are not empty, by the square tile of `tile`
/// pixels a side they lie in (row, then column): one within a single tile
/// whole, one across tiles cut into its part in each.
fn tiles(pixels: Vec<RectPixels>, tile: u32) -> BTreeMap<(u32, u32), Vec<RectPixels>> {
    let mut tiles: BTreeMap<(u32, u32), Vec<RectPixels>> = BTreeMap::new();
    for piece in pixels {
        let rect = piece.rect;
        let columns = rect.left() / tile..=rect.right().saturating_sub(1) / tile;
        let rows = rect.top() / tile..=rect.bottom().saturating_sub(1) / tile;
        if columns.start() == columns.end() && rows.start() == rows.end() {
            tiles
                .entry((*rows.start(), *columns.start()))
                .or_default()
                .push(piece);
            continue;
        }
        for row in rows {
            for column in columns.clone() {
                let cell = OutputRect::new(
                    column.saturating_mul(tile),
                    row.saturating_mul(tile),
                    column.saturating_add(1).saturating_mul(tile),
                    row.saturating_add(1).saturating_mul(tile),
                );
                if let Some(part) = cell.and_then(|cell| crop(&piece, cell)) {
                    tiles.entry((row, column)).or_default().push(part);
                }
            }
        }
    }
    tiles
}

/// The part of `piece` within `area`, with its rows of pixels; `None` when
/// they do not meet (or the pixels do not fill the rectangle, which
/// [`fits`] rules out).
fn crop(piece: &RectPixels, area: OutputRect) -> Option<RectPixels> {
    let rect = piece.rect;
    let part = OutputRect::new(
        rect.left().max(area.left()),
        rect.top().max(area.top()),
        rect.right().min(area.right()),
        rect.bottom().min(area.bottom()),
    )
    .filter(|part| !part.is_empty())?;
    let stride = usize::try_from(rect.width()).ok()?.checked_mul(4)?;
    let row = usize::try_from(part.width()).ok()?.checked_mul(4)?;
    let skip = usize::try_from(part.left() - rect.left())
        .ok()?
        .checked_mul(4)?;
    let mut rgba = Vec::with_capacity(row.checked_mul(usize::try_from(part.height()).ok()?)?);
    for y in part.top()..part.bottom() {
        let start = usize::try_from(y - rect.top())
            .ok()?
            .checked_mul(stride)?
            .checked_add(skip)?;
        rgba.extend_from_slice(piece.rgba.get(start..start.checked_add(row)?)?);
    }
    Some(RectPixels { rect: part, rgba })
}

/// Paints `parts`, which lie within one tile of an `output` of that size,
/// with a painter of their own; gives those the composite did not put into
/// the image whole (upstream's compositor draws nothing of a surface it
/// cannot hold).
fn paint_tile(
    image: &mut DecodedImage,
    output: (u32, u32),
    parts: Vec<RectPixels>,
) -> SessionResult<Vec<OutputRect>> {
    let Some(bounds) = bounds(&parts) else {
        return Ok(Vec::new());
    };
    let rects: Vec<OutputRect> = parts.iter().map(|part| part.rect).collect();
    let mut painter = Upstream::new(
        GraphicsPipelineClient::new(Box::new(Silent), None),
        UpdateCodec::default(),
    );
    write_pixels(&mut painter, output, bounds, parts).map_err(SessionError::pdu)?;
    // The reset would clear the image; only the updates go into it.
    let _ = painter.client.take_output_reset();
    let composited = ironrdp_session::composite_graphics_pipeline(&mut painter.client, image)?;
    Ok(rects
        .into_iter()
        .filter(|&rect| !composited.regions.iter().any(|region| covers(region, rect)))
        .collect())
}

/// Whether `region`, one the composite changed (right and bottom
/// inclusive), covers `rect`. Each part is written as one update, which the
/// compositor puts into the image as one region; a part it put there in
/// pieces would be said not painted, which only asks the host once more.
fn covers(region: &InclusiveRectangle, rect: OutputRect) -> bool {
    u32::from(region.left) <= rect.left()
        && u32::from(region.top) <= rect.top()
        && u32::from(region.right) + 1 >= rect.right()
        && u32::from(region.bottom) + 1 >= rect.bottom()
}

/// Sets up the painter's output (`output` size) and its surface over
/// `bounds`, writes each of `pixels` as an uncompressed update and ends the
/// frame. Mapping a surface puts all of it into the output at the next
/// frame's end, its blank pixels too: the setup ends a frame of its own,
/// whose output is dropped, so that only the updates reach the image. The
/// replies (frame acknowledgements) go nowhere.
fn write_pixels(
    painter: &mut Upstream,
    output: (u32, u32),
    bounds: OutputRect,
    pixels: Vec<RectPixels>,
) -> PduResult<()> {
    let edge = |value: u32| u16::try_from(value).map_err(|error| encode_err!(error));
    let setup = encoded(&[
        GfxPdu::ResetGraphics(ResetGraphicsPdu {
            width: output.0,
            height: output.1,
            monitors: Vec::new(),
        }),
        GfxPdu::CreateSurface(CreateSurfacePdu {
            surface_id: SURFACE,
            width: edge(bounds.width())?,
            height: edge(bounds.height())?,
            pixel_format: PixelFormat::XRgb,
        }),
        GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu {
            surface_id: SURFACE,
            output_origin_x: bounds.left(),
            output_origin_y: bounds.top(),
        }),
        GfxPdu::EndFrame(EndFramePdu { frame_id: 0 }),
    ])?;
    painter.forward(CHANNEL, &setup)?;
    drop(painter.client.drain_output());
    let mut replies = Vec::new();
    for piece in pixels {
        let rect = piece.rect;
        let destination = ExclusiveRectangle {
            left: edge(rect.left() - bounds.left())?,
            top: edge(rect.top() - bounds.top())?,
            right: edge(rect.right() - bounds.left())?,
            bottom: edge(rect.bottom() - bounds.top())?,
        };
        let rgba = DecodedFrame::new(piece.rgba, rect.width(), rect.height());
        let piece = Piece {
            destination,
            source: Source::PictureOrigin { first_row: 0 },
        };
        painter.write(
            CHANNEL,
            SURFACE,
            &piece,
            &rgba,
            Codec1Type::Uncompressed,
            &mut replies,
        )?;
    }
    painter.flush(CHANNEL, Codec1Type::Uncompressed, &mut replies)?;
    painter.forward(
        CHANNEL,
        &encoded(&[GfxPdu::EndFrame(EndFramePdu { frame_id: 1 })])?,
    )?;
    Ok(())
}

/// `pdus` encoded one after the other, as a message carries them.
fn encoded(pdus: &[GfxPdu]) -> PduResult<Vec<u8>> {
    let mut bytes = Vec::new();
    for pdu in pdus {
        bytes.extend(encode_vec(pdu).map_err(|error| encode_err!(error))?);
    }
    Ok(bytes)
}

/// The smallest output rectangle around the rectangles of `pixels`.
fn bounds(pixels: &[RectPixels]) -> Option<OutputRect> {
    let (first, rest) = pixels.split_first()?;
    rest.iter().try_fold(first.rect, |bounds, piece| {
        OutputRect::new(
            bounds.left().min(piece.rect.left()),
            bounds.top().min(piece.rect.top()),
            bounds.right().max(piece.rect.right()),
            bounds.bottom().max(piece.rect.bottom()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_graphics::image_processing::PixelFormat as ImageFormat;

    fn rect(left: u32, top: u32, right: u32, bottom: u32) -> OutputRect {
        OutputRect::new(left, top, right, bottom).expect("a rectangle")
    }

    fn filled(rect: OutputRect, value: u8) -> RectPixels {
        let pixels = rect.width() as usize * rect.height() as usize;
        RectPixels {
            rect,
            rgba: [value, value / 2, 255 - value, 255].repeat(pixels),
        }
    }

    // The painted rectangles land in the image as given, opaque, and
    // nothing else changes, between them neither; a painting outside the
    // image, or one whose pixels do not fill their rectangle, changes
    // nothing.
    #[test]
    fn pixels_are_painted_into_the_image_where_they_lie() {
        let mut image = DecodedImage::new(ImageFormat::RgbA32, 32, 24);
        paint(&mut image, vec![filled(rect(0, 0, 32, 24), 90)]).expect("paints");
        let before = image.data().to_vec();
        assert_eq!(&before[..4], &[90, 45, 165, 255], "a whole image painted");
        let pieces = vec![
            filled(rect(2, 3, 10, 7), 40),
            filled(rect(20, 10, 32, 24), 200),
        ];
        paint(&mut image, pieces.clone()).expect("paints");
        let mut expected = before.clone();
        for piece in &pieces {
            let row = piece.rect.width() as usize * 4;
            for (n, y) in (piece.rect.top()..piece.rect.bottom()).enumerate() {
                let at = (y as usize * 32 + piece.rect.left() as usize) * 4;
                expected[at..at + row].copy_from_slice(&piece.rgba[n * row..(n + 1) * row]);
            }
        }
        assert_eq!(image.data(), expected.as_slice());

        let mut short = filled(rect(0, 0, 4, 4), 9);
        short.rgba.pop();
        let unpainted = paint(&mut image, vec![filled(rect(30, 20, 34, 24), 9), short])
            .expect("nothing to paint");
        assert_eq!(image.data(), expected.as_slice());
        assert_eq!(
            unpainted,
            [rect(30, 20, 34, 24), rect(0, 0, 4, 4)],
            "what could not be painted is said"
        );
        assert!(
            paint(&mut image, Vec::new())
                .expect("nothing to paint")
                .is_empty()
        );
        assert_eq!(image.data(), expected.as_slice());
    }

    /// The pixel of `image` (`width` wide) at (`x`, `y`).
    fn pixel(image: &DecodedImage, width: u32, x: u32, y: u32) -> &[u8] {
        let at = (y as usize * width as usize + x as usize) * 4;
        &image.data()[at..at + 4]
    }

    // Task 3.8 review: held pixels at both ends of a 19200 x 1080 desktop lie
    // in bounds wider than upstream's largest surface (16,384), and a whole
    // 7680 x 4320 picture is more than its compositor holds for a surface and
    // its output: painted in tiles, every pixel lands.
    #[test]
    fn pixels_far_apart_or_large_are_painted_in_tiles() {
        let (width, height) = (19_200, 1_080);
        let mut image = DecodedImage::new(ImageFormat::RgbA32, 19_200, 1_080);
        let ends = vec![
            filled(rect(0, 0, 64, 64), 40),
            filled(rect(width - 64, height - 64, width, height), 200),
        ];
        let unpainted = paint(&mut image, ends).expect("paints");
        assert!(unpainted.is_empty(), "{unpainted:?}");
        assert_eq!(pixel(&image, width, 0, 0), [40, 20, 215, 255]);
        assert_eq!(pixel(&image, width, 63, 63), [40, 20, 215, 255]);
        assert_eq!(
            pixel(&image, width, width - 1, height - 1),
            [200, 100, 55, 255]
        );
        assert_eq!(
            pixel(&image, width, width - 64, height - 64),
            [200, 100, 55, 255]
        );
        assert_eq!(
            pixel(&image, width, 64, 64),
            [0, 0, 0, 0],
            "nothing between"
        );

        let (width, height) = (7_680, 4_320);
        let mut image = DecodedImage::new(ImageFormat::RgbA32, 7_680, 4_320);
        let unpainted =
            paint(&mut image, vec![filled(rect(0, 0, width, height), 90)]).expect("paints");
        assert!(unpainted.is_empty(), "{unpainted:?}");
        let (pixels, rest) = image.data().as_chunks::<4>();
        assert!(rest.is_empty());
        assert!(
            pixels.iter().all(|pixel| *pixel == [90, 45, 165, 255]),
            "every pixel"
        );
    }

    // Task 3.8 review: what upstream's compositor does not put into the
    // image (here a surface wider than it takes, without tiles) is said, so
    // that the host is asked to draw it again.
    #[test]
    fn what_the_compositor_does_not_put_into_the_image_is_said() {
        let width = 19_200;
        let mut image = DecodedImage::new(ImageFormat::RgbA32, 19_200, 64);
        let ends = vec![
            filled(rect(0, 0, 8, 8), 40),
            filled(rect(width - 8, 0, width, 8), 200),
        ];
        let unpainted = paint_in_tiles(&mut image, ends, width).expect("paints");
        assert_eq!(unpainted, [rect(0, 0, 8, 8), rect(width - 8, 0, width, 8)]);
        assert_eq!(pixel(&image, width, 0, 0), [0, 0, 0, 0]);
    }
}

//! The areas against upstream itself, without a GPU: a view whose every
//! sample differs from a new picture's is applied to one, and the samples
//! that changed are the ones upstream wrote.

use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::decode::Yuv420Frame;

use super::*;
use crate::renderer::avc444::reference::{Rng, padded, texels, upstream_rect};

/// A view of `size` whose every sample is `value`.
fn uniform_view(size: PictureSize, value: u8) -> Yuv420Frame {
    let side = |value: u32| u16::try_from(value).expect("a test view");
    let (width, height) = (size.width as usize, size.height as usize);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    Yuv420Frame::new(
        side(size.width),
        side(size.height),
        vec![value; width * height],
        width,
        vec![value; chroma_width * chroma_height],
        vec![value; chroma_width * chroma_height],
        chroma_width,
    )
    .expect("a valid view")
}

/// Which samples of the padded picture differ from a new picture's: (luma,
/// chroma) per texel, row by row.
fn written(frame: &Yuv444Frame) -> Vec<(bool, bool)> {
    let texels = texels(frame);
    let (texels, _) = texels.as_chunks::<4>();
    texels
        .iter()
        .map(|[y, u, v, _]| (*y != 0, *u != 128 || *v != 128))
        .collect()
}

fn inside(rect: Option<StateRect>, x: u32, y: u32) -> bool {
    rect.is_some_and(|rect| {
        (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
    })
}

/// Random pictures, views (smaller, equal and larger) and rectangles
/// (inside, across the edges, outside, empty).
fn cases(seed: u64, count: usize) -> Vec<((u16, u16), PictureSize, SurfaceRect)> {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| {
            let surface = (
                u16::try_from(rng.between(1, 40)).expect("small"),
                u16::try_from(rng.between(1, 40)).expect("small"),
            );
            let view = PictureSize {
                width: rng.between(1, 48),
                height: rng.between(1, 48),
            };
            (surface, view, rng.rect(surface.0, surface.1))
        })
        .collect()
}

// Every sample the main view writes is in the areas, and every sample of the
// areas is written: luma in `luma`, chroma in `chroma`.
#[test]
fn main_areas_are_exactly_what_upstream_writes() {
    for (surface, view, rect) in cases(0x5eed_0001, 4_000) {
        let mut frame = Yuv444Frame::new(surface.0, surface.1);
        frame.apply_main_view(&uniform_view(view, 7), &[upstream_rect(rect)]);
        let areas = main_areas(rect, surface, view);
        let (stride, _) = padded(surface.0, surface.1);
        for (at, (luma, chroma)) in written(&frame).into_iter().enumerate() {
            let (x, y) = (
                u32::try_from(at % stride).expect("small"),
                u32::try_from(at / stride).expect("small"),
            );
            let expected = (
                inside(areas.and_then(|areas| areas.luma), x, y),
                inside(areas.map(|areas| areas.chroma), x, y),
            );
            assert_eq!(
                (luma, chroma),
                expected,
                "surface {surface:?}, view {view:?}, {rect:?}: pixel ({x}, {y})"
            );
        }
    }
}

// The luma area lies within the chroma area, and the chroma-only parts
// cover the rest of it once.
#[test]
fn the_chroma_only_parts_cover_the_rest_once() {
    for (surface, view, rect) in cases(0x5eed_0002, 4_000) {
        let Some(areas) = main_areas(rect, surface, view) else {
            continue;
        };
        let parts = areas.chroma_only();
        for y in areas.chroma.top..areas.chroma.bottom {
            for x in areas.chroma.left..areas.chroma.right {
                let covers = parts
                    .iter()
                    .filter(|part| inside(Some(**part), x, y))
                    .count()
                    + usize::from(inside(areas.luma, x, y));
                assert_eq!(covers, 1, "{areas:?}: pixel ({x}, {y})");
            }
        }
        if let Some(luma) = areas.luma {
            assert!(
                areas.chroma.left <= luma.left
                    && areas.chroma.top <= luma.top
                    && luma.right <= areas.chroma.right
                    && luma.bottom <= areas.chroma.bottom,
                "{areas:?}"
            );
        }
    }
}

// The auxiliary view writes only inside the block area, so its scissor cuts
// nothing upstream writes; the shader decides which pixels of it.
#[test]
fn the_auxiliary_view_writes_within_the_block_area() {
    for layout in [Avc444Layout::V1, Avc444Layout::V2] {
        for (surface, view, rect) in cases(0x5eed_0003, 2_000) {
            let mut frame = Yuv444Frame::new(surface.0, surface.1);
            frame.apply_auxiliary_view(layout, &uniform_view(view, 7), &[upstream_rect(rect)]);
            let area = block_area(rect, surface);
            let (stride, _) = padded(surface.0, surface.1);
            for (at, (luma, chroma)) in written(&frame).into_iter().enumerate() {
                let (x, y) = (
                    u32::try_from(at % stride).expect("small"),
                    u32::try_from(at / stride).expect("small"),
                );
                assert!(!luma, "{layout:?}: the auxiliary view wrote luma");
                assert!(
                    !chroma || inside(area, x, y),
                    "{layout:?}, surface {surface:?}, view {view:?}, {rect:?}: pixel ({x}, {y}) outside {area:?}"
                );
            }
        }
    }
}

// Upstream's edge cases, named: an empty rectangle at an odd column still
// covers its block; one starting right of an odd-width picture covers the
// last column's block; luma can land one column beyond an odd-width picture.
#[test]
fn upstreams_edge_cases_are_kept() {
    let rect =
        |left, top, right, bottom| SurfaceRect::new(left, top, right, bottom).expect("valid");
    let view = PictureSize {
        width: 16,
        height: 16,
    };
    assert_eq!(
        block_area(rect(3, 3, 3, 3), (5, 5)),
        StateRect::new(2, 2, 4, 4)
    );
    assert_eq!(
        block_area(rect(5, 0, 9, 2), (5, 5)),
        StateRect::new(4, 0, 6, 2)
    );
    assert_eq!(block_area(rect(6, 0, 9, 2), (5, 5)), None);
    let areas = main_areas(rect(3, 0, 9, 5), (5, 5), view).expect("areas");
    assert_eq!(
        areas.luma,
        StateRect::new(3, 0, 6, 5),
        "luma up to column 5"
    );
    assert_eq!(areas.chroma, StateRect::new(2, 0, 6, 6).expect("chroma"));
    let empty = main_areas(rect(3, 3, 3, 3), (5, 5), view).expect("areas");
    assert_eq!((empty.luma, empty.chroma_only().len()), (None, 1));
}

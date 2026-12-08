//! The conversion at its limits: 4:4:4 pictures made to put the reverse
//! filter on both sides of its threshold and at its clamps, and the
//! transform at its clamps. The picture is packed into views by upstream's
//! own `split`, for both layouts.

use super::*;
use crate::renderer::avc444::hand_over::{frame_from_texels, planes_of};

/// Chroma blocks as (average, right, below, diagonal): the even-row,
/// even-column sample and the block's other three. The filter computes
/// `4 average - right - below - diagonal`, clamped, and keeps the average
/// when that is less than 30 away.
const BLOCKS: [[u8; 4]; 18] = [
    [100, 90, 90, 90],    // 130: exactly 30 away, replaced
    [100, 90, 90, 91],    // 129: 29 away, kept
    [100, 90, 90, 89],    // 131: 31 away, replaced
    [100, 110, 110, 110], // 70: 30 below, replaced
    [100, 110, 110, 109], // 71: 29 below, kept
    [10, 200, 200, 200],  // clamped to 0, 10 away, kept
    [50, 250, 250, 250],  // clamped to 0, 50 away, replaced
    [200, 0, 0, 0],       // clamped to 255, 55 away, replaced
    [250, 0, 0, 0],       // clamped to 255, 5 away, kept
    [128, 128, 128, 128], // unchanged
    [0, 0, 0, 0],
    [255, 255, 255, 255],
    [30, 0, 0, 0],      // 120, replaced
    [0, 255, 255, 255], // clamped to 0, kept
    [255, 0, 0, 0],     // clamped to 255, kept
    [15, 0, 0, 0],      // 60, replaced
    [20, 0, 0, 10],     // 70, replaced
    [128, 98, 98, 98],  // 218, replaced
];

/// Luma values, the extremes among them, so that every channel of the
/// transform reaches both clamps with the chroma above.
const LUMA: [u8; 7] = [0, 255, 1, 254, 128, 16, 235];

/// A `surface` sized 4:4:4 picture as state texels: luma from `LUMA` on
/// the picture's pixels, chroma blocks from `BLOCKS` (U and V from
/// different ones) on its blocks; the rest as in a new picture, which no
/// view over the surface writes.
fn crafted(surface: (u16, u16)) -> Vec<u8> {
    let (stride, rows) = padded(surface.0, surface.1);
    let (width, height) = (usize::from(surface.0), usize::from(surface.1));
    let mut texels = [0, 128, 128, 0].repeat(stride * rows);
    for row in 0..height.next_multiple_of(2) {
        for col in 0..width.next_multiple_of(2) {
            let block = (row / 2) * (stride / 2) + col / 2;
            let corner = (row % 2) * 2 + col % 2;
            let at = (row * stride + col) * 4;
            if row < height && col < width {
                texels[at] = LUMA[(col + 3 * row) % LUMA.len()];
            }
            texels[at + 1] = BLOCKS[block % BLOCKS.len()][corner];
            texels[at + 2] = BLOCKS[(block * 5 + 3) % BLOCKS.len()][corner];
        }
    }
    texels
}

/// `view` as a test view of its own size over `rects`.
fn test_view(
    view: &ironrdp_egfx::decode::Yuv420Frame,
    source: Source,
    rects: &[SurfaceRect],
) -> TestView {
    let frame = planes_of(view).expect("a split view");
    TestView {
        coded: (frame.width, frame.height),
        frame,
        rects: rects.to_vec(),
        source,
    }
}

// Upstream's split of a made picture, applied to a new state over the whole
// surface, gives that picture on both sides, and its conversion equals
// upstream's: on both sides of the filter's threshold, at its clamps and at
// the transform's.
#[test]
fn the_reverse_filter_and_the_transform_at_their_limits_equal_upstream() {
    let Some(gpu) = gpu() else { return };
    let mut converter = gpu.converter();
    for surface in [(32, 16), (35, 18), (9, 3)] {
        let texels_made = crafted(surface);
        let made = frame_from_texels(surface, &texels_made).expect("a made picture");
        assert!(
            texels(&made) == texels_made,
            "{surface:?}: the made picture is upstream's"
        );
        for layout in LAYOUTS {
            for source in [Source::Memory, Source::Gpu] {
                let (main, auxiliary) = made.split(layout).expect("a split");
                let rects = [whole(surface)];
                let update = TestUpdate {
                    main: Some(test_view(&main, source, &rects)),
                    auxiliary: Some((layout, test_view(&auxiliary, source, &rects))),
                };
                let mut sides = Surface::plain(&gpu, surface);
                sides.apply(
                    &gpu,
                    &mut converter,
                    &update,
                    &format!("made, {layout:?}, {source:?}"),
                );
                assert!(
                    texels(&sides.reference) == texels_made,
                    "{surface:?}, {layout:?}: the split and the views give the made picture back"
                );
            }
        }
    }
}

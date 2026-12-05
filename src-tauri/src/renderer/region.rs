//! A set of surface pixels, kept as disjoint rectangles.
//!
//! The renderer records with it which pixels of a surface are newer on the
//! GPU than in the CPU picture: writers subtract, H.264 pictures add,
//! readers ask `intersects`, and the render thread uploads RGBA damage only
//! for `outside(damage)` (requirements 1.2, 1.3).
//!
//! Upstream's `ironrdp_graphics::Region` only unions and intersects, and
//! uses inclusive rectangles; it cannot subtract, so this one is built.

use super::picture::SurfaceRect;

/// Pixels as non-empty, pairwise disjoint rectangles.
///
/// The rectangles are not in a canonical form (the same pixels can be split
/// differently), so the type offers no equality. With `n` stored rectangles
/// `add` and `subtract` take O(n) time and `intersects` and `outside` O(n)
/// and O(n * m) for `m` pieces; one `subtract` can add at most three
/// rectangles per stored rectangle it cuts, and `add` first removes the area
/// it covers, so covered rectangles never pile up.
#[derive(Debug, Clone, Default)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the layer tracks which pixels the GPU holds")
)]
pub struct Region {
    rects: Vec<SurfaceRect>,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the layer tracks which pixels the GPU holds")
)]
impl Region {
    /// Whether the region covers no pixel.
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    /// Adds the pixels of `rect`.
    pub fn add(&mut self, rect: SurfaceRect) {
        if rect.is_empty() {
            return;
        }
        self.subtract(rect);
        self.rects.push(rect);
    }

    /// Removes the pixels of `rect`.
    pub fn subtract(&mut self, rect: SurfaceRect) {
        if rect.is_empty() {
            return;
        }
        self.rects = cut_all(&self.rects, rect);
    }

    /// Whether any pixel of `rect` is in the region.
    pub fn intersects(&self, rect: SurfaceRect) -> bool {
        self.rects
            .iter()
            .any(|stored| stored.intersection(rect).is_some())
    }
    /// The disjoint rectangles that cover exactly the region.
    pub fn rects(&self) -> &[SurfaceRect] {
        &self.rects
    }

    /// The parts of `rect` that are not in the region.
    pub fn outside(&self, rect: SurfaceRect) -> Vec<SurfaceRect> {
        if rect.is_empty() {
            return Vec::new();
        }
        let mut pieces = vec![rect];
        for stored in &self.rects {
            pieces = cut_all(&pieces, *stored);
        }
        pieces
    }
}

/// `rects` with the pixels of `hole` removed, each rectangle split into at
/// most four disjoint pieces (above, below, left of and right of the hole).
fn cut_all(rects: &[SurfaceRect], hole: SurfaceRect) -> Vec<SurfaceRect> {
    let mut kept = Vec::with_capacity(rects.len());
    for &rect in rects {
        let Some(common) = rect.intersection(hole) else {
            kept.push(rect);
            continue;
        };
        let pieces = [
            SurfaceRect::new(rect.left(), rect.top(), rect.right(), common.top()),
            SurfaceRect::new(rect.left(), common.bottom(), rect.right(), rect.bottom()),
            SurfaceRect::new(rect.left(), common.top(), common.left(), common.bottom()),
            SurfaceRect::new(common.right(), common.top(), rect.right(), common.bottom()),
        ];
        kept.extend(
            pieces
                .into_iter()
                .flatten()
                .filter(|piece| !piece.is_empty()),
        );
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u16 = 12;
    const H: u16 = 10;

    type Model = [[bool; W as usize]; H as usize];

    fn rect(left: u16, top: u16, right: u16, bottom: u16) -> SurfaceRect {
        SurfaceRect::new(left, top, right, bottom).expect("a valid rectangle")
    }

    fn contains(rect: SurfaceRect, x: u16, y: u16) -> bool {
        (rect.left()..rect.right()).contains(&x) && (rect.top()..rect.bottom()).contains(&y)
    }

    fn count_in(rects: &[SurfaceRect], x: u16, y: u16) -> usize {
        rects.iter().filter(|r| contains(**r, x, y)).count()
    }

    fn pixels(region: &Region) -> Vec<(u16, u16)> {
        let mut all = Vec::new();
        for y in 0..H {
            for x in 0..W {
                if count_in(region.rects(), x, y) > 0 {
                    all.push((x, y));
                }
            }
        }
        all
    }

    #[test]
    fn two_overlapping_rectangles_cover_their_union_once() {
        let mut region = Region::default();
        region.add(rect(0, 0, 6, 6));
        region.add(rect(4, 4, 10, 10));
        let area: u32 = region
            .rects()
            .iter()
            .map(|r| u32::from(r.width()) * u32::from(r.height()))
            .sum();
        assert_eq!(area, 36 + 36 - 4);
        assert!(region.intersects(rect(5, 5, 6, 6)));
        assert!(!region.intersects(rect(7, 0, 12, 3)));
    }

    #[test]
    fn a_hole_subtracted_from_the_middle_leaves_a_frame() {
        let mut region = Region::default();
        region.add(rect(0, 0, 9, 9));
        region.subtract(rect(3, 3, 6, 6));
        assert!(!region.intersects(rect(3, 3, 6, 6)));
        assert!(region.intersects(rect(2, 3, 3, 6)));
        assert_eq!(pixels(&region).len(), 81 - 9);
    }

    #[test]
    fn outside_gives_the_part_of_a_straddling_rectangle_the_region_lacks() {
        let mut region = Region::default();
        region.add(rect(0, 0, 4, 4));
        let outside = region.outside(rect(2, 2, 8, 4));
        let area: u32 = outside
            .iter()
            .map(|r| u32::from(r.width()) * u32::from(r.height()))
            .sum();
        assert_eq!(area, 4 * 2);
        assert!(outside.iter().all(|r| r.left() >= 4));
    }

    #[test]
    fn empty_rectangles_change_nothing() {
        let mut region = Region::default();
        region.add(rect(3, 3, 3, 8));
        assert!(region.is_empty());
        region.add(rect(0, 0, 2, 2));
        region.subtract(rect(0, 0, 0, 0));
        assert!(!region.is_empty());
        assert_eq!(pixels(&region).len(), 4);
        assert!(region.outside(rect(5, 5, 5, 9)).is_empty());
    }

    /// xorshift64: deterministic, no dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// A value in `0..=max`.
        fn upto(&mut self, max: u16) -> u16 {
            u16::try_from(self.next() % (u64::from(max) + 1)).expect("below max")
        }

        /// Any rectangle on the grid, edges and empty ones included.
        fn rect(&mut self) -> SurfaceRect {
            let (a, b) = (self.upto(W), self.upto(W));
            let (c, d) = (self.upto(H), self.upto(H));
            rect(a.min(b), c.min(d), a.max(b), c.max(d))
        }
    }

    fn model_set(model: &mut Model, r: SurfaceRect, value: bool) {
        for y in r.top()..r.bottom() {
            for x in r.left()..r.right() {
                model[usize::from(y)][usize::from(x)] = value;
            }
        }
    }

    fn model_has(model: &Model, x: u16, y: u16) -> bool {
        model[usize::from(y)][usize::from(x)]
    }

    #[test]
    fn every_operation_sequence_matches_a_bitmap_model() {
        for seed in 1..=40_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut region = Region::default();
            let mut model: Model = [[false; W as usize]; H as usize];
            for step in 0..150 {
                let r = rng.rect();
                if rng.next().is_multiple_of(2) {
                    region.add(r);
                    model_set(&mut model, r, true);
                } else {
                    region.subtract(r);
                    model_set(&mut model, r, false);
                }
                let context = format!("seed {seed} step {step}");

                assert!(region.rects().iter().all(|r| !r.is_empty()), "{context}");
                let mut any = false;
                for y in 0..H {
                    for x in 0..W {
                        let expected = usize::from(model_has(&model, x, y));
                        any |= expected == 1;
                        assert_eq!(count_in(region.rects(), x, y), expected, "{context}");
                    }
                }
                assert_eq!(region.is_empty(), !any, "{context}");

                for _ in 0..4 {
                    let q = rng.rect();
                    let mut has = false;
                    let outside = region.outside(q);
                    for y in 0..H {
                        for x in 0..W {
                            let in_q = contains(q, x, y);
                            let in_model = model_has(&model, x, y);
                            has |= in_q && in_model;
                            let expected = usize::from(in_q && !in_model);
                            assert_eq!(count_in(&outside, x, y), expected, "{context} {q:?}");
                        }
                    }
                    assert_eq!(region.intersects(q), has, "{context} {q:?}");
                }
            }
        }
    }
}

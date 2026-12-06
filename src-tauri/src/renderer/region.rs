//! A set of surface pixels, kept as disjoint rectangles.
//!
//! The renderer records with it which pixels of a surface are newer on the
//! GPU than in the CPU picture: writers subtract, H.264 pictures add,
//! readers ask `intersects`, and the render thread uploads RGBA damage only
//! for `outside(damage)` (requirements 1.2, 1.3).
//!
//! Upstream's `ironrdp_graphics::Region` only unions and intersects, and
//! uses inclusive rectangles; it cannot subtract, so this one is built.

use super::picture::{OutputPoint, OutputRect, SurfaceRect};

/// The output column and row, exclusive, up to which an [`OutputRegion`]
/// holds pixels: a [`Region`] has 16-bit edges. RDP desktops are far
/// smaller.
const OUTPUT_RANGE_END: u32 = u16::MAX as u32;

/// Pixels as non-empty, pairwise disjoint rectangles.
///
/// The rectangles are not in a canonical form (the same pixels can be split
/// differently), so the type offers no equality. With `n` stored rectangles
/// `add` and `subtract` take O(n) time and `intersects` and `outside` O(n)
/// and O(n * m) for `m` pieces; one `subtract` can add at most three
/// rectangles per stored rectangle it cuts, and `add` first removes the area
/// it covers, so covered rectangles never pile up.
#[derive(Debug, Clone, Default)]
pub struct Region {
    rects: Vec<SurfaceRect>,
}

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

/// Pixels of the session's output: surface regions placed at their origins
/// in the output and clipped to the frame. The render thread uploads RGBA
/// damage only for `outside(damage)` (design "SessionPicture").
///
/// Kept as a [`Region`] whose rectangles are output pixels: its arithmetic
/// does not depend on the space, and those rectangles never leave this type
/// as `SurfaceRect`s. Output pixels from [`OUTPUT_RANGE_END`] on are never
/// held.
#[derive(Debug, Clone, Default)]
pub struct OutputRegion {
    pixels: Region,
}

impl OutputRegion {
    /// The pixels of every surface's region within `frame`, the surface's
    /// pixel (x, y) being the output's pixel `origin` + (x, y). Surfaces may
    /// overlap; one partly outside `frame` adds its visible part only.
    pub fn from_surfaces<'a>(
        frame: OutputRect,
        surfaces: impl IntoIterator<Item = (OutputPoint, &'a Region)>,
    ) -> Self {
        let mut pixels = Region::default();
        for (origin, region) in surfaces {
            for &rect in region.rects() {
                if let Some(placed) = place(origin, rect, frame) {
                    pixels.add(placed);
                }
            }
        }
        Self { pixels }
    }

    /// Whether the region covers no pixel.
    pub fn is_empty(&self) -> bool {
        self.pixels.is_empty()
    }

    /// The region's pixels as disjoint, non-empty rectangles, in no
    /// particular order.
    pub fn rects(&self) -> impl Iterator<Item = OutputRect> + '_ {
        self.pixels
            .rects()
            .iter()
            .filter_map(|&rect| to_output(rect))
    }

    /// The parts of `rect` that are not in the region, as disjoint, non-empty
    /// rectangles.
    pub fn outside(&self, rect: OutputRect) -> Vec<OutputRect> {
        if rect.is_empty() {
            return Vec::new();
        }
        let right = rect.right().min(OUTPUT_RANGE_END);
        let bottom = rect.bottom().min(OUTPUT_RANGE_END);
        let mut pieces: Vec<OutputRect> = in_range(rect.left(), rect.top(), right, bottom)
            .map(|within| {
                self.pixels
                    .outside(within)
                    .into_iter()
                    .filter_map(to_output)
                    .collect()
            })
            .unwrap_or_default();
        // Beyond the range nothing is held: right of it, then below it.
        let beyond = [
            OutputRect::new(
                rect.left().max(OUTPUT_RANGE_END),
                rect.top(),
                rect.right(),
                rect.bottom(),
            ),
            OutputRect::new(
                rect.left(),
                rect.top().max(OUTPUT_RANGE_END),
                right,
                rect.bottom(),
            ),
        ];
        pieces.extend(beyond.into_iter().flatten().filter(|p| !p.is_empty()));
        pieces
    }

    /// Adds the pixels of `other` (spec rdp-h264-zero-copy, task 3.7: the
    /// graphics tap joins the pixels of surfaces that are gone to the held
    /// region it hands the store).
    pub fn add(&mut self, other: &OutputRegion) {
        for &rect in other.pixels.rects() {
            self.pixels.add(rect);
        }
    }

    /// Removes the pixels of `rect`; a part beyond the held range was never
    /// held.
    pub fn subtract(&mut self, rect: OutputRect) {
        if let Some(within) = in_range(
            rect.left(),
            rect.top(),
            rect.right().min(OUTPUT_RANGE_END),
            rect.bottom().min(OUTPUT_RANGE_END),
        ) {
            self.pixels.subtract(within);
        }
    }

    /// Whether any pixel of `rect` is in the region.
    pub fn intersects(&self, rect: OutputRect) -> bool {
        in_range(
            rect.left(),
            rect.top(),
            rect.right().min(OUTPUT_RANGE_END),
            rect.bottom().min(OUTPUT_RANGE_END),
        )
        .is_some_and(|within| self.pixels.intersects(within))
    }
}

/// `rect` of a surface at `origin`, in output pixels, clipped to `frame` and
/// to the range a [`Region`] holds; `None` when nothing is left. Saturating
/// sums are exact here: a sum past `u32::MAX` is past every frame edge too.
fn place(origin: OutputPoint, rect: SurfaceRect, frame: OutputRect) -> Option<SurfaceRect> {
    let left = origin.x.saturating_add(u32::from(rect.left()));
    let top = origin.y.saturating_add(u32::from(rect.top()));
    let right = origin.x.saturating_add(u32::from(rect.right()));
    let bottom = origin.y.saturating_add(u32::from(rect.bottom()));
    in_range(
        left.max(frame.left()),
        top.max(frame.top()),
        right.min(frame.right()).min(OUTPUT_RANGE_END),
        bottom.min(frame.bottom()).min(OUTPUT_RANGE_END),
    )
    .filter(|placed| !placed.is_empty())
}

/// Output edges as a rectangle a [`Region`] can hold; `None` when inverted
/// or past its range.
fn in_range(left: u32, top: u32, right: u32, bottom: u32) -> Option<SurfaceRect> {
    SurfaceRect::new(
        u16::try_from(left).ok()?,
        u16::try_from(top).ok()?,
        u16::try_from(right).ok()?,
        u16::try_from(bottom).ok()?,
    )
}

/// A rectangle of an [`OutputRegion`]'s pixels as the output rectangle it is.
fn to_output(rect: SurfaceRect) -> Option<OutputRect> {
    OutputRect::new(
        u32::from(rect.left()),
        u32::from(rect.top()),
        u32::from(rect.right()),
        u32::from(rect.bottom()),
    )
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

    // Output regions: surface regions placed in the output.

    /// The output grid of the model; the frame is smaller, so surfaces and
    /// queries reach past it.
    const OW: u32 = 20;
    const OH: u32 = 16;
    const FRAME_W: u32 = 14;
    const FRAME_H: u32 = 10;

    type OutputModel = [[bool; OW as usize]; OH as usize];

    fn out(left: u32, top: u32, right: u32, bottom: u32) -> OutputRect {
        OutputRect::new(left, top, right, bottom).expect("a valid rectangle")
    }

    fn at(x: u32, y: u32) -> OutputPoint {
        OutputPoint { x, y }
    }

    fn frame() -> OutputRect {
        out(0, 0, FRAME_W, FRAME_H)
    }

    fn region_of(rects: &[SurfaceRect]) -> Region {
        let mut region = Region::default();
        for &r in rects {
            region.add(r);
        }
        region
    }

    fn out_contains(rect: OutputRect, x: u32, y: u32) -> bool {
        (rect.left()..rect.right()).contains(&x) && (rect.top()..rect.bottom()).contains(&y)
    }

    fn out_count(rects: &[OutputRect], x: u32, y: u32) -> usize {
        rects.iter().filter(|r| out_contains(**r, x, y)).count()
    }

    fn out_area(rects: &[OutputRect]) -> u64 {
        rects
            .iter()
            .map(|r| u64::from(r.width()) * u64::from(r.height()))
            .sum()
    }

    fn overlap(a: OutputRect, b: OutputRect) -> bool {
        a.left().max(b.left()) < a.right().min(b.right())
            && a.top().max(b.top()) < a.bottom().min(b.bottom())
    }

    /// The pixels of the frame the region holds.
    fn held_area(held: &OutputRegion) -> u64 {
        u64::from(FRAME_W * FRAME_H) - out_area(&held.outside(frame()))
    }

    #[test]
    fn surface_regions_are_placed_at_their_origins() {
        let a = region_of(&[rect(0, 0, 2, 2)]);
        let b = region_of(&[rect(1, 1, 3, 2)]);
        let held = OutputRegion::from_surfaces(frame(), [(at(1, 1), &a), (at(6, 4), &b)]);
        assert!(!held.is_empty());
        assert_eq!(held_area(&held), 4 + 2);
        assert!(held.outside(out(1, 1, 3, 3)).is_empty(), "a at (1, 1)");
        assert!(held.outside(out(7, 5, 9, 6)).is_empty(), "b at (7, 5)");
        assert_eq!(held.outside(out(0, 0, 1, 1)), vec![out(0, 0, 1, 1)]);
        assert_eq!(held.outside(out(6, 5, 7, 6)), vec![out(6, 5, 7, 6)]);
    }

    #[test]
    fn a_surface_partly_outside_the_frame_holds_only_its_visible_part() {
        let s = region_of(&[rect(0, 0, 6, 6)]);
        let held = OutputRegion::from_surfaces(frame(), [(at(11, 7), &s)]);
        assert_eq!(held_area(&held), 3 * 3);
        assert!(held.outside(out(11, 7, 14, 10)).is_empty());
        let beyond = out(14, 10, 17, 13);
        assert_eq!(held.outside(beyond), vec![beyond], "nothing past the frame");
    }

    #[test]
    fn surfaces_outside_the_frame_or_past_the_coordinate_range_hold_nothing() {
        let s = region_of(&[rect(0, 0, 6, 6)]);
        let held = OutputRegion::from_surfaces(
            frame(),
            [
                (at(FRAME_W, 0), &s),
                (at(0, FRAME_H), &s),
                (at(u32::MAX - 2, 0), &s),
                (at(0, u32::MAX), &s),
            ],
        );
        assert!(held.is_empty());
        assert_eq!(held.outside(frame()), vec![frame()]);
    }

    #[test]
    fn overlapping_surfaces_hold_their_union_and_empty_regions_nothing() {
        let a = region_of(&[rect(0, 0, 4, 4)]);
        let b = region_of(&[rect(0, 0, 4, 4)]);
        let empty = Region::default();
        let held = OutputRegion::from_surfaces(
            frame(),
            [(at(0, 0), &a), (at(2, 2), &b), (at(5, 5), &empty)],
        );
        assert_eq!(held_area(&held), 16 + 16 - 4);

        let none = OutputRegion::from_surfaces(frame(), [(at(3, 3), &empty)]);
        assert!(none.is_empty());
        assert!(OutputRegion::default().is_empty());
        assert!(OutputRegion::default().outside(out(2, 2, 2, 5)).is_empty());
    }

    #[test]
    fn output_past_the_surface_coordinate_range_is_never_held() {
        let s = region_of(&[rect(0, 0, 10, 10)]);
        let big = out(0, 0, 100_000, 100_000);
        let held = OutputRegion::from_surfaces(big, [(at(65_530, 65_530), &s)]);
        assert!(!held.is_empty());
        // Held: the 5x5 pixels from 65530 below the range's end, 65535.
        let q = out(65_528, 65_528, 70_000, 65_536);
        let outside = held.outside(q);
        assert_eq!(out_area(&outside), out_area(&[q]) - 25);
        assert!(outside.iter().all(|r| !r.is_empty()));
        assert!(outside.iter().all(|r| r.left() >= q.left()
            && r.right() <= q.right()
            && r.top() >= q.top()
            && r.bottom() <= q.bottom()));
        let hole = out(65_530, 65_530, 65_535, 65_535);
        assert!(outside.iter().all(|r| !overlap(*r, hole)));
        for (i, a) in outside.iter().enumerate() {
            for b in &outside[i + 1..] {
                assert!(!overlap(*a, *b), "{a:?} {b:?}");
            }
        }
        // Wholly past the range: the rectangle itself.
        let far = out(70_000, 0, 70_010, 5);
        assert_eq!(held.outside(far), vec![far]);
    }

    // Task 3.7: the tap joins regions, takes rectangles out of them and asks
    // whether a rectangle meets them; past the range nothing is held, so
    // nothing there meets or is taken.
    #[test]
    fn regions_join_lose_rectangles_and_answer_whether_a_rectangle_meets_them() {
        let a = OutputRegion::from_surfaces(frame(), [(at(0, 0), &region_of(&[rect(0, 0, 4, 4)]))]);
        let b = OutputRegion::from_surfaces(frame(), [(at(2, 2), &region_of(&[rect(0, 0, 4, 4)]))]);
        let mut joined = a.clone();
        joined.add(&b);
        assert_eq!(held_area(&joined), 16 + 16 - 4);
        assert!(joined.intersects(out(5, 5, 6, 6)));
        assert!(!joined.intersects(out(6, 0, 9, 2)));
        assert!(
            !joined.intersects(out(3, 3, 3, 9)),
            "an empty rectangle meets nothing"
        );

        // Of the 16 pixels of the square, 14 were held: (4, 1) and (1, 4)
        // were in neither.
        joined.subtract(out(1, 1, 5, 5));
        assert_eq!(held_area(&joined), 28 - 14);
        assert!(!joined.intersects(out(1, 1, 5, 5)));
        assert!(joined.intersects(out(0, 0, 1, 1)));
        assert!(joined.intersects(out(5, 5, 6, 6)));
        joined.subtract(out(0, 0, 0, 9));
        assert_eq!(held_area(&joined), 14, "an empty rectangle takes nothing");

        let edge = OutputRegion::from_surfaces(
            out(0, 0, 100_000, 100_000),
            [(at(65_530, 0), &region_of(&[rect(0, 0, 10, 10)]))],
        );
        assert!(!edge.intersects(out(65_535, 0, 70_000, 10)));
        assert!(edge.intersects(out(65_534, 0, 70_000, 10)));
        let mut trimmed = edge.clone();
        trimmed.subtract(out(65_532, 0, 70_000, 100_000));
        assert!(!trimmed.intersects(out(65_532, 0, 70_000, 10)));
        assert!(trimmed.intersects(out(65_530, 0, 65_532, 10)));
        let mut untouched = edge;
        untouched.subtract(out(70_000, 0, 70_010, 5));
        assert!(untouched.intersects(out(65_530, 0, 65_535, 10)));

        let mut empty = OutputRegion::default();
        empty.add(&OutputRegion::default());
        assert!(empty.is_empty());
    }

    impl Rng {
        /// Any output rectangle on the model's grid, empty ones included.
        fn out_rect(&mut self) -> OutputRect {
            let (a, b) = (self.out_upto(OW), self.out_upto(OW));
            let (c, d) = (self.out_upto(OH), self.out_upto(OH));
            out(a.min(b), c.min(d), a.max(b), c.max(d))
        }

        fn out_upto(&mut self, max: u32) -> u32 {
            u32::from(self.upto(u16::try_from(max).expect("a small grid")))
        }
    }

    #[test]
    fn outside_matches_a_bitmap_model_of_placed_surfaces() {
        for seed in 1..=60_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let count = rng.upto(3);
            let mut surfaces = Vec::new();
            for _ in 0..count {
                let origin = at(rng.out_upto(OW - 2), rng.out_upto(OH - 2));
                let mut region = Region::default();
                for _ in 0..rng.upto(4) {
                    let r = rng.rect();
                    if rng.next().is_multiple_of(3) {
                        region.subtract(r);
                    } else {
                        region.add(r);
                    }
                }
                surfaces.push((origin, region));
            }
            let held = OutputRegion::from_surfaces(
                frame(),
                surfaces.iter().map(|(origin, region)| (*origin, region)),
            );

            let mut model: OutputModel = [[false; OW as usize]; OH as usize];
            for (origin, region) in &surfaces {
                for r in region.rects() {
                    for y in r.top()..r.bottom() {
                        for x in r.left()..r.right() {
                            let (ox, oy) = (origin.x + u32::from(x), origin.y + u32::from(y));
                            if ox < FRAME_W && oy < FRAME_H {
                                model[oy as usize][ox as usize] = true;
                            }
                        }
                    }
                }
            }
            let any = model.iter().flatten().any(|&held| held);
            assert_eq!(held.is_empty(), !any, "seed {seed}");

            for _ in 0..20 {
                let q = rng.out_rect();
                let outside = held.outside(q);
                assert!(outside.iter().all(|r| !r.is_empty()), "seed {seed} {q:?}");
                for y in 0..OH {
                    for x in 0..OW {
                        let expected =
                            usize::from(out_contains(q, x, y) && !model[y as usize][x as usize]);
                        assert_eq!(
                            out_count(&outside, x, y),
                            expected,
                            "seed {seed} {q:?} at ({x}, {y})"
                        );
                    }
                }
            }
        }
    }
}

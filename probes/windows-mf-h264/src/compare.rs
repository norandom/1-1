//! Plane comparisons and timing statistics.

use std::fmt;

use crate::stream::{I420, Nv12};

/// Differences between two planes of the same size.
#[derive(Clone, Debug, Default)]
pub struct PlaneDiff {
    pub plane: &'static str,
    pub samples: usize,
    pub differing: usize,
    /// First difference: column, row, left value, right value.
    pub first: Option<(usize, usize, u8, u8)>,
    pub max_abs: u8,
}

impl PlaneDiff {
    pub fn equal(&self) -> bool {
        self.differing == 0
    }
}

impl fmt::Display for PlaneDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.first {
            None => write!(f, "{} equal ({} samples)", self.plane, self.samples),
            Some((x, y, a, b)) => write!(
                f,
                "{} differs in {} of {} samples, first at ({x}, {y}): {a} vs {b}, max |diff| {}",
                self.plane, self.differing, self.samples, self.max_abs
            ),
        }
    }
}

/// Compares `width` x `height` samples of two planes with the given row
/// strides.
pub fn plane(
    name: &'static str,
    (a, a_stride): (&[u8], usize),
    (b, b_stride): (&[u8], usize),
    (width, height): (usize, usize),
) -> PlaneDiff {
    let mut diff = PlaneDiff {
        plane: name,
        samples: width * height,
        ..PlaneDiff::default()
    };
    for row in 0..height {
        let left = &a[row * a_stride..row * a_stride + width];
        let right = &b[row * b_stride..row * b_stride + width];
        if left == right {
            continue;
        }
        for (col, (&l, &r)) in left.iter().zip(right).enumerate() {
            if l != r {
                diff.differing += 1;
                diff.max_abs = diff.max_abs.max(l.abs_diff(r));
                diff.first.get_or_insert((col, row, l, r));
            }
        }
    }
    diff
}

/// Luma and the two chroma planes of an NV12 picture against an I420 one.
pub fn nv12_against_i420(nv12: &Nv12, i420: &I420) -> [PlaneDiff; 3] {
    let (w, h) = (nv12.width.min(i420.width), nv12.height.min(i420.height));
    let (cw, ch) = (w / 2, h / 2);
    let split =
        |offset: usize| -> Vec<u8> { nv12.uv.iter().skip(offset).step_by(2).copied().collect() };
    let (u, v) = (split(0), split(1));
    [
        plane("Y", (&nv12.y, nv12.width), (&i420.y, i420.width), (w, h)),
        plane(
            "Cb",
            (&u, nv12.width / 2),
            (&i420.u, i420.width / 2),
            (cw, ch),
        ),
        plane(
            "Cr",
            (&v, nv12.width / 2),
            (&i420.v, i420.width / 2),
            (cw, ch),
        ),
    ]
}

/// Luma and interleaved chroma of two NV12 pictures.
pub fn nv12_against_nv12(a: &Nv12, b: &Nv12) -> [PlaneDiff; 2] {
    let (w, h) = (a.width.min(b.width), a.height.min(b.height));
    [
        plane("Y", (&a.y, a.width), (&b.y, b.width), (w, h)),
        plane("CbCr", (&a.uv, a.width), (&b.uv, b.width), (w, h / 2)),
    ]
}

/// PSNR in dB of two tightly packed planes of the same size (infinite
/// when equal).
pub fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let sum: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| {
            let d = f64::from(x) - f64::from(y);
            d * d
        })
        .sum();
    let mse = sum / a.len().min(b.len()).max(1) as f64;
    if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

/// Median and 95th percentile of a set of milliseconds.
#[derive(Clone, Copy, Debug, Default)]
pub struct Spread {
    pub count: usize,
    pub median: f64,
    pub p95: f64,
    pub max: f64,
}

impl Spread {
    pub fn of(values: &[f64]) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
        Self {
            count: sorted.len(),
            median: at(0.5),
            p95: at(0.95),
            max: sorted[sorted.len() - 1],
        }
    }
}

impl fmt::Display for Spread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "median {:.2} ms, p95 {:.2} ms, max {:.2} ms (n={})",
            self.median, self.p95, self.max, self.count
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_difference_is_reported_with_position_and_values() {
        let a = [1u8, 2, 3, 4, 5, 6];
        let b = [1u8, 2, 3, 9, 5, 7];
        let diff = plane("Y", (&a, 3), (&b, 3), (3, 2));
        assert_eq!(diff.differing, 2);
        assert_eq!(diff.first, Some((0, 1, 4, 9)));
        assert_eq!(diff.max_abs, 5);
    }

    #[test]
    fn the_spread_takes_median_and_p95() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        let spread = Spread::of(&values);
        assert_eq!(spread.median, 51.0);
        assert_eq!(spread.p95, 95.0);
    }
}

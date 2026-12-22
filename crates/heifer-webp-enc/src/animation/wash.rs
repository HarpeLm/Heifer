//! Washes: translucent layers of a single colour, which fade what is shown for a few bytes.

use super::canvas::{Area, Canvas};

/// Highest opacity of a wash. More would show how coarsely its colour is coded.
const MAX_ALPHA: u8 = 96;

/// Washes in a row that a block may get: decoders do not all round the same way.
const MAX_WASHES: u8 = 8;

/// Largest excess of a block to wash, against that of a block to code again.
const CLOSE: f32 = 0.5;

/// About how many blocks to try a wash on.
const SAMPLE: usize = 128;

/// Excess after a rough wash, for half of the blocks, over which there is none to find.
const HOPELESS: f32 = 8.0;

/// What to do with a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Leave,
    Wash,
    Code,
}

/// A layer to blend with some blocks, and to code others again.
#[derive(Debug)]
pub(super) struct Wash {
    /// The colour and its opacity.
    pub layer: [u8; 4],
    /// For each block of the canvas.
    pub steps: Vec<Step>,
}

impl Wash {
    /// The best wash of the blocks that have to change, or none when it would not spare many.
    pub fn find(
        canvas: &Canvas,
        source: &[u8],
        again: &[bool],
        width: usize,
        tolerance: f32,
    ) -> Option<Self> {
        let blocks = &canvas.blocks;
        let same =
            |a: &[u8], b: &[u8], block: Area| block.rows(width).all(|r| a[r.clone()] == b[r]);
        let opaque = |rgba: &[u8], block: Area| {
            let mut pixels = block.rows(width).flat_map(|row| rgba[row].chunks_exact(4));
            pixels.all(|px| px[3] == 255)
        };
        let mut steps = vec![Step::Leave; blocks.len()];
        let mut washable = Vec::new();
        let mut code = 0;
        for (index, &block) in blocks.iter().enumerate() {
            if same(&canvas.coded, source, block) {
                continue;
            }
            let again = again[index];
            if again {
                steps[index] = Step::Code;
                code += 1;
            }
            if canvas.washes[index] < MAX_WASHES
                && opaque(source, block)
                && opaque(&canvas.coded, block)
            {
                washable.push((index, again));
            }
        }
        let excess = |layer, index: usize| {
            let layer = Some(layer);
            canvas
                .missing_after(source, blocks[index], width, tolerance, layer)
                .0
        };
        let again: Vec<usize> = washable.iter().filter(|b| b.1).map(|b| b.0).collect();
        // Whether a wash of these would leave few others.
        let enough = |count: usize| count > 0 && count * 4 >= code * 3;
        if !enough(again.len()) {
            return None;
        }
        // Something else may happen in a part of the picture: fits each quarter, takes what suits
        // the others the best, then fits the half that this suits best.
        let fit =
            |indices: &[usize]| fit(canvas, source, width, indices.iter().map(|&i| blocks[i]));
        let step = again.len().div_ceil(SAMPLE);
        let half = |layer: [u8; 4]| {
            let sample = again.iter().step_by(step);
            let mut ranks: Vec<_> = sample.map(|&i| (excess(layer, i), i)).collect();
            ranks.sort_by(|a, b| a.0.total_cmp(&b.0));
            ranks.truncate(ranks.len() / 2 + 1);
            let worst = ranks.last().map_or(f32::MAX, |rank| rank.0);
            (
                worst,
                ranks.into_iter().map(|rank| rank.1).collect::<Vec<_>>(),
            )
        };
        let quarters = again.chunks(again.len().div_ceil(4));
        let halves = quarters.filter_map(fit).map(half);
        let (worst, best) = halves.min_by(|a, b| a.0.total_cmp(&b.0))?;
        if worst > HOPELESS {
            return None;
        }
        let layer = fit(&best)?;
        let sample = again.iter().step_by(step);
        if sample.filter(|&&i| excess(layer, i) < CLOSE).count() * step * 3 < again.len() * 2 {
            return None;
        }
        let mut spared = 0;
        for &(index, again) in &washable {
            let limit = if again {
                CLOSE
            } else {
                CLOSE.min(canvas.missing(source, blocks[index], width, tolerance).0)
            };
            if excess(layer, index) < limit {
                steps[index] = Step::Wash;
                spared += usize::from(again);
            }
        }
        enough(spared).then_some(Self { layer, steps })
    }
}

/// The layer that takes `blocks` the closest to `source`.
fn fit(
    canvas: &Canvas,
    source: &[u8],
    width: usize,
    blocks: impl Iterator<Item = Area>,
) -> Option<[u8; 4]> {
    // Sums of the old and new values of each channel, of the squares of the old ones and of the
    // products.
    let mut sums = [[0u64; 4]; 3];
    let mut count = 0;
    for block in blocks {
        for row in block.rows(width) {
            let old = canvas.coded[row.clone()].chunks_exact(4);
            for (old, new) in old.zip(source[row].chunks_exact(4)) {
                for (sums, (&old, &new)) in sums.iter_mut().zip(old.iter().zip(new)) {
                    let (old, new) = (u64::from(old), u64::from(new));
                    sums[0] += old;
                    sums[1] += new;
                    sums[2] += old * old;
                    sums[3] += old * new;
                }
            }
        }
        count += block.pixels();
    }
    if count == 0 {
        return None;
    }
    // The error of `(1 - a) * old + a * colour`, apart from what does not depend on `a`.
    let error = |alpha: u8| {
        let a = f64::from(alpha) / 255.0;
        let mut colour = [0; 3];
        let mut error = 0.0;
        for (colour, sums) in colour.iter_mut().zip(&sums) {
            let [old, new, squares, products] = sums.map(|sum| sum as f64 / count as f64);
            let variance = squares - old * old;
            let covariance = products - old * new;
            let kept = 1.0 - a;
            let best = if alpha == 0 {
                0.0
            } else {
                (new - kept * old) / a
            };
            *colour = best.round().clamp(0.0, 255.0) as u8;
            let shift = new - kept * old - a * f64::from(*colour);
            error += kept * kept * variance - 2.0 * kept * covariance + shift * shift;
        }
        (error, colour)
    };
    let layers = (0..=MAX_ALPHA).map(|alpha| (alpha, error(alpha)));
    let (alpha, (_, [r, g, b])) = layers.min_by(|a, b| a.1.0.total_cmp(&b.1.0))?;
    (alpha > 0).then_some([r, g, b, alpha])
}

/// What decoders make of an alpha when they blend a pixel of alpha `new` over it.
pub(super) fn blend_alpha(old: u8, new: u8) -> u8 {
    match new {
        0 => old,
        _ => new + ((u16::from(old) * (256 - u16::from(new))) >> 8) as u8,
    }
}

/// An opaque value after a layer of this opacity, not 0.
pub(super) fn blend(old: u8, new: u8, alpha: u8) -> u8 {
    let [old, new, alpha] = [old, new, alpha].map(u16::from);
    over_255(new * alpha + old * (255 - alpha))
}

/// [`blend`] for opaque pixels, which stay so.
pub(super) fn blend_line<const N: usize>(line: &mut [u8; N], [r, g, b, alpha]: [u8; 4]) {
    let kept = 255 - u16::from(alpha);
    let kept = [kept, kept, kept, 255];
    let added = [r, g, b].map(|colour| u16::from(colour) * u16::from(alpha));
    let added = [added[0], added[1], added[2], 1];
    for px in line.as_chunks_mut::<4>().0 {
        *px = std::array::from_fn(|i| over_255(u16::from(px[i]) * kept[i] + added[i]));
    }
}

/// Divides by 255 as libwebp does: down, even from whole numbers.
fn over_255(sum: u16) -> u8 {
    let sum = sum.saturating_sub(1);
    ((sum + 1 + (sum >> 8)) >> 8) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blends_as_decoders() {
        for alpha in 0..=255 {
            assert_eq!(blend_alpha(255, alpha), 255);
            assert_eq!(blend_alpha(0, alpha), alpha);
        }
        assert_eq!(blend_alpha(50, 50), 90);
        for (old, new, alpha) in (0..=255).flat_map(|a| [(a, 255 - a, 1 + a / 3), (a, 9, 255)]) {
            let alpha = u32::from(alpha);
            let kept = (255 * (256 - alpha)) >> 8;
            let sum = u32::from(new) * alpha + u32::from(old) * kept;
            let expected = (sum * ((1 << 24) / (alpha + kept))) >> 24;
            assert_eq!(u32::from(blend(old, new, alpha as u8)), expected);
        }
    }

    #[test]
    fn finds_fades_and_spares_other_changes() {
        let (width, height) = (160, 96);
        let pixels = |f: &dyn Fn(usize, usize) -> u8| -> Vec<u8> {
            (0..width * height)
                .flat_map(|i| {
                    let v = f(i % width, i / width);
                    [v, v / 2, 255 - v, 255]
                })
                .collect()
        };
        let old = pixels(&|x, y| (x + y) as u8);
        let mut new = old.clone();
        // A fade to black, but for a corner that something covers.
        new.chunks_exact_mut(4).enumerate().for_each(|(i, px)| {
            let corner = i % width < 32 && i / width < 32;
            let value = |v: u8| {
                if corner {
                    255 - v
                } else {
                    (f32::from(v) * 0.9) as u8
                }
            };
            px[..3].iter_mut().for_each(|v| *v = value(*v));
        });
        let canvas = Canvas::new(old.clone(), width, true);
        let wash = Wash::find(&canvas, &new, &[true; 240], width, 3.0).unwrap();
        assert!((24..=28).contains(&wash.layer[3]), "{:?}", wash.layer);
        assert!(wash.layer[..3].iter().all(|&v| v < 16), "{:?}", wash.layer);
        for (index, step) in wash.steps.iter().enumerate() {
            let corner = index % 20 < 4 && index / 20 < 4;
            let expected = if corner { Step::Code } else { Step::Wash };
            assert_eq!(*step, expected, "block {index}");
        }
        assert!(Wash::find(&canvas, &old, &[true; 240], width, 3.0).is_none());
    }
}

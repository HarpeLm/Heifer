//! Backward references, colour cache and the choice of a parse (RFC 9649 §3.6).

use super::cluster::{Groups, Layout};
use super::threads;

/// Longest copy.
pub(super) const MAX_LENGTH: usize = 4096;
/// Farthest copy, once the codes of nearby pixels are set aside.
const MAX_DISTANCE: usize = (1 << 20) - NEAR_CODES;
/// Distance codes that stand for a position relative to the current pixel.
const NEAR_CODES: usize = 120;

/// What codes one or more pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Token {
    /// Pixels copied; zero for a single coded pixel.
    pub length: u16,
    /// Distance code of a copy. For a single pixel, zero for a literal, else 1 + the cache index.
    pub code: u32,
}

impl Token {
    const LITERAL: Self = Self { length: 0, code: 0 };

    /// Number of pixels coded.
    #[inline]
    pub(super) fn pixels(self) -> usize {
        usize::from(self.length).max(1)
    }
}

/// Prefix symbol of a length or distance code, number of extra bits and their value.
#[inline]
pub(super) const fn prefix(value: u32) -> (usize, u32, u32) {
    if value <= 4 {
        return (value as usize - 1, 0, 0);
    }
    let v = value - 1;
    let high = 31 - v.leading_zeros();
    let second = (v >> (high - 1)) & 1;
    let extra = high - 1;
    ((2 * high + second) as usize, extra, v & ((1 << extra) - 1))
}

/// Offsets (left, up) of the distance codes 1 to 120, §3.6.2.2.1.
#[rustfmt::skip]
const NEAR: [(i8, i8); NEAR_CODES] = [
    (0, 1), (1, 0), (1, 1), (-1, 1), (0, 2), (2, 0), (1, 2), (-1, 2), (2, 1), (-2, 1), (2, 2), (-2, 2),
    (0, 3), (3, 0), (1, 3), (-1, 3), (3, 1), (-3, 1), (2, 3), (-2, 3), (3, 2), (-3, 2), (0, 4), (4, 0),
    (1, 4), (-1, 4), (4, 1), (-4, 1), (3, 3), (-3, 3), (2, 4), (-2, 4), (4, 2), (-4, 2), (0, 5), (3, 4),
    (-3, 4), (4, 3), (-4, 3), (5, 0), (1, 5), (-1, 5), (5, 1), (-5, 1), (2, 5), (-2, 5), (5, 2), (-5, 2),
    (4, 4), (-4, 4), (3, 5), (-3, 5), (5, 3), (-5, 3), (0, 6), (6, 0), (1, 6), (-1, 6), (6, 1), (-6, 1),
    (2, 6), (-2, 6), (6, 2), (-6, 2), (4, 5), (-4, 5), (5, 4), (-5, 4), (3, 6), (-3, 6), (6, 3), (-6, 3),
    (0, 7), (7, 0), (1, 7), (-1, 7), (5, 5), (-5, 5), (7, 1), (-7, 1), (4, 6), (-4, 6), (6, 4), (-6, 4),
    (2, 7), (-2, 7), (7, 2), (-7, 2), (3, 7), (-3, 7), (7, 3), (-7, 3), (5, 6), (-5, 6), (6, 5), (-6, 5),
    (8, 0), (4, 7), (-4, 7), (7, 4), (-7, 4), (8, 1), (8, 2), (6, 6), (-6, 6), (8, 3), (5, 7), (-5, 7),
    (7, 5), (-7, 5), (8, 4), (6, 7), (-6, 7), (7, 6), (-7, 6), (8, 5), (7, 7), (-7, 7), (8, 6), (8, 7),
];

/// Side of the grid of nearby pixels: 8 rows of 16, from 8 to the left to 7 to the right.
const GRID: usize = 128;

/// The nearby positions of an image, by row above then from left to right.
struct Grid {
    /// Distance code and distance of each cell; zero for the cells that no code reaches.
    code: [u8; GRID],
    distance: [usize; GRID],
}

impl Grid {
    fn new(width: usize) -> Self {
        let mut grid = Self {
            code: [0; GRID],
            distance: [0; GRID],
        };
        for (i, &(left, up)) in NEAR.iter().enumerate() {
            let distance = isize::from(left) + isize::from(up) * width as isize;
            if distance >= 1 {
                let cell = usize::from(up as u8) * 16 + (8 - left) as usize;
                grid.code[cell] = i as u8 + 1;
                grid.distance[cell] = distance as usize;
            }
        }
        grid
    }

    /// The code of a distance: the shortest nearby one, or the plain distance.
    fn code_of(&self, distance: usize) -> u32 {
        (0..GRID)
            .filter(|&c| self.distance[c] == distance)
            .map(|c| u32::from(self.code[c]))
            .min()
            .unwrap_or((distance + NEAR_CODES) as u32)
    }
}

/// Index of a colour in a cache of `1 << bits` entries.
#[inline]
const fn cache_index(p: u32, bits: u32) -> usize {
    (p.wrapping_mul(0x1e35_a7bd) >> (32 - bits)) as usize
}

/// Marks a pixel that is not in the cache.
pub(super) const MISS: u16 = u16::MAX;

/// For each pixel, its index in the colour cache when the cache holds it at that point. Copied
/// pixels enter the cache too, so this does not depend on the parse.
pub(super) fn cache_hits(px: &[u32], bits: u32) -> Vec<u16> {
    if bits == 0 {
        return Vec::new();
    }
    let mut cache = vec![0u32; 1 << bits];
    px.iter()
        .map(|&p| {
            let i = cache_index(p, bits);
            let hit = cache[i] == p;
            cache[i] = p;
            if hit { i as u16 } else { MISS }
        })
        .collect()
}

/// For each pixel, the last place before it that starts with the same few pixels.
pub(super) struct Chains {
    previous: Vec<u32>,
}

const NO_POSITION: u32 = u32::MAX;

impl Chains {
    pub(super) fn new(px: &[u32]) -> Self {
        let bits = (usize::BITS - px.len().leading_zeros()).clamp(8, 18);
        let mut last = vec![NO_POSITION; 1 << bits];
        let mut previous = vec![NO_POSITION; px.len()];
        let mut run_end = 0;
        for i in 0..px.len().saturating_sub(1) {
            let (p, q) = (px[i], px[i + 1]);
            // Inside a run of one colour, only places with as much of the run left are of use.
            let key = if p == q {
                if run_end <= i {
                    run_end = i + px[i..].iter().take_while(|&&r| r == p).count();
                }
                ((run_end - i) as u32).min(MAX_LENGTH as u32)
            } else {
                q ^ 0x8000_0000
            };
            let hash = p
                .wrapping_mul(0x9e37_79b1)
                .rotate_left(15)
                .wrapping_add(key)
                .wrapping_mul(0x85eb_ca77);
            let slot = &mut last[(hash >> (32 - bits)) as usize];
            previous[i] = *slot;
            *slot = i as u32;
        }
        Self { previous }
    }
}

/// Pixels in common from positions `a < b`, at most `limit`.
#[inline]
fn common(px: &[u32], a: usize, b: usize, limit: usize) -> usize {
    px[a..a + limit]
        .iter()
        .zip(&px[b..b + limit])
        .take_while(|(x, y)| x == y)
        .count()
}

/// Shortest copy the greedy parse makes.
const GREEDY_MIN: usize = 3;

/// A quick parse: the longest copy among the pixel to the left, the one above and the last place
/// that began alike.
pub(super) fn greedy(
    px: &[u32],
    width: usize,
    hits: &[u16],
    chains: Option<&Chains>,
) -> Vec<Token> {
    let grid = Grid::new(width);
    let (left, up) = (grid.code_of(1), grid.code_of(width));
    let mut tokens = Vec::with_capacity(px.len() / 2);
    let mut i = 0;
    while i < px.len() {
        let limit = (px.len() - i).min(MAX_LENGTH);
        let mut best = (0, 0);
        if i > 0 && px[i] == px[i - 1] {
            best = (common(px, i - 1, i, limit), left);
        }
        if i >= width && px[i] == px[i - width] {
            let length = common(px, i - width, i, limit);
            if length > best.0 {
                best = (length, up);
            }
        }
        if let Some(chains) = chains
            && best.0 < 32
        {
            let at = chains.previous[i] as usize;
            if at < i && i - at <= MAX_DISTANCE && px[at] == px[i] {
                let length = common(px, at, i, limit);
                // A plain distance costs more than a nearby one.
                if length > best.0 + 1 {
                    best = (length, grid.code_of(i - at));
                }
            }
        }
        if best.0 >= GREEDY_MIN {
            tokens.push(Token {
                length: best.0 as u16,
                code: best.1,
            });
            i += best.0;
        } else {
            tokens.push(single(hits, i));
            i += 1;
        }
    }
    tokens
}

#[inline]
fn single(hits: &[u16], i: usize) -> Token {
    match hits.get(i) {
        Some(&hit) if hit != MISS => Token {
            length: 0,
            code: u32::from(hit) + 1,
        },
        _ => Token::LITERAL,
    }
}

/// Last length of each prefix symbol.
const LENGTH_ENDS: [usize; 24] = {
    let mut ends = [0; 24];
    let mut length = 1;
    while length <= MAX_LENGTH {
        ends[prefix(length as u32).0] = length;
        length += 1;
    }
    ends
};

/// How hard the optimal parse looks for copies.
#[derive(Clone, Copy)]
pub(super) struct Search {
    /// Places with the same start to compare at each pixel.
    pub depth: usize,
    /// Length from which a copy is good enough to stop looking.
    pub nice: usize,
}

/// Pixels parsed independently of the ones after them. Fixed, so that the result does not depend
/// on the number of threads.
const BAND: usize = 1 << 18;

/// The cheapest parse under the costs of `groups`.
pub(super) fn optimal(
    px: &[u32],
    width: usize,
    hits: &[u16],
    chains: &Chains,
    groups: &Groups,
    search: Search,
    workers: usize,
) -> Vec<Token> {
    let grid = Grid::new(width);
    let near: Vec<NearCosts> = (0..groups.count())
        .map(|g| NearCosts::new(&grid, groups.costs(g), groups.layout))
        .collect();
    let bands = threads::map(px.len().div_ceil(BAND), workers, |b| {
        let range = b * BAND..((b + 1) * BAND).min(px.len());
        parse_band(px, width, hits, chains, groups, &grid, &near, search, range)
    });
    bands.concat()
}

/// The nearby cells from cheapest to most expensive for one group, with their costs.
struct NearCosts {
    order: Vec<(u8, u16)>,
}

impl NearCosts {
    fn new(grid: &Grid, costs: &[u16], layout: Layout) -> Self {
        let mut order: Vec<(u8, u16)> = (0..GRID)
            .filter(|&c| grid.code[c] > 0)
            .map(|c| {
                (
                    c as u8,
                    distance_cost(costs, layout, u32::from(grid.code[c])) as u16,
                )
            })
            .collect();
        order.sort_unstable_by_key(|&(c, cost)| (cost, grid.code[usize::from(c)]));
        Self { order }
    }
}

#[inline]
fn distance_cost(costs: &[u16], layout: Layout, code: u32) -> u32 {
    let (symbol, extra, _) = prefix(code);
    u32::from(costs[layout.distance() + symbol]) + extra * 256
}

#[expect(clippy::too_many_arguments, reason = "one caller")]
fn parse_band(
    px: &[u32],
    width: usize,
    hits: &[u16],
    chains: &Chains,
    groups: &Groups,
    grid: &Grid,
    near: &[NearCosts],
    search: Search,
    range: std::ops::Range<usize>,
) -> Vec<Token> {
    let base = range.start;
    let n = range.len();
    // Cost from each pixel to the end, modulo 2^32: only differences between pixels at most a copy
    // apart are used, and those fit.
    let mut to_go = vec![0u32; n + 1];
    let mut choice = vec![Token::LITERAL; n];
    // Length of the match of each nearby cell, one pixel further on.
    let mut runs = [0u16; GRID];
    let mut far = (0usize, 0usize);
    let layout = groups.layout;
    let last_offset = 7 * width + 8;
    for i in range.clone().rev() {
        let p = px[i];
        let group = groups.at(i % width, i / width);
        let costs = groups.costs(group);
        let at = i - base;
        let after = to_go[at + 1];

        let token = single(hits, i);
        let [b, g, r, a] = p.to_le_bytes();
        let mut best = u32::from(costs[usize::from(g)])
            + u32::from(costs[layout.red() + usize::from(r)])
            + u32::from(costs[layout.blue() + usize::from(b)])
            + u32::from(costs[layout.alpha() + usize::from(a)]);
        if token.code > 0 {
            let cost = u32::from(costs[Layout::CACHE + token.code as usize - 1]);
            if cost < best {
                best = cost;
                choice[at] = token;
            }
        }

        // Nearby copies.
        let longest = if i >= last_offset && width >= 16 {
            let mut longest = 0;
            for (row, runs) in runs.chunks_exact_mut(16).enumerate() {
                let start = i - row * width - 8;
                let above: &[u32; 16] = match px.get(start..start + 16) {
                    Some(s) => s.try_into().expect("16 pixels"),
                    None => {
                        // Only row 0 reaches past the end, with cells that are not used.
                        for (k, run) in runs.iter_mut().enumerate() {
                            let same = px.get(start + k) == Some(&p) && k < 8;
                            *run = if same {
                                (*run + 1).min(MAX_LENGTH as u16)
                            } else {
                                0
                            };
                            longest = longest.max(*run);
                        }
                        continue;
                    }
                };
                let mut top = 0;
                for (run, &q) in runs.iter_mut().zip(above) {
                    let keep = 0u16.wrapping_sub(u16::from(q == p));
                    *run = (*run + 1).min(MAX_LENGTH as u16) & keep;
                    top = top.max(*run);
                }
                if row == 0 {
                    // The pixel itself and the ones after it are no sources.
                    runs[8..].fill(0);
                    top = runs[..8].iter().copied().max().unwrap_or(0);
                }
                longest = longest.max(top);
            }
            longest
        } else {
            let mut longest = 0;
            for (run, &d) in runs.iter_mut().zip(&grid.distance) {
                let same = d > 0 && d <= i && px[i - d] == p;
                *run = if same {
                    (*run + 1).min(MAX_LENGTH as u16)
                } else {
                    0
                };
                longest = longest.max(*run);
            }
            longest
        };
        let limit = (n - at).min(MAX_LENGTH);
        // Tries the copies of up to `length` pixels but more than `done`.
        let mut consider = |code: u32, price: u32, length: usize, done: usize| {
            let mut symbol = prefix(length as u32).0;
            let mut l = length;
            loop {
                let cost = price + u32::from(costs[256 + symbol]) + prefix(l as u32).1 * 256;
                let total = cost.wrapping_add(to_go[at + l].wrapping_sub(after));
                if (total as i32) < best as i32 {
                    best = total;
                    choice[at] = Token {
                        length: l as u16,
                        code,
                    };
                }
                if symbol == 0 {
                    break;
                }
                symbol -= 1;
                l = LENGTH_ENDS[symbol];
                if l <= done {
                    break;
                }
            }
        };
        let longest = usize::from(longest);
        let mut done = 0;
        if longest > 0 {
            for &(cell, price) in &near[group].order {
                let length = usize::from(runs[usize::from(cell)]);
                if length > done {
                    let code = u32::from(grid.code[usize::from(cell)]);
                    consider(code, u32::from(price), length, done);
                    done = length;
                    if done == longest {
                        break;
                    }
                }
            }
        }

        // Copies from farther away.
        if longest < search.nice.min(limit) {
            let mut farthest = done;
            let mut kept = (0, 0);
            if far.0 > 0 && far.0 <= i && px[i - far.0] == p {
                kept = (far.0, (far.1 + 1).min(limit));
            }
            let mut candidate = chains.previous[i];
            for _ in 0..search.depth {
                if candidate == NO_POSITION {
                    break;
                }
                let from = candidate as usize;
                let distance = i - from;
                if distance > MAX_DISTANCE || farthest >= limit {
                    break;
                }
                if kept.1 > farthest && distance >= kept.0 {
                    let code = (kept.0 + NEAR_CODES) as u32;
                    consider(code, distance_cost(costs, layout, code), kept.1, farthest);
                    farthest = kept.1;
                    far = kept;
                    if farthest >= limit {
                        break;
                    }
                }
                if px[from + farthest] == px[i + farthest] && px[from] == p {
                    let length = common(px, from, i, limit);
                    if length > farthest {
                        let code = (distance + NEAR_CODES) as u32;
                        consider(code, distance_cost(costs, layout, code), length, farthest);
                        farthest = length;
                        far = (distance, length);
                        if length >= search.nice {
                            break;
                        }
                    }
                }
                candidate = chains.previous[from];
            }
            if kept.1 > farthest {
                let code = (kept.0 + NEAR_CODES) as u32;
                consider(code, distance_cost(costs, layout, code), kept.1, farthest);
                farthest = kept.1;
                far = kept;
            }
            if farthest == done {
                far = (0, 0);
            }
        } else {
            far = (0, 0);
        }
        to_go[at] = after.wrapping_add(best);
    }
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < n {
        tokens.push(choice[i]);
        i += choice[i].pixels();
    }
    tokens
}

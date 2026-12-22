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
    pub(super) const LITERAL: Self = Self { length: 0, code: 0 };

    /// A pixel found in the colour cache.
    #[inline]
    pub(super) fn cached(index: u16) -> Self {
        Self {
            length: 0,
            code: u32::from(index) + 1,
        }
    }

    /// Number of pixels coded.
    #[inline]
    pub(super) fn pixels(self) -> usize {
        usize::from(self.length).max(1)
    }
}

/// A position in an image, moved forward without divisions.
#[derive(Clone, Copy, Default)]
pub(super) struct Place {
    pub index: usize,
    pub x: usize,
    pub y: usize,
}

impl Place {
    #[inline]
    pub(super) fn advance(&mut self, pixels: usize, width: usize) {
        self.index += pixels;
        self.x += pixels;
        if self.x >= width {
            if self.x < 2 * width {
                self.y += 1;
                self.x -= width;
            } else {
                self.y += self.x / width;
                self.x %= width;
            }
        }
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

/// First code after those of each distance symbol that nearby pixels use.
const NEAR_ENDS: [usize; 14] = [1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 120];

/// The nearby positions of an image of some width.
struct Near {
    /// Distance of each code, from code 1.
    distances: [usize; NEAR_CODES],
    /// Code by rows above and pixels to the left, from 7 to the right on; zero for none.
    codes: [[u8; 16]; 8],
    width: usize,
}

/// A distance longer than any image.
const NOWHERE: usize = usize::MAX / 2;

impl Near {
    fn new(width: usize) -> Self {
        let mut near = Self {
            distances: [NOWHERE; NEAR_CODES],
            codes: [[0; 16]; 8],
            width,
        };
        for (i, &(left, up)) in NEAR.iter().enumerate() {
            let distance = isize::from(left) + isize::from(up) * width as isize;
            if distance >= 1 {
                near.distances[i] = distance as usize;
                near.codes[up as usize][(left + 7) as usize] = i as u8 + 1;
            }
        }
        near
    }

    /// The code of a distance: the shortest nearby one, or the plain distance.
    fn code_of(&self, distance: usize) -> u32 {
        let code = if self.width < 16 {
            // Several nearby positions may be the same pixel.
            let first = self.distances.iter().position(|&d| d == distance);
            first.map_or(0, |i| i + 1)
        } else {
            let up = (distance + 7) / self.width;
            let left = distance + 7 - up * self.width;
            if up < 8 && left < 16 {
                usize::from(self.codes[up][left])
            } else {
                0
            }
        };
        if code > 0 {
            code as u32
        } else {
            (distance + NEAR_CODES) as u32
        }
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

/// For each pixel, the last places before it that start alike.
pub(super) struct Chains {
    /// The same two pixels, or run of one colour.
    short: Vec<u32>,
    /// The same eight pixels.
    long: Vec<u32>,
}

const NO_POSITION: u32 = u32::MAX;

/// Links each position to the last one with the same hash.
fn link(hashes: impl Iterator<Item = u32>, pixels: usize) -> Vec<u32> {
    let bits = (usize::BITS - pixels.leading_zeros()).clamp(8, 18);
    let mut last = vec![NO_POSITION; 1 << bits];
    hashes
        .zip(0..)
        .map(|(hash, i)| std::mem::replace(&mut last[(hash >> (32 - bits)) as usize], i))
        .collect()
}

#[inline]
const fn mix(a: u32, b: u32) -> u32 {
    a.wrapping_mul(0x9e37_79b1)
        .rotate_left(15)
        .wrapping_add(b)
        .wrapping_mul(0x85eb_ca77)
}

impl Chains {
    /// `with_short` is whether to link the places with the same two pixels: [`greedy`] does without.
    pub(super) fn new(px: &[u32], with_short: bool) -> Self {
        let mut run_end = 0;
        let short = (0..px.len()).map(|i| {
            let (p, q) = (px[i], px.get(i + 1).copied().unwrap_or(0));
            // Inside a run of one colour, only places with as much of the run left are of use.
            let key = if p == q {
                if run_end <= i {
                    run_end = i + px[i..].iter().take_while(|&&r| r == p).count();
                }
                ((run_end - i) as u32).min(MAX_LENGTH as u32)
            } else {
                q ^ 0x8000_0000
            };
            mix(p, key)
        });
        let short = if with_short {
            link(short, px.len())
        } else {
            Vec::new()
        };
        // Hashes of 2, 4, then 8 pixels, each from two of half the length.
        let mut hashes = px.to_vec();
        for half in [1, 2, 4] {
            for i in 0..px.len().saturating_sub(half) {
                hashes[i] = mix(hashes[i], hashes[i + half]);
            }
        }
        let long = link(hashes.into_iter(), px.len());
        Self { short, long }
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
const GREEDY_MIN: usize = 6;

/// A quick parse: the longest copy among the pixel to the left, the one above and the last place
/// that began alike, which must be at least `far_min` long. With `diagonals`, also the pixels next to
/// the one above.
pub(super) fn greedy(
    px: &[u32],
    width: usize,
    chains: Option<&Chains>,
    far_min: usize,
    diagonals: bool,
) -> Vec<Token> {
    let near = Near::new(width);
    let around = [1, width, width + 1, width.max(2) - 1].map(|d| (d, near.code_of(d)));
    let around = &around[..if diagonals { 4 } else { 2 }];
    // Growing would copy it, at the time when the most memory is in use.
    let mut tokens = Vec::with_capacity(px.len());
    let mut i = 0;
    while i < px.len() {
        let limit = (px.len() - i).min(MAX_LENGTH);
        let mut best = (0, 0);
        for &(distance, code) in around {
            if i >= distance && px[i] == px[i - distance] {
                let length = common(px, i - distance, i, limit);
                if length > best.0 {
                    best = (length, code);
                }
            }
        }
        if let Some(chains) = chains
            && best.0 < 32
        {
            let at = chains.long[i] as usize;
            if at < i && i - at <= MAX_DISTANCE && px[at] == px[i] {
                let length = common(px, at, i, limit);
                // A plain distance costs more than a nearby one.
                if length > best.0 + 1 && length >= far_min {
                    best = (length, near.code_of(i - at));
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
            tokens.push(Token::LITERAL);
            i += 1;
        }
    }
    tokens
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

/// Length of a copy that is not worth cutting much.
const LONG: usize = 32;

/// How hard the optimal parse looks for copies.
#[derive(Clone, Copy)]
pub(super) struct Search {
    /// Nearby distance codes to compare at each pixel: one of `NEAR_ENDS`, or none.
    pub near: usize,
    /// Places with the same two pixels to compare at each pixel, then with the same eight.
    pub depth: usize,
    pub long_depth: usize,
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
    let near = Near::new(width);
    // For each group, the symbols of nearby distances from the cheapest, and their costs.
    let classes = NEAR_ENDS.iter().filter(|&&end| end <= search.near).count();
    let prices: Vec<Vec<(usize, u32)>> = (0..groups.count())
        .map(|g| {
            let cost = |c| distance_cost(groups.costs(g), groups.layout, NEAR_ENDS[c] as u32);
            let mut order: Vec<_> = (0..classes).map(|c| (c, cost(c))).collect();
            order.sort_by_key(|o| o.1);
            order
        })
        .collect();
    let bands = threads::map(px.len().div_ceil(BAND), workers, |b| {
        let range = b * BAND..((b + 1) * BAND).min(px.len());
        parse_band(
            px, width, hits, chains, groups, &near, &prices, search, range,
        )
    });
    let mut tokens = Vec::with_capacity(bands.iter().map(Vec::len).sum());
    // Frees each band once copied.
    for band in bands {
        tokens.extend(band);
    }
    tokens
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
    near: &Near,
    prices: &[Vec<(usize, u32)>],
    search: Search,
    range: std::ops::Range<usize>,
) -> Vec<Token> {
    let base = range.start;
    let n = range.len();
    // Cost from each pixel to the end, modulo 2^32: only differences between pixels at most a copy
    // apart are used, and those fit.
    let mut to_go = vec![0u32; n + 1];
    let mut choice = vec![Token::LITERAL; n];
    // Length of the match at each nearby distance, one pixel further on.
    let mut runs = [0u16; NEAR_CODES];
    let classes = prices[0].len();
    let mut far = (0usize, 0usize);
    let layout = groups.layout;
    let (mut x, mut y) = (range.end % width, range.end / width);
    for i in range.clone().rev() {
        if x == 0 {
            (x, y) = (width, y - 1);
        }
        x -= 1;
        let p = px[i];
        let group = groups.at(x, y);
        let costs = groups.costs(group);
        let at = i - base;
        let after = to_go[at + 1];

        // Nearby copies: the longest for each distance symbol.
        let mut tops = [0u16; NEAR_ENDS.len()];
        let mut longest = 0;
        let mut first = 0;
        for (top, &end) in tops[..classes].iter_mut().zip(&NEAR_ENDS) {
            for (run, &d) in runs[first..end].iter_mut().zip(&near.distances[first..end]) {
                let same = px.get(i.wrapping_sub(d)) == Some(&p);
                *run = if same {
                    (*run + 1).min(MAX_LENGTH as u16)
                } else {
                    0
                };
                *top = (*top).max(*run);
            }
            longest = longest.max(*top);
            first = end;
        }
        // Inside a long nearby copy, one pixel more of it is hard to beat.
        let next = choice.get(at + 1).copied().unwrap_or(Token::LITERAL);
        let more = (usize::from(next.length) + 1).min(MAX_LENGTH);
        if more > 4 * search.nice
            && usize::from(longest) <= more
            && runs
                .get((next.code as usize).wrapping_sub(1))
                .is_some_and(|&run| usize::from(run) == more)
        {
            let (symbol, extra, _) = prefix(more as u32);
            let cost = distance_cost(costs, layout, next.code) + u32::from(costs[256 + symbol]);
            to_go[at] = to_go[at + more].wrapping_add(cost + extra * 256);
            choice[at] = Token {
                length: more as u16,
                code: next.code,
            };
            far = (0, 0);
            continue;
        }
        let hit = hits.get(i).copied().unwrap_or(MISS);
        let [b, g, r, a] = p.to_le_bytes();
        let mut best = u32::from(costs[usize::from(g)])
            + u32::from(costs[layout.red() + usize::from(r)])
            + u32::from(costs[layout.blue() + usize::from(b)])
            + u32::from(costs[layout.alpha() + usize::from(a)]);
        if hit != MISS {
            let cost = u32::from(costs[Layout::CACHE + usize::from(hit)]);
            if cost < best {
                best = cost;
                choice[at] = Token::cached(hit);
            }
        }

        let limit = (n - at).min(MAX_LENGTH);
        // Tries the copies of up to `length` pixels but more than `done`.
        let mut consider = |code: u32, price: u32, length: usize, done: usize| {
            let mut symbol = prefix(length as u32).0;
            let mut l = length;
            // Of a long copy, only the longest cuts are of use.
            let lowest = if length >= LONG { symbol - 2 } else { 0 };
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
                if symbol == 0 || symbol < lowest {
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
            for &(class, price) in &prices[group] {
                let length = usize::from(tops[class]);
                if length > done {
                    let is_it = |&run: &u16| usize::from(run) == length;
                    let first = if class == 0 { 0 } else { NEAR_ENDS[class - 1] };
                    let code = first + runs[first..].iter().position(is_it).unwrap_or(0) + 1;
                    consider(code as u32, price, length, done);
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
            // The copy found for the next pixel, one longer.
            let kept = if far.0 > 0 && far.0 <= i && px[i - far.0] == p {
                (far.0, (far.1 + 1).min(limit))
            } else {
                (0, 0)
            };
            let mut found = |distance: usize, length: usize| {
                let code = near.code_of(distance);
                let price = distance_cost(costs, layout, code);
                consider(code, price, length, farthest);
                farthest = length;
                far = (distance, length);
                length >= search.nice.min(limit)
            };
            let mut longest = done;
            if kept.1 >= search.nice.min(limit) && kept.1 > longest {
                // Looking for a longer one at each pixel of a long copy would take forever.
                found(kept.0, kept.1);
                to_go[at] = after.wrapping_add(best);
                continue;
            }
            'search: for (chain, depth) in [
                (&chains.short, search.depth),
                (&chains.long, search.long_depth),
            ] {
                // A long copy from the next pixel is hard to beat.
                let depth = if kept.1 >= LONG {
                    depth.div_ceil(4)
                } else {
                    depth
                };
                let mut from = chain[i];
                for _ in 0..depth {
                    if from == NO_POSITION || i - from as usize > MAX_DISTANCE {
                        break;
                    }
                    let at = from as usize;
                    if px[at + longest] == px[i + longest] && px[at] == p {
                        let length = common(px, at, i, limit);
                        if length > longest {
                            longest = length;
                            if found(i - at, length) {
                                break 'search;
                            }
                        }
                    }
                    from = chain[at];
                }
                if kept.1 > longest {
                    longest = kept.1;
                    if found(kept.0, kept.1) {
                        break;
                    }
                }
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

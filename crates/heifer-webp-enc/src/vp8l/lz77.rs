//! Backward references, colour cache and the choice of a parse (RFC 9649 §3.6).

use super::cluster::{Groups, Layout};
use super::threads;
use std::ops::Range;

/// Longest copy.
pub(super) const MAX_LENGTH: usize = 4096;
/// Farthest copy: the format allows one pixel more, whose code a [`Token`] uses for single pixels.
const MAX_DISTANCE: usize = (1 << 20) - NEAR_CODES - 1;
/// Distance codes that stand for a position relative to the current pixel.
const NEAR_CODES: usize = 120;

/// What codes one or more pixels, as small as can be since photos take one for almost each pixel.
///
/// The high 20 bits are the distance code of a copy less one, and the others its length less one.
/// For a single pixel, all the high bits are set and the others are zero for a literal, else
/// 1 + the cache index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Token(u32);

impl Token {
    const SINGLE: u32 = 0xffff_f000;

    pub(super) const LITERAL: Self = Self(Self::SINGLE);

    /// A copy of 1 to [`MAX_LENGTH`] pixels.
    #[inline]
    pub(super) const fn copy(length: usize, code: u32) -> Self {
        Self((code - 1) << 12 | (length as u32 - 1))
    }

    /// A pixel found in the colour cache.
    #[inline]
    pub(super) fn cached(index: u16) -> Self {
        Self(Self::SINGLE | (u32::from(index) + 1))
    }

    /// Pixels copied; zero for a single coded pixel.
    #[inline]
    pub(super) const fn length(self) -> usize {
        if self.0 >= Self::SINGLE {
            0
        } else {
            (self.0 & 0xfff) as usize + 1
        }
    }

    /// Distance code of a copy. For a single pixel, zero for a literal, else 1 + the cache index.
    #[inline]
    pub(super) const fn code(self) -> u32 {
        if self.0 >= Self::SINGLE {
            self.0 & 0xfff
        } else {
            (self.0 >> 12) + 1
        }
    }

    /// Number of pixels coded.
    #[inline]
    pub(super) const fn pixels(self) -> usize {
        if self.0 >= Self::SINGLE {
            1
        } else {
            (self.0 & 0xfff) as usize + 1
        }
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

/// The colours of a cache as the pixels go by. Copied pixels enter it too, so that its content does
/// not depend on the parse.
pub(super) struct Cache {
    bits: u32,
    colours: Vec<u32>,
}

impl Cache {
    pub(super) fn new(bits: u32) -> Self {
        let colours = vec![0; if bits == 0 { 0 } else { 1 << bits }];
        Self { bits, colours }
    }

    /// The index of the next pixel when the cache holds it, or [`MISS`].
    #[inline]
    pub(super) fn look_up(&mut self, p: u32) -> u16 {
        if self.bits == 0 {
            return MISS;
        }
        let i = cache_index(p, self.bits);
        if std::mem::replace(&mut self.colours[i], p) == p {
            i as u16
        } else {
            MISS
        }
    }
}

const NO_POSITION: u32 = u32::MAX;

/// The last place of each hash.
struct Last {
    bits: u32,
    places: Vec<u32>,
}

impl Last {
    fn new(pixels: usize) -> Self {
        let bits = (usize::BITS - pixels.leading_zeros()).clamp(8, 18);
        Self {
            bits,
            places: vec![NO_POSITION; 1 << bits],
        }
    }

    /// The last place with the same hash as this one, which takes its place.
    #[inline]
    fn replace(&mut self, hash: u32, at: usize) -> u32 {
        let i = (hash >> (32 - self.bits)) as usize;
        std::mem::replace(&mut self.places[i], at as u32)
    }
}

#[inline]
const fn mix(a: u32, b: u32) -> u32 {
    a.wrapping_mul(0x9e37_79b1)
        .rotate_left(15)
        .wrapping_add(b)
        .wrapping_mul(0x85eb_ca77)
}

/// Hashes of the pixels from each place on, less than [`HASHED`] of them.
fn hash_block(px: &[u32], start: usize, hashes: &mut Vec<u32>) {
    let pixels = (px.len() - start).min(HASHED);
    hashes.clear();
    hashes.extend_from_slice(&px[start..(start + pixels + 7).min(px.len())]);
    // Of 2, 4, then 8 pixels, each from two of half the length.
    for half in [1, 2, 4] {
        for i in 0..hashes.len().saturating_sub(half) {
            hashes[i] = mix(hashes[i], hashes[i + half]);
        }
    }
    hashes.truncate(pixels);
}

const HASHED: usize = 1 << 12;

/// For each pixel of a part of an image, the last places before it that start alike.
struct Chains {
    /// Pixels before that part.
    start: usize,
    /// The same two pixels, or run of one colour.
    short: Vec<u32>,
    /// The same eight pixels.
    long: Vec<u32>,
}

impl Chains {
    fn new(px: &[u32], range: Range<usize>, workers: usize) -> Self {
        let mut links = threads::map(2, workers, |long| {
            let mut last = Last::new(range.len());
            let mut links = Vec::with_capacity(range.len());
            if long == 1 {
                let mut hashes = Vec::new();
                for start in range.clone().step_by(HASHED) {
                    hash_block(px, start, &mut hashes);
                    let places = (start..range.end).zip(&hashes);
                    links.extend(places.map(|(i, &hash)| last.replace(hash, i)));
                }
                return links;
            }
            let mut run_end = 0;
            links.extend(range.clone().map(|i| {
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
                last.replace(mix(p, key), i)
            }));
            links
        });
        let long = links.pop().unwrap_or_default();
        Self {
            start: range.start,
            short: links.pop().unwrap_or_default(),
            long,
        }
    }
}

/// Pixels in common from positions `a < b`, at most `limit`.
#[inline]
fn common(px: &[u32], a: usize, b: usize, limit: usize) -> usize {
    let (a, b) = (&px[a..a + limit], &px[b..b + limit]);
    // Eight at a time takes a fraction of the time on long copies.
    let (eights, _) = a.as_chunks::<8>();
    let same = eights.iter().zip(b.as_chunks::<8>().0);
    let start = 8 * same.take_while(|(x, y)| x == y).count();
    let rest = a[start..].iter().zip(&b[start..]);
    start + rest.take_while(|(x, y)| x == y).count()
}

/// Shortest copy the greedy parse makes.
const GREEDY_MIN: usize = 6;

/// A quick parse: the longest copy among the pixel to the left, the one above and the last place
/// that began alike, which must be at least `far_min` long. With `diagonals`, also the pixels next to
/// the one above.
pub(super) fn greedy(px: &[u32], width: usize, far_min: usize, diagonals: bool) -> Vec<Token> {
    let near = Near::new(width);
    let around = [1, width, width + 1, width.max(2) - 1].map(|d| (d, near.code_of(d)));
    let around = &around[..if diagonals { 4 } else { 2 }];
    // Growing would copy it, at the time when the most memory is in use.
    let mut tokens = Vec::with_capacity(px.len());
    let mut last = Last::new(px.len());
    let mut hashes = Vec::new();
    // The last place that starts like each: the caller asks for all of them in turn.
    let mut alike = |i: usize| {
        if i % HASHED == 0 {
            hash_block(px, i, &mut hashes);
        }
        last.replace(hashes[i % HASHED], i) as usize
    };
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
        let at = alike(i);
        if best.0 < 32 {
            if at < i && i - at <= MAX_DISTANCE && px[at] == px[i] {
                let length = common(px, at, i, limit);
                // A plain distance costs more than a nearby one.
                if length > best.0 + 1 && length >= far_min {
                    best = (length, near.code_of(i - at));
                }
            }
        }
        if best.0 >= GREEDY_MIN {
            tokens.push(Token::copy(best.0, best.1));
            (i + 1..i + best.0).for_each(|i| {
                alike(i);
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
    /// Length of a copy over which others from afar are only looked for at its end.
    pub goes_on: usize,
}

/// Length of a nearby copy from which no others are looked for.
const SETTLED: usize = 256;

/// Pixels parsed independently of the ones after them. Fixed, so that the result does not depend
/// on the number of threads.
const BAND: usize = 1 << 18;

/// Pixels to link at a time: a whole number of bands, enough to keep the threads busy.
const WINDOW: usize = 8 * BAND;

/// What several parses of a small image have in common.
#[derive(Default)]
pub(super) struct Links(Option<Chains>);

/// The cheapest parse under the costs of `groups`.
pub(super) fn optimal(
    px: &[u32],
    width: usize,
    links: &mut Links,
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
    let mut cache = Cache::new(groups.layout.cache_bits);
    // Growing would copy it.
    let mut tokens = Vec::with_capacity(px.len());
    for start in (0..px.len()).step_by(WINDOW) {
        let end = (start + WINDOW).min(px.len());
        if links.0.as_ref().is_none_or(|_| px.len() > WINDOW) {
            links.0 = None;
            links.0 = Some(Chains::new(
                px,
                start.saturating_sub(MAX_DISTANCE)..end,
                workers,
            ));
        }
        let Some(chains) = &links.0 else { break };
        let hits: Vec<u16> = px[start..end].iter().map(|&p| cache.look_up(p)).collect();
        let bands = threads::map((end - start).div_ceil(BAND), workers, |b| {
            let first = b * BAND;
            let hits = &hits[first..(first + BAND).min(hits.len())];
            parse_band(
                px,
                width,
                hits,
                chains,
                groups,
                &near,
                &prices,
                search,
                start + first,
            )
        });
        tokens.extend(bands.into_iter().flatten());
    }
    tokens
}

#[inline]
fn distance_cost(costs: &[u16], layout: Layout, code: u32) -> u32 {
    let (symbol, extra, _) = prefix(code);
    u32::from(costs[layout.distance() + symbol]) + extra * 256
}

/// Which pixels of a block are the same as those at the nearby distances: a bit for each distance.
/// Whole blocks take much less time than a pixel after the other.
struct Same<'a> {
    distances: &'a [usize],
    start: usize,
    masks: Vec<[u8; SAME_BLOCK]>,
}

const SAME_BLOCK: usize = 256;

impl<'a> Same<'a> {
    fn new(near: &'a Near, count: usize) -> Self {
        Self {
            distances: &near.distances[..count],
            start: usize::MAX,
            masks: vec![[0; SAME_BLOCK]; count.div_ceil(8)],
        }
    }

    /// Moves the lengths of the matches from pixel `i + 1` to pixel `i`, and returns the longest.
    /// Pixels are asked for backwards, down to `base`.
    #[inline]
    fn extend(&mut self, px: &[u32], base: usize, i: usize, runs: &mut [[u16; 8]]) -> u16 {
        if i < self.start {
            self.compare(px, (i + 1).saturating_sub(SAME_BLOCK).max(base), i + 1);
        }
        let mut longest = 0;
        for (runs, masks) in runs.iter_mut().zip(&self.masks) {
            let mask = masks[i - self.start];
            if mask == 0 {
                *runs = [0; 8];
                continue;
            }
            for (bit, run) in runs.iter_mut().enumerate() {
                let longer = (*run + 1).min(MAX_LENGTH as u16);
                *run = if mask & (1 << bit) != 0 { longer } else { 0 };
                longest = longest.max(*run);
            }
        }
        longest
    }

    fn compare(&mut self, px: &[u32], start: usize, end: usize) {
        self.start = start;
        for (masks, distances) in self.masks.iter_mut().zip(self.distances.chunks(8)) {
            masks.fill(0);
            for (bit, &d) in distances.iter().enumerate() {
                let first = start.max(d);
                if first < end {
                    let pairs = px[first..end].iter().zip(&px[first - d..end - d]);
                    for (mask, (a, b)) in masks[first - start..].iter_mut().zip(pairs) {
                        *mask |= u8::from(a == b) << bit;
                    }
                }
            }
        }
    }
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
    base: usize,
) -> Vec<Token> {
    let n = hits.len();
    let range = base..base + n;
    // Cost from each pixel to the end, modulo 2^32: only differences between pixels at most a copy
    // apart are used, and those fit.
    let mut to_go = vec![0u32; n + 1];
    let mut choice = vec![Token::LITERAL; n];
    // Length of the match at each nearby distance, one pixel further on.
    let mut runs = [[0u16; 8]; NEAR_CODES / 8];
    let mut same = Same::new(near, search.near);
    let mut far = (0usize, 0usize);
    let layout = groups.layout;
    let (mut x, mut y) = (range.end % width, range.end / width);
    let mut i = range.end;
    while i > base {
        i -= 1;
        if x == 0 {
            (x, y) = (width, y - 1);
        }
        x -= 1;
        let p = px[i];
        let group = groups.at(x, y);
        let costs = groups.costs(group);
        let at = i - base;
        let after = to_go[at + 1];

        // Nearby copies.
        let longest = usize::from(same.extend(px, base, i, &mut runs));
        // Inside a long nearby copy, one pixel more of it is hard to beat.
        let next = choice.get(at + 1).copied().unwrap_or(Token::LITERAL);
        let mut more = (next.length() + 1).min(MAX_LENGTH);
        if more > SETTLED
            && longest <= more
            && runs
                .as_flattened()
                .get((next.code() as usize).wrapping_sub(1))
                .is_some_and(|&run| usize::from(run) == more)
        {
            // While it goes on, no other nearby copy can become longer.
            let distance = near.distances[next.code() as usize - 1];
            let last = i;
            loop {
                let costs = groups.costs(groups.at(x, y));
                let (symbol, extra, _) = prefix(more as u32);
                let cost =
                    distance_cost(costs, layout, next.code()) + u32::from(costs[256 + symbol]);
                let at = i - base;
                to_go[at] = to_go[at + more].wrapping_add(cost + extra * 256);
                choice[at] = Token::copy(more, next.code());
                if at == 0 || i <= distance || px[i - 1 - distance] != px[i - 1] {
                    break;
                }
                i -= 1;
                if x == 0 {
                    (x, y) = (width, y - 1);
                }
                x -= 1;
                more = (more + 1).min(MAX_LENGTH);
            }
            let passed = last - i;
            let runs = runs.as_flattened_mut()[..search.near].iter_mut();
            for (run, &d) in runs.zip(&near.distances) {
                if passed > 0 {
                    let same = if d <= i {
                        common(px, i - d, i, passed)
                    } else {
                        0
                    };
                    let before = if same == passed { usize::from(*run) } else { 0 };
                    *run = (same + before).min(MAX_LENGTH) as u16;
                }
            }
            far = (0, 0);
            continue;
        }
        let hit = hits[at];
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
                    choice[at] = Token::copy(l, code);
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
        let mut done = 0;
        if longest > 0 {
            let runs = runs.as_flattened();
            for &(class, price) in &prices[group] {
                // The longest for each distance symbol.
                let first = if class == 0 { 0 } else { NEAR_ENDS[class - 1] };
                let runs = &runs[first..NEAR_ENDS[class]];
                let length = usize::from(runs.iter().copied().max().unwrap_or(0));
                if length > done {
                    let is_it = |&run: &u16| usize::from(run) == length;
                    let code = first + runs.iter().position(is_it).unwrap_or(0) + 1;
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
            // The copy of the next pixel goes on: another would mostly have been found there.
            if more > search.goes_on && longest.max(kept.1) >= more {
                if kept.1 > longest {
                    found(kept.0, kept.1);
                } else {
                    far = kept;
                }
                to_go[at] = after.wrapping_add(best);
                continue;
            }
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
                let mut from = chain[i - chains.start];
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
                    from = chain[at - chains.start];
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_hold_what_the_format_allows() {
        let farthest = (MAX_DISTANCE + NEAR_CODES) as u32;
        for (length, code) in [
            (1, 1),
            (MAX_LENGTH, farthest),
            (1, farthest),
            (MAX_LENGTH, 1),
        ] {
            let token = Token::copy(length, code);
            assert_eq!((token.length(), token.code()), (length, code));
            assert_eq!(token.pixels(), length);
        }
        for (token, code) in [(Token::LITERAL, 0), (Token::cached(2047), 2048)] {
            assert_eq!((token.length(), token.code(), token.pixels()), (0, code, 1));
        }
    }

    #[test]
    fn copies_repeat_what_is_there() {
        // Rows of earlier rows, each with a few pixels changed.
        let (width, rows) = (90, 120);
        let mut seed = 5u32;
        let mut random = |n: usize| {
            seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(1);
            (seed >> 16) as usize % n
        };
        let mut px: Vec<u32> = (0..width).map(|x| x as u32 / 20).collect();
        for y in 1..rows {
            let from = random(y) * width;
            px.extend_from_within(from..from + width);
            for _ in 0..random(3) {
                px[y * width + random(width)] = random(4) as u32;
            }
        }
        let layout = Layout { cache_bits: 0 };
        let groups = Groups::single(layout, width, rows, &vec![1; layout.symbols()]);
        let search = Search {
            near: 12,
            depth: 8,
            long_depth: 4,
            nice: 1024,
            goes_on: 16,
        };
        let distances = Near::new(width).distances;
        let mut i = 0;
        for t in optimal(&px, width, &mut Links::default(), &groups, search, 1) {
            if t.length() > 0 {
                let code = t.code() as usize;
                let distance = distances
                    .get(code - 1)
                    .copied()
                    .unwrap_or(code.saturating_sub(NEAR_CODES));
                let (from, to) = (i - distance, i + t.length());
                assert_eq!(px[i..to], px[from..from + t.length()], "at {i}: {t:?}");
            }
            i += t.pixels();
        }
        assert_eq!(i, px.len());
    }

    #[test]
    fn parses_of_several_windows_cover_the_image() {
        // Noise that comes back after 700 rows, so that copies reach into the window before.
        let (width, rows) = (1000, WINDOW / 1000 + 500);
        let mut seed = 5u32;
        let mut px: Vec<u32> = Vec::new();
        for i in 0..width * rows {
            seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(1);
            px.push(if i < 700 * width {
                seed >> 8
            } else {
                px[i - 700 * width]
            });
        }
        let layout = Layout { cache_bits: 4 };
        let counts = vec![1; layout.symbols()];
        let groups = Groups::single(layout, width, rows, &counts);
        let search = Search {
            near: 0,
            depth: 1,
            long_depth: 1,
            nice: 64,
            goes_on: 16,
        };
        let parse = |workers| optimal(&px, width, &mut Links::default(), &groups, search, workers);
        let tokens = parse(4);
        assert_eq!(tokens, parse(1));
        assert_eq!(tokens.iter().map(|t| t.pixels()).sum::<usize>(), px.len());
        let copied = tokens.iter().filter(|t| t.length() > 0);
        let copied: usize = copied.map(|t| t.pixels()).sum();
        assert!(copied > px.len() - 701 * width, "{copied}");
        let mut i = 0;
        for t in &tokens {
            if t.length() > 0 {
                let distance = t.code() as usize - NEAR_CODES;
                assert_eq!(px[i..i + t.pixels()], px[i - distance..][..t.pixels()]);
            }
            i += t.pixels();
        }
    }
}

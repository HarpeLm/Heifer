//! An entropy-coded image: the parse, the prefix codes and the symbols (RFC 9649 §3.7).

use super::bits::{BitWriter, Bits};
use super::cluster::{
    Clustering, Effort, Groups, Layout, cluster, histogram, regroup, single_group, symbol_costs,
    total_bits,
};
use super::lz77::{self, Chains, MISS, Place, Search, Token, prefix};
use super::prefix::{Code, write_code};
use super::threads;
use super::transform::tiles;

/// Settings for one image.
#[derive(Clone, Copy)]
pub(super) struct Coding {
    /// Smallest and largest colour cache to consider; 0 is none.
    pub cache_bits: (u32, u32),
    /// One in how many bands of rows decides the size of the colour cache.
    pub cache_sampling: usize,
    /// Rounds of optimal parsing after the greedy parse.
    pub passes: usize,
    /// Shortest copy from afar in the first parse. Residuals take few bits, so that short copies
    /// are a bad start.
    pub far_min: usize,
    /// Whether the first parse looks along the diagonals.
    pub diagonals: bool,
    /// Rounds that group the tiles from scratch, the others starting from the last groups.
    pub fresh: usize,
    pub search: Search,
    /// Tile size and effort of the groups of prefix codes; none for the images of the transforms,
    /// where the format has a single group.
    pub groups: Option<((u32, u32), Effort)>,
}

/// An image ready to be written.
pub(super) struct Parsed {
    tokens: Vec<Token>,
    pub groups: Groups,
    counts: Vec<Vec<u32>>,
}

/// Parses an image and groups its tiles.
pub(super) fn parse(px: &[u32], width: usize, coding: &Coding, workers: usize) -> Parsed {
    let mut chains = (coding.search.long_depth > 0).then(|| Chains::new(px, coding.passes > 0));
    let mut tokens = lz77::greedy(px, width, chains.as_ref(), coding.far_min, coding.diagonals);
    let (bits, mut hits, plain) = choose_cache(px, width, &mut tokens, coding, workers);
    let layout = Layout { cache_bits: bits };
    // Looks at all the tile sizes, or starts from the groups of the last parse.
    let group = |tokens: &[Token], from: Option<&Groups>| {
        let sizes = coding.groups.filter(|_| from.is_none_or(|g| g.count() > 1));
        let ((first, last), effort) = sizes?;
        let (first, last) = from.map_or((first, last), |g| (g.map.bits, g.map.bits));
        (first..=last)
            .map(|bits| cluster(px, width, tokens, layout, bits, effort, from, workers))
            .min_by(|a, b| a.bits.total_cmp(&b.bits))
    };
    let mut clustering = match plain {
        // The next parse, or a fast one, does with the groups that chose the cache.
        Some(groups) => regroup(px, width, &tokens, layout, groups),
        None => single_group(px, width, &tokens, layout),
    };
    let mut before = f32::MAX;
    for pass in 0..coding.passes {
        let Some(links) = &chains else { break };
        if pass == 0 {
            // Always replaced.
            tokens = Vec::new();
        }
        let old = &clustering.groups;
        let new = lz77::optimal(px, width, &hits, links, old, coding.search, workers);
        if pass + 1 == coding.passes {
            (chains, hits) = (None, Vec::new());
        }
        let from = (pass >= coding.fresh).then_some(old);
        let groups = group(&new, from).unwrap_or_else(|| single_group(px, width, &new, layout));
        let bits = groups.bits + extra_bits(&new) as f32;
        if bits < before {
            (tokens, clustering) = (new, groups);
        }
        // Later passes gain less.
        if bits > before * (1.0 - MIN_GAIN) {
            break;
        }
        before = bits;
    }
    let Clustering { groups, counts, .. } = clustering;
    Parsed {
        tokens,
        groups,
        counts,
    }
}

/// Chooses the size of the colour cache and the single pixels of a parse that use it. Returns the
/// size, the cache hits and the groups that the choice was based on.
fn choose_cache(
    px: &[u32],
    width: usize,
    tokens: &mut [Token],
    coding: &Coding,
    workers: usize,
) -> (u32, Vec<u16>, Option<Groups>) {
    if coding.cache_bits.1 == 0 {
        return (0, Vec::new(), None);
    }
    // Small residuals gain most: count each kind of tile apart.
    let plain = Layout { cache_bits: 0 };
    let height = px.len() / width;
    let groups = match coding.groups {
        Some(((bits, _), effort)) => {
            let effort = Effort {
                start: if coding.fresh == 0 { effort.start } else { 16 },
                rounds: if coding.fresh == 0 { effort.rounds } else { 1 },
            };
            cluster(px, width, tokens, plain, bits, effort, None, workers).groups
        }
        None => Groups::single(plain, width, height, &histogram(px, tokens, plain)),
    };
    // The sampled pixels, and for each that is not copied its place among them, its group and its
    // cost as a literal.
    let step = coding.cache_sampling;
    let band = width * SAMPLED_ROWS;
    let sample: Vec<u32> = px.chunks(band).step_by(step).flatten().copied().collect();
    let mut singles = Vec::new();
    let literal = |at: Place| {
        let group = groups.at(at.x, at.y);
        let costs = groups.costs(group);
        let mut cost = 0;
        plain.symbols_of(Token::LITERAL, px[at.index], |s| {
            cost += u32::from(costs[s])
        });
        (group, cost.min(u32::from(u16::MAX)) as u16)
    };
    let mut place = Place::default();
    for t in &*tokens {
        let rows = place.y / SAMPLED_ROWS;
        if t.length == 0 && rows % step == 0 {
            let (group, cost) = literal(place);
            // The bands left out are no longer above.
            let i = place.index - (rows - rows / step) * band;
            singles.push((i as u32, group as u16, cost));
        }
        place.advance(t.pixels(), width);
    }
    let (first, last) = coding.cache_bits;
    // Each looks up all the sampled pixels.
    let together = workers.min((1 << 28) / sample.len()).max(1);
    let trial = |bits: usize| {
        let layout = Layout {
            cache_bits: bits as u32,
        };
        let symbols = layout.symbols();
        let mut counts = vec![0; symbols * groups.count()];
        let mut index = IndexCosts {
            bits,
            hits: lz77::cache_hits(&sample, bits as u32),
            costs: Vec::new(),
        };
        // In each group, every hit or those worth it given the cost of their index, whichever is
        // smaller.
        let mut totals = vec![f32::MAX; groups.count()];
        for all in [true, false] {
            if bits == 0 && !all {
                break;
            }
            counts.fill(0);
            for &(i, group, cost) in &singles {
                let (i, group) = (i as usize, usize::from(group));
                let counts = &mut counts[group * symbols..][..symbols];
                let token = index.cheapest(i, group, cost);
                layout.symbols_of(token, sample[i], |s| counts[s] += 1);
            }
            index.costs.resize(groups.count() << bits, 0);
            let costs = index.costs.chunks_exact_mut(1 << bits);
            let groups = counts.chunks_exact(symbols).zip(costs).zip(&mut totals);
            for ((counts, costs), total) in groups {
                let new = total_bits(counts, layout);
                if new < *total {
                    *total = new;
                    symbol_costs(&counts[..layout.red()], Layout::CACHE, costs);
                } else {
                    costs.fill(0);
                }
            }
        }
        let total: f32 = totals.iter().sum();
        index.hits = Vec::new();
        (total, index)
    };
    // Some sizes, then those next to the best as long as they are better.
    let (first, last) = (first as usize, last as usize);
    let coarse: Vec<usize> = (first..=last).step_by(CACHE_STEP).collect();
    let trials = threads::map(coarse.len(), together, |i| trial(coarse[i]));
    let best = trials.into_iter().min_by(|a, b| a.0.total_cmp(&b.0));
    let best = best.map(|best| {
        let start = best.1.bits;
        [-1isize, 1].into_iter().fold(best, |mut best, step| {
            while best.1.bits == start || (best.1.bits > start) == (step > 0) {
                let next = best.1.bits.wrapping_add_signed(step);
                if !(first..=last).contains(&next) || coarse.contains(&next) {
                    break;
                }
                let new = trial(next);
                if new.0 >= best.0 {
                    break;
                }
                best = new;
            }
            best
        })
    });
    let Some((_, mut index)) = best.filter(|b| b.1.bits > 0) else {
        return (0, Vec::new(), Some(groups));
    };
    drop((sample, singles));
    index.hits = lz77::cache_hits(px, index.bits as u32);
    let mut place = Place::default();
    for t in tokens {
        if t.length == 0 {
            let (group, cost) = literal(place);
            *t = index.cheapest(place.index, group, cost);
        }
        place.advance(t.pixels(), width);
    }
    (index.bits as u32, index.hits, Some(groups))
}

/// Distance of the sizes of the colour cache that are tried first.
const CACHE_STEP: usize = 3;

/// Share of the size that a round of parsing must gain for another one to follow.
const MIN_GAIN: f32 = 0.0005;

/// Rows in each band of the sample that decides the size of the colour cache.
const SAMPLED_ROWS: usize = 16;

/// A colour cache size with the cost of each index.
struct IndexCosts {
    bits: usize,
    hits: Vec<u16>,
    /// By group, then index; none when not known yet.
    costs: Vec<u16>,
}

impl IndexCosts {
    /// The cheaper of a literal and a cache index for a pixel.
    #[inline]
    fn cheapest(&self, i: usize, group: usize, literal: u16) -> Token {
        let hit = self.hits.get(i).copied().unwrap_or(MISS);
        let place = (group << self.bits) + usize::from(hit);
        if hit == MISS || self.costs.get(place).is_some_and(|&cost| cost > literal) {
            Token::LITERAL
        } else {
            Token::cached(hit)
        }
    }
}

/// Estimated bits of an image after a quick parse, with one prefix code for all.
pub(super) fn estimate(px: &[u32], tokens: &[Token]) -> f32 {
    let layout = Layout { cache_bits: 0 };
    total_bits(&histogram(px, tokens, layout), layout) + extra_bits(tokens) as f32
}

/// Bits of the lengths and distances of copies that prefix codes do not hold.
fn extra_bits(tokens: &[Token]) -> u32 {
    let copies = tokens.iter().filter(|t| t.length > 0);
    copies
        .map(|t| prefix(u32::from(t.length)).1 + prefix(t.code).1)
        .sum()
}

/// Writes an image. `main` tells the image proper from those of the transforms.
pub(super) fn write(w: &mut BitWriter, px: &[u32], width: usize, parsed: &Parsed, main: bool) {
    let Parsed {
        tokens,
        groups,
        counts,
    } = parsed;
    let layout = groups.layout;
    w.put(u32::from(layout.cache_bits > 0), 1);
    if layout.cache_bits > 0 {
        w.put(layout.cache_bits, 4);
    }
    if main {
        w.put(u32::from(counts.len() > 1), 1);
        if counts.len() > 1 {
            w.put(groups.map.bits - 2, 3);
            let names: Vec<u32> = groups
                .map
                .tiles
                .iter()
                .map(|&g| 0xff00_0000 | u32::from(g) << 8)
                .collect();
            write_small(w, &names, tiles(width, groups.map.bits));
        }
    }
    let codes: Vec<[Code; 5]> = counts
        .iter()
        .map(|c| layout.alphabets().map(|r| write_code(w, &c[r])))
        .collect();
    let mut place = Place::default();
    for &token in tokens {
        let [green, red, blue, alpha, distance] = &codes[groups.at(place.x, place.y)];
        // At most 60 bits.
        let mut bits = Bits::default();
        if token.length > 0 {
            let (symbol, count, extra) = prefix(u32::from(token.length));
            green.put(&mut bits, 256 + symbol);
            bits.put(extra, count);
            let (symbol, count, extra) = prefix(token.code);
            distance.put(&mut bits, symbol);
            bits.put(extra, count);
        } else if token.code > 0 {
            green.put(&mut bits, Layout::CACHE + token.code as usize - 1);
        } else {
            let [b, g, r, a] = px[place.index].to_le_bytes().map(usize::from);
            green.put(&mut bits, g);
            red.put(&mut bits, r);
            blue.put(&mut bits, b);
            alpha.put(&mut bits, a);
        }
        w.put_all(bits);
        place.advance(token.pixels(), width);
    }
}

/// Writes one of the small images that describe tiles or a palette.
pub(super) fn write_small(w: &mut BitWriter, px: &[u32], width: usize) {
    let coding = Coding {
        cache_bits: (0, 0),
        cache_sampling: 1,
        passes: 2,
        fresh: 0,
        far_min: 8,
        diagonals: false,
        search: Search {
            near: 120,
            depth: 16,
            long_depth: 4,
            nice: 256,
        },
        groups: None,
    };
    write(w, px, width, &parse(px, width, &coding, 1), false);
}

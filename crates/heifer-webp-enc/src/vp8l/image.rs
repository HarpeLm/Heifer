//! An entropy-coded image: the parse, the prefix codes and the symbols (RFC 9649 §3.7).

use super::bits::BitWriter;
use super::cluster::{
    Clustering, Effort, Groups, Layout, cluster, histogram, single_group, symbol_costs, total_bits,
};
use super::lz77::{self, Chains, MISS, Search, Token, prefix};
use super::prefix::{Code, write_code};
use super::threads;
use super::transform::tiles;

/// Settings for one image.
#[derive(Clone, Copy)]
pub(super) struct Coding {
    /// Largest colour cache to consider.
    pub max_cache_bits: u32,
    /// Rounds of optimal parsing after the greedy parse.
    pub passes: usize,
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
    let chains = (coding.search.depth > 0).then(|| Chains::new(px));
    let mut tokens = lz77::greedy(px, width, chains.as_ref());
    let (bits, hits) = choose_cache(px, width, &mut tokens, coding, workers);
    let layout = Layout { cache_bits: bits };
    let group = |tokens: &[Token], sizes: (u32, u32)| match coding.groups {
        Some((_, effort)) => (sizes.0..=sizes.1)
            .map(|bits| cluster(px, width, tokens, layout, bits, effort, workers))
            .min_by(|a, b| a.bits.total_cmp(&b.bits))
            .unwrap_or_else(|| single_group(px, width, tokens, layout)),
        None => single_group(px, width, tokens, layout),
    };
    let mut sizes = coding.groups.map_or((0, 0), |g| g.0);
    let Clustering {
        mut groups,
        mut counts,
        ..
    } = group(&tokens, sizes);
    if let Some(chains) = &chains {
        for pass in 0..coding.passes {
            tokens = lz77::optimal(px, width, &hits, chains, &groups, coding.search, workers);
            if pass >= 1 {
                sizes = (
                    groups.map.bits.clamp(sizes.0, sizes.1),
                    groups.map.bits.clamp(sizes.0, sizes.1),
                );
            }
            Clustering { groups, counts, .. } = group(&tokens, sizes);
        }
    }
    Parsed {
        tokens,
        groups,
        counts,
    }
}

/// Chooses the size of the colour cache and the single pixels of a parse that use it. Returns the
/// size and the cache hits.
fn choose_cache(
    px: &[u32],
    width: usize,
    tokens: &mut [Token],
    coding: &Coding,
    workers: usize,
) -> (u32, Vec<u16>) {
    if coding.max_cache_bits == 0 {
        return (0, Vec::new());
    }
    // Small residuals gain most: count each kind of tile apart.
    let plain = Layout { cache_bits: 0 };
    let height = px.len() / width;
    let groups = match coding.groups {
        Some(((bits, _), _)) => {
            let effort = Effort {
                start: 16,
                rounds: 1,
            };
            cluster(px, width, tokens, plain, bits, effort, workers).groups
        }
        None => Groups::single(plain, width, height, &histogram(px, tokens, plain)),
    };
    // Cost as a literal, and group, of each pixel that is not copied.
    let mut singles = Vec::new();
    let mut i = 0;
    for t in &*tokens {
        if t.length == 0 {
            let group = groups.at(i % width, i / width);
            let costs = groups.costs(group);
            let mut cost = 0;
            plain.symbols_of(*t, px[i], |s| cost += u32::from(costs[s]));
            singles.push((i as u32, group as u16, cost.min(u32::from(u16::MAX)) as u16));
        }
        i += t.pixels();
    }
    let trials = threads::map(coding.max_cache_bits as usize + 1, workers, |bits| {
        let layout = Layout {
            cache_bits: bits as u32,
        };
        let hits = lz77::cache_hits(px, bits as u32);
        let symbols = layout.symbols();
        let mut counts = vec![0; symbols * groups.count()];
        // Every hit first, then those worth it given the cost of their index.
        let mut index_costs: Vec<u16> = Vec::new();
        for _ in 0..if bits > 0 { 2 } else { 1 } {
            counts.fill(0);
            for &(i, group, cost) in &singles {
                let counts = &mut counts[usize::from(group) * symbols..][..symbols];
                let token = single(
                    &hits,
                    i as usize,
                    usize::from(group),
                    cost,
                    &index_costs,
                    bits,
                );
                layout.symbols_of(token, px[i as usize], |s| counts[s] += 1);
            }
            index_costs = vec![0; groups.count() << bits];
            for (costs, counts) in index_costs
                .chunks_exact_mut(1 << bits)
                .zip(counts.chunks_exact(symbols))
            {
                if bits > 0 {
                    symbol_costs(&counts[..layout.red()], Layout::CACHE, costs);
                }
            }
        }
        let total: f32 = counts
            .chunks_exact(symbols)
            .map(|c| total_bits(c, layout))
            .sum();
        (total, index_costs, hits)
    });
    let Some((bits, (_, index_costs, hits))) = trials
        .into_iter()
        .enumerate()
        .min_by(|a, b| a.1.0.total_cmp(&b.1.0))
    else {
        return (0, Vec::new());
    };
    if bits > 0 {
        let single_tokens = tokens.iter_mut().filter(|t| t.length == 0);
        for (t, &(i, group, cost)) in single_tokens.zip(&singles) {
            *t = single(
                &hits,
                i as usize,
                usize::from(group),
                cost,
                &index_costs,
                bits,
            );
        }
    }
    (bits as u32, hits)
}

/// The cheaper of a literal and a cache index for a pixel.
#[inline]
fn single(
    hits: &[u16],
    i: usize,
    group: usize,
    literal: u16,
    index_costs: &[u16],
    bits: usize,
) -> Token {
    let hit = hits.get(i).copied().unwrap_or(MISS);
    let dear = |hit: u16| {
        index_costs
            .get((group << bits) + usize::from(hit))
            .is_some_and(|&cost| cost > literal)
    };
    let code = if hit == MISS || dear(hit) {
        0
    } else {
        u32::from(hit) + 1
    };
    Token { length: 0, code }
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
    let (mut x, mut y, mut i) = (0, 0, 0);
    for &token in tokens {
        let [green, red, blue, alpha, distance] = &codes[groups.at(x, y)];
        if token.length > 0 {
            let (symbol, bits, extra) = prefix(u32::from(token.length));
            green.put(w, 256 + symbol);
            w.put(extra, bits);
            let (symbol, bits, extra) = prefix(token.code);
            distance.put(w, symbol);
            w.put(extra, bits);
        } else if token.code > 0 {
            green.put(w, Layout::CACHE + token.code as usize - 1);
        } else {
            let [b, g, r, a] = px[i].to_le_bytes().map(usize::from);
            green.put(w, g);
            red.put(w, r);
            blue.put(w, b);
            alpha.put(w, a);
        }
        i += token.pixels();
        x += token.pixels();
        if x >= width {
            y += x / width;
            x %= width;
        }
    }
}

/// Writes one of the small images that describe tiles or a palette.
pub(super) fn write_small(w: &mut BitWriter, px: &[u32], width: usize) {
    let coding = Coding {
        max_cache_bits: 0,
        passes: 2,
        search: Search {
            depth: 16,
            nice: 256,
        },
        groups: None,
    };
    write(w, px, width, &parse(px, width, &coding, 1), false);
}

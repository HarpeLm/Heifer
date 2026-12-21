//! An entropy-coded image: the parse, the prefix codes and the symbols (RFC 9649 §3.7).

use super::bits::BitWriter;
use super::cluster::{Effort, Groups, Layout, cluster, histogram};
use super::entropy::entropy;
use super::lz77::{self, Chains, MISS, Search, Token, prefix};
use super::prefix::{Code, write_code};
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
    pub groups: Option<(u32, Effort)>,
}

/// An image ready to be written.
pub(super) struct Parsed {
    tokens: Vec<Token>,
    pub groups: Groups,
    counts: Vec<Vec<u32>>,
}

/// Parses an image and groups its tiles.
pub(super) fn parse(px: &[u32], width: usize, coding: &Coding, workers: usize) -> Parsed {
    let height = px.len() / width;
    let chains = (coding.search.depth > 0).then(|| Chains::new(px));
    let mut tokens = lz77::greedy(px, width, &[], chains.as_ref());
    let bits = best_cache(px, &tokens, coding.max_cache_bits);
    let layout = Layout { cache_bits: bits };
    let hits = lz77::cache_hits(px, bits);
    if bits > 0 {
        tokens = lz77::greedy(px, width, &hits, chains.as_ref());
    }
    let group = |tokens: &[Token]| match coding.groups {
        Some((bits, effort)) => cluster(px, width, tokens, layout, bits, effort, workers),
        None => {
            let counts = histogram(px, tokens, layout);
            (Groups::single(layout, width, height, &counts), vec![counts])
        }
    };
    let (mut groups, mut counts) = group(&tokens);
    if let Some(chains) = &chains {
        for _ in 0..coding.passes {
            tokens = lz77::optimal(px, width, &hits, chains, &groups, coding.search, workers);
            (groups, counts) = group(&tokens);
        }
    }
    Parsed {
        tokens,
        groups,
        counts,
    }
}

/// The cache size that makes the single pixels of a parse cheapest.
fn best_cache(px: &[u32], tokens: &[Token], max_bits: u32) -> u32 {
    if max_bits == 0 {
        return 0;
    }
    let mut single = vec![false; px.len()];
    let mut i = 0;
    for t in tokens {
        single[i] = t.length == 0;
        i += t.pixels();
    }
    let mut best = (f32::MAX, 0);
    for bits in 0..=max_bits {
        let layout = Layout { cache_bits: bits };
        let hits = lz77::cache_hits(px, bits);
        let mut counts = vec![0; layout.symbols()];
        for (i, &p) in px.iter().enumerate() {
            if single[i] {
                let hit = hits.get(i).copied().unwrap_or(MISS);
                let code = if hit == MISS { 0 } else { u32::from(hit) + 1 };
                layout.symbols_of(Token { length: 0, code }, p, |s| counts[s] += 1);
            }
        }
        let used = counts.iter().filter(|&&n| n > 0).count();
        let cost: f32 = layout
            .alphabets()
            .into_iter()
            .map(|r| entropy(&counts[r]))
            .sum::<f32>()
            + 5.0 * used as f32;
        if cost < best.0 {
            best = (cost, bits);
        }
    }
    best.1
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

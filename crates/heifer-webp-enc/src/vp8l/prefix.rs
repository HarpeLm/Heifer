//! Length-limited prefix codes and their headers (RFC 9649 §3.7.2).

use super::bits::{BitWriter, Bits};

/// Longest code for the symbols of an image.
const MAX_LENGTH: usize = 15;
/// Longest code for the code lengths themselves.
const MAX_LENGTH_OF_LENGTHS: usize = 7;
/// Order in which the lengths of the code length code are stored.
const LENGTH_ORDER: [usize; 19] = [
    17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
];

/// Lengths of an optimal prefix code no longer than `limit` for symbols with these counts.
/// Symbols that do not occur get zero; a lone symbol gets one.
fn code_lengths(counts: &[u32], limit: usize) -> Vec<u8> {
    let mut lengths = vec![0u8; counts.len()];
    let mut leaves: Vec<(u64, u32)> = counts
        .iter()
        .enumerate()
        .filter(|&(_, &n)| n > 0)
        .map(|(s, &n)| (u64::from(n), s as u32))
        .collect();
    if leaves.len() < 2 {
        for &(_, s) in &leaves {
            lengths[s as usize] = 1;
        }
        return lengths;
    }
    leaves.sort_unstable();
    if !huffman(&leaves, limit, &mut lengths) {
        package_merge(&leaves, limit, &mut lengths);
    }
    lengths
}

/// Plain Huffman code of leaves sorted by count; false when it is longer than `limit`.
fn huffman(leaves: &[(u64, u32)], limit: usize, lengths: &mut [u8]) -> bool {
    let n = leaves.len();
    // Nodes: the leaves, then the internal nodes, which come out in increasing weight.
    let mut weight: Vec<u64> = leaves.iter().map(|l| l.0).collect();
    let mut parent = vec![0u32; 2 * n - 1];
    let (mut leaf, mut inner) = (0, n);
    for node in n..2 * n - 1 {
        let mut sum = 0;
        for _ in 0..2 {
            let take = if leaf < n && (inner >= node || weight[leaf] <= weight[inner]) {
                &mut leaf
            } else {
                &mut inner
            };
            sum += weight[*take];
            parent[*take] = node as u32;
            *take += 1;
        }
        weight.push(sum);
    }
    let mut depth = vec![0u8; 2 * n - 1];
    for node in (0..2 * n - 2).rev() {
        depth[node] = depth[parent[node] as usize].saturating_add(1);
    }
    // The rarest leaf is the deepest.
    if usize::from(depth[..n].iter().copied().max().unwrap_or(0)) > limit {
        return false;
    }
    for (d, l) in depth.iter().zip(leaves) {
        lengths[l.1 as usize] = *d;
    }
    true
}

/// Package-merge: the optimal code under a length limit, for leaves sorted by count.
fn package_merge(leaves: &[(u64, u32)], limit: usize, lengths: &mut [u8]) {
    let n = leaves.len();
    // For each level, whether each item of the merged list is a leaf.
    let mut levels: Vec<Vec<bool>> = Vec::with_capacity(limit);
    let mut packages: Vec<u64> = Vec::new();
    for _ in 0..limit {
        let mut merged = Vec::with_capacity(n + packages.len());
        let mut is_leaf = Vec::with_capacity(n + packages.len());
        let (mut l, mut p) = (0, 0);
        while l < n || p < packages.len() {
            let leaf = l < n && (p >= packages.len() || leaves[l].0 <= packages[p]);
            is_leaf.push(leaf);
            if leaf {
                merged.push(leaves[l].0);
                l += 1;
            } else {
                merged.push(packages[p]);
                p += 1;
            }
        }
        packages = merged.chunks_exact(2).map(|c| c[0] + c[1]).collect();
        levels.push(is_leaf);
    }
    // The first 2n-2 items of the last list are taken; each package takes two of the list before.
    let mut take = 2 * n - 2;
    for is_leaf in levels.iter().rev() {
        let taken_leaves = is_leaf[..take].iter().filter(|&&l| l).count();
        for &(_, s) in &leaves[..taken_leaves] {
            lengths[s as usize] += 1;
        }
        take = 2 * (take - taken_leaves);
    }
}

/// A prefix code ready to write symbols.
pub(super) struct Code {
    /// Bits of each symbol, first bit lowest, and their number.
    symbols: Vec<(u16, u8)>,
}

impl Code {
    #[inline]
    pub(super) fn put(&self, w: &mut Bits, symbol: usize) {
        let (bits, len) = self.symbols[symbol];
        w.put(u32::from(bits), u32::from(len));
    }

    fn new(lengths: &[u8]) -> Self {
        let mut symbols = vec![(0, 0); lengths.len()];
        // A lone symbol takes no bits.
        if lengths.iter().filter(|&&l| l > 0).count() > 1 {
            let mut count = [0u32; MAX_LENGTH + 1];
            for &l in lengths {
                count[usize::from(l)] += 1;
            }
            count[0] = 0;
            let mut next = [0u32; MAX_LENGTH + 2];
            for l in 1..=MAX_LENGTH {
                next[l + 1] = (next[l] + count[l]) << 1;
            }
            for (s, &l) in symbols.iter_mut().zip(lengths) {
                if l > 0 {
                    let code = next[usize::from(l)] as u16;
                    next[usize::from(l)] += 1;
                    *s = (code.reverse_bits() >> (16 - l), l);
                }
            }
        }
        Self { symbols }
    }
}

/// One item of run-length coded code lengths: symbol of the length code, extra bits and their number.
type LengthToken = (u8, u8, u8);

/// Run-length codes the lengths, without the zeros at the end.
fn length_tokens(lengths: &[u8]) -> Vec<LengthToken> {
    let end = lengths.iter().rposition(|&l| l > 0).map_or(0, |p| p + 1);
    let mut tokens = Vec::new();
    let mut previous = 8;
    let mut rest = &lengths[..end];
    while let Some(&value) = rest.first() {
        let mut run = rest.iter().take_while(|&&l| l == value).count();
        rest = &rest[run..];
        if value == 0 {
            while run >= 3 {
                let n = run.min(138);
                tokens.push(if n <= 10 {
                    (17, n as u8 - 3, 3)
                } else {
                    (18, n as u8 - 11, 7)
                });
                run -= n;
            }
        } else {
            if value != previous {
                tokens.push((value, 0, 0));
                run -= 1;
            }
            previous = value;
            while run >= 3 {
                // Leave no rest of one or two when a shorter repeat avoids it.
                let n = match run {
                    7 => 4,
                    8 => 5,
                    _ => run.min(6),
                };
                tokens.push((16, n as u8 - 3, 2));
                run -= n;
            }
        }
        tokens.extend(std::iter::repeat_n((value, 0, 0), run));
    }
    tokens
}

/// Header of a code that is not in the simple form.
fn write_lengths(w: &mut BitWriter, lengths: &[u8]) {
    let tokens = length_tokens(lengths);
    let mut counts = [0u32; 19];
    for t in &tokens {
        counts[usize::from(t.0)] += 1;
    }
    let of_lengths = code_lengths(&counts, MAX_LENGTH_OF_LENGTHS);
    let stored = LENGTH_ORDER
        .iter()
        .rposition(|&s| of_lengths[s] > 0)
        .map_or(4, |p| (p + 1).max(4));
    w.put(0, 1);
    w.put(stored as u32 - 4, 4);
    for &s in &LENGTH_ORDER[..stored] {
        w.put(u32::from(of_lengths[s]), 3);
    }
    let code = Code::new(&of_lengths);
    if lengths.last() == Some(&0) {
        // The zeros at the end are left out: give the number of tokens. There are at least two,
        // since a code of one or two symbols below 256 takes the simple form.
        let n = tokens.len() as u32 - 2;
        let pairs = (32 - n.leading_zeros()).div_ceil(2).max(1);
        w.put(1, 1);
        w.put(pairs - 1, 3);
        w.put(n, 2 * pairs);
    } else {
        w.put(0, 1);
    }
    for &(s, extra, bits) in &tokens {
        let mut token = Bits::default();
        code.put(&mut token, usize::from(s));
        token.put(u32::from(extra), u32::from(bits));
        w.put_all(token);
    }
}

/// Writes the header of the best code for symbols with these counts, and returns the code. Unless
/// `careful`, the header may be larger than it could.
pub(super) fn write_code(w: &mut BitWriter, counts: &[u32], careful: bool) -> Code {
    let mut used = counts.iter().enumerate().filter(|&(_, &n)| n > 0);
    let first = used.next().map_or(0, |(s, _)| s);
    let second = used.next().map(|(s, _)| s);
    if used.next().is_none() && second.unwrap_or(first) < 256 {
        w.put(1, 1);
        w.put(u32::from(second.is_some()), 1);
        if first < 2 {
            w.put(0, 1);
            w.put(first as u32, 1);
        } else {
            w.put(1, 1);
            w.put(first as u32, 8);
        }
        if let Some(second) = second {
            w.put(second as u32, 8);
        }
        let mut lengths = vec![0; counts.len()];
        lengths[first] = 1;
        if let Some(second) = second {
            lengths[second] = 1;
        }
        return Code::new(&lengths);
    }
    let header = |lengths: &[u8]| {
        let mut header = BitWriter::default();
        write_lengths(&mut header, lengths);
        let symbols = counts.iter().zip(lengths);
        let bits: u64 = symbols.map(|(&n, &l)| u64::from(n) * u64::from(l)).sum();
        (header.bits() + bits, header)
    };
    let mut lengths = code_lengths(counts, MAX_LENGTH);
    let mut best = header(&lengths);
    if careful && counts.iter().sum::<u32>() < FEW {
        for _ in 0..2 {
            let shorter = cheap_lengths(counts, &lengths);
            let new = header(&shorter);
            if new.0 >= best.0 {
                break;
            }
            (best, lengths) = (new, shorter);
        }
    }
    w.append(&best.1);
    Code::new(&lengths)
}

/// Uses of a code below which its header matters enough for [`cheap_lengths`].
const FEW: u32 = 2000;

/// Lengths of a complete code that makes the symbols and its own header small together, given lengths
/// whose header is alike.
fn cheap_lengths(counts: &[u32], like: &[u8]) -> Vec<u8> {
    let end = counts.iter().rposition(|&n| n > 0).map_or(0, |p| p + 1);
    let counts = &counts[..end];
    // Bits of each symbol of the header.
    let mut used = [0u32; 19];
    for t in length_tokens(like) {
        used[usize::from(t.0)] += 1;
    }
    let mut costs = [0.0; 19];
    let mut cost = costs.iter_mut();
    super::entropy::symbol_bits(&used, 1.0, |bits| {
        if let Some(cost) = cost.next() {
            *cost = bits.clamp(1.0, 7.0);
        }
    });
    let longest = like.iter().max().map_or(1, |&l| usize::from(l));
    // A code word of `l` bits takes a share of 2^-l of what there is: find its price.
    let total: u32 = counts.iter().sum();
    let ideal = super::entropy::log2(total as f32 * std::f32::consts::LOG2_E);
    let (mut low, mut high) = (ideal - 1.5, ideal + 2.5);
    let mut best = Vec::new();
    for _ in 0..5 {
        let middle = (low + high) / 2.0;
        let lengths = priced_lengths(counts, &costs, middle.exp2(), longest);
        if share(&lengths) > 1 << MAX_LENGTH {
            low = middle;
        } else {
            (best, high) = (lengths, middle);
        }
    }
    if best.is_empty() {
        return like.to_vec();
    }
    // Give away what is left.
    let mut left = (1 << MAX_LENGTH) - share(&best);
    while left > 0 {
        let fits = |l: u8| l > 1 && (1 << MAX_LENGTH) >> l <= left;
        let symbols = (0..end).filter(|&s| fits(best[s]));
        let Some(s) = symbols.max_by_key(|&s| (u64::from(counts[s]) + 1) << best[s]) else {
            return like.to_vec();
        };
        left -= (1 << MAX_LENGTH) >> best[s];
        best[s] -= 1;
    }
    best.resize(like.len(), 0);
    best
}

/// Sum of 2^-length, in units of the longest code.
fn share(lengths: &[u8]) -> u32 {
    let used = lengths.iter().filter(|&&l| l > 0);
    used.map(|&l| (1 << MAX_LENGTH) >> l).sum()
}

/// The cheapest lengths when symbols of the header have the given costs and a code word of `l` bits
/// costs `price` * 2^-l.
fn priced_lengths(counts: &[u32], costs: &[f32; 19], price: f32, longest: usize) -> Vec<u8> {
    const N: usize = MAX_LENGTH + 1;
    let shares: [f32; N] = std::array::from_fn(|l| price / (1u32 << l) as f32);
    // For each symbol and last length but zero, the cost up to there, how many symbols the last item
    // of the header stands for (negative for zeros), and the last length before it.
    let mut paths = vec![[(f32::MAX, 0i16, 0u8); N]; counts.len() + 1];
    paths[0][longest.min(8)] = (0.0, 0, 0);
    let mut zeros = vec![0usize; counts.len() + 1];
    for (i, &n) in counts.iter().enumerate().rev() {
        zeros[i] = if n == 0 { zeros[i + 1] + 1 } else { 0 };
    }
    for i in 0..counts.len() {
        let here = paths[i];
        let (from, cheapest) = (1..=longest)
            .map(|l| (l, here[l].0))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or((8, f32::MAX));
        let mut reach = |to: usize, state: usize, cost: f32, items: i16, from: usize| {
            if cost < paths[to][state].0 {
                paths[to][state] = (cost, items, from as u8);
            }
        };
        for l in 1..=longest {
            let each = |n: u32| n as f32 * l as f32 + shares[l];
            reach(i + 1, l, cheapest + costs[l] + each(counts[i]), 1, from);
            if here[l].0 == f32::MAX {
                continue;
            }
            let mut cost = here[l].0 + costs[16] + 2.0;
            for (k, &n) in counts[i..].iter().take(6).enumerate() {
                cost += each(n);
                if k >= 2 {
                    reach(i + k + 1, l, cost, k as i16 + 1, l);
                }
            }
            if zeros[i] > 0 {
                reach(i + 1, l, here[l].0 + costs[0], -1, l);
                for k in [3, zeros[i].min(10)] {
                    if (3..=zeros[i]).contains(&k) {
                        reach(i + k, l, here[l].0 + costs[17] + 3.0, -(k as i16), l);
                    }
                }
                if zeros[i] > 10 {
                    let k = zeros[i].min(138);
                    reach(i + k, l, here[l].0 + costs[18] + 7.0, -(k as i16), l);
                }
            }
        }
    }
    let mut lengths = vec![0; counts.len()];
    let mut i = counts.len();
    let mut state = (1..=longest)
        .min_by(|&a, &b| paths[i][a].0.total_cmp(&paths[i][b].0))
        .unwrap_or(1);
    while i > 0 {
        let (_, items, from) = paths[i][state];
        let start = i - usize::from(items.unsigned_abs());
        if items > 0 {
            lengths[start..i].fill(state as u8);
        }
        (i, state) = (start, usize::from(from));
    }
    lengths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kraft(lengths: &[u8], limit: usize) -> u32 {
        lengths
            .iter()
            .filter(|&&l| l > 0)
            .map(|&l| 1 << (limit - usize::from(l)))
            .sum()
    }

    #[test]
    fn limited_codes_are_complete_and_optimal() {
        // Fibonacci counts give the deepest Huffman codes.
        let mut counts = vec![1u32, 1];
        for i in 2..30 {
            counts.push(counts[i - 1] + counts[i - 2]);
        }
        for limit in [7, 15] {
            let lengths = code_lengths(&counts, limit);
            assert!(lengths.iter().all(|&l| (1..=limit as u8).contains(&l)));
            assert_eq!(kraft(&lengths, limit), 1 << limit);
        }
        // Without an effective limit both constructions cost the same.
        let leaves: Vec<_> = (0..20).map(|i| (u64::from(i * i + 1), i)).collect();
        let (mut a, mut b) = (vec![0; 20], vec![0; 20]);
        assert!(huffman(&leaves, 15, &mut a));
        package_merge(&leaves, 15, &mut b);
        let cost = |l: &[u8]| -> u64 {
            leaves
                .iter()
                .map(|x| x.0 * u64::from(l[x.1 as usize]))
                .sum()
        };
        assert_eq!(cost(&a), cost(&b));
    }

    #[test]
    fn cheap_lengths_are_complete_and_make_small_headers() {
        let mut seed = 9u32;
        for used in [3, 20, 150, 256] {
            // Counts of one to four all over the alphabet: the lengths vary for nothing.
            let mut counts = vec![0u32; 256];
            for _ in 0..used {
                seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(1);
                counts[(seed >> 24) as usize] += 1 + (seed >> 22 & 3);
            }
            let plain = code_lengths(&counts, MAX_LENGTH);
            let cheap = cheap_lengths(&counts, &plain);
            assert_eq!(kraft(&cheap, MAX_LENGTH), 1 << MAX_LENGTH);
            assert!(counts.iter().zip(&cheap).all(|(&n, &l)| n == 0 || l > 0));
            let size = |lengths: &[u8]| {
                let mut w = BitWriter::default();
                write_lengths(&mut w, lengths);
                let symbols = counts.iter().zip(lengths);
                w.bits()
                    + symbols
                        .map(|(&n, &l)| u64::from(n) * u64::from(l))
                        .sum::<u64>()
            };
            assert!(size(&cheap) <= size(&plain), "{used}");
            if used == 150 {
                assert!(size(&cheap) + 50 < size(&plain));
            }
        }
    }

    #[test]
    fn length_tokens_expand_to_the_lengths() {
        let mut lengths = vec![0u8; 400];
        for (i, l) in lengths.iter_mut().enumerate() {
            *l = match i {
                0..5 | 160..300 | 390.. => 0,
                5..12 => 8,
                12..20 => 3,
                _ => (i % 9) as u8 / 2,
            };
        }
        let mut out = Vec::new();
        let mut previous = 8;
        for (s, extra, _) in length_tokens(&lengths) {
            let extra = usize::from(extra);
            match s {
                16 => out.extend(std::iter::repeat_n(previous, 3 + extra)),
                17 => out.extend(std::iter::repeat_n(0, 3 + extra)),
                18 => out.extend(std::iter::repeat_n(0, 11 + extra)),
                _ => {
                    out.push(s);
                    if s > 0 {
                        previous = s;
                    }
                }
            }
        }
        out.resize(400, 0);
        assert_eq!(out, lengths);
    }
}

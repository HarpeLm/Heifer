//! Huffman tables made for an image.

use crate::encode::Output;

/// How many times each symbol of the four tables is used.
pub(crate) struct Counts(pub(crate) [[u64; 256]; 4]);

impl Default for Counts {
    fn default() -> Self {
        Self([[0; 256]; 4])
    }
}

impl Counts {
    pub(crate) fn add(&mut self, other: &Self) {
        let counts = self.0.as_flattened_mut().iter_mut();
        for (count, other) in counts.zip(other.0.as_flattened()) {
            *count += other;
        }
    }
}

impl Output for Counts {
    #[inline(always)]
    fn symbol(&mut self, table: usize, symbol: usize, _bits: u32, _size: u32) {
        self.0[table & 3][symbol & 255] += 1;
    }

    #[inline(always)]
    fn bits(&mut self, _bits: u32, _size: u32) {}
}

/// How many codes have each length, and their symbols, for the smallest file with codes of at most
/// 16 bits (T.81 annex K.2).
pub(crate) fn table(counts: &[u64; 256]) -> ([u8; 16], Vec<u8>) {
    // One more symbol, the rarest one, takes the code made of ones, which is not allowed.
    const RESERVED: usize = 256;
    let mut weights = [0; 257];
    weights[..256].copy_from_slice(counts);
    weights[RESERVED] = 1;

    // Joins the two rarest groups of symbols until one is left. Among equal ones, the last symbol
    // goes first, as the standard says, so that the reserved one gets the longest code.
    let mut group: [usize; 257] = std::array::from_fn(|symbol| symbol);
    let mut lengths = [0usize; 257];
    let mut left: Vec<usize> = (0..257).filter(|&symbol| weights[symbol] > 0).collect();
    while left.len() > 1 {
        let mut rarest = || {
            let place = (0..left.len()).min_by_key(|&place| {
                let symbol = left[place];
                (weights[symbol], std::cmp::Reverse(symbol))
            });
            left.swap_remove(place.expect("two groups"))
        };
        let (first, second) = (rarest(), rarest());
        weights[first] += weights[second];
        for (group, length) in group.iter_mut().zip(&mut lengths) {
            if *group == first || *group == second {
                *group = first;
                *length += 1;
            }
        }
        left.push(first);
    }

    // Shortens the codes above 16 bits: two of them leave their place to one of the length before,
    // and a shorter code is split for the other one.
    let mut of_length = [0u16; 258];
    for &length in &lengths {
        of_length[length] += 1;
    }
    of_length[0] = 0;
    for length in (17..258).rev() {
        while of_length[length] > 0 {
            let shorter = (1..length - 1)
                .rev()
                .find(|&shorter| of_length[shorter] > 0);
            let shorter = shorter.expect("the codes are complete");
            of_length[length] -= 2;
            of_length[length - 1] += 1;
            of_length[shorter + 1] += 2;
            of_length[shorter] -= 1;
        }
    }
    if let Some(longest) = of_length.iter().rposition(|&count| count > 0) {
        of_length[longest] -= 1;
    }

    let mut symbols: Vec<u8> = (0..=255).filter(|&s| counts[usize::from(s)] > 0).collect();
    symbols.sort_by_key(|&symbol| lengths[usize::from(symbol)]);
    // At most 255: the codes are complete with the reserved one.
    let of_length = std::array::from_fn(|index| of_length[index + 1] as u8);
    (of_length, symbols)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::codes;

    /// Checks the rules of the format, and gives the bits that the symbols take.
    fn check(counts: &[u64; 256]) -> u64 {
        let (of_length, symbols) = table(counts);
        let used = counts.iter().filter(|&&count| count > 0).count();
        assert_eq!(symbols.len(), used);
        assert_eq!(
            of_length.iter().map(|&n| usize::from(n)).sum::<usize>(),
            used
        );
        let codes = codes(&of_length, &symbols);
        let mut found = Vec::new();
        for (&count, (code, length)) in counts.iter().zip(codes) {
            assert_eq!(count > 0, length > 0);
            if length > 0 {
                assert!(length <= 16);
                assert!(u32::from(code) < (1 << length) - 1, "a code of ones");
                found.push((u32::from(code) << (16 - length), 1 << (16 - length)));
            }
        }
        // None starts with another one.
        found.sort_unstable();
        assert!(
            found
                .windows(2)
                .all(|pair| pair[0].0 + pair[0].1 <= pair[1].0)
        );
        counts
            .iter()
            .zip(codes)
            .map(|(&count, (_, length))| count.saturating_mul(length.into()))
            .fold(0, u64::saturating_add)
    }

    #[test]
    fn extreme_distributions() {
        check(&[0; 256]);
        check(&[1; 256]);
        check(&[u32::MAX.into(); 256]);
        for symbol in [0, 1, 255] {
            let mut counts = [0; 256];
            counts[symbol] = 1 << 40;
            assert_eq!(check(&counts), 1 << 40, "one symbol takes one bit");
            counts[7] = 3;
            check(&counts);
        }
        // Each one as frequent as all rarer ones together: codes of up to 60 bits before the limit.
        for used in [15, 16, 17, 18, 40, 60, 256] {
            for reverse in [false, true] {
                let mut counts = [0; 256];
                let (mut a, mut b) = (1u64, 1u64);
                for at in 0..used {
                    counts[if reverse { 255 - at } else { at }] = a;
                    if at < 60 {
                        (a, b) = (b, a + b);
                    }
                }
                check(&counts);
                let doubled = std::array::from_fn(|at| if at < used { 1 << at.min(50) } else { 0 });
                check(&doubled);
            }
        }
    }

    #[test]
    fn as_short_as_the_entropy_allows() {
        // Powers of two, and the place of the reserved symbol.
        let mut counts = [0; 256];
        for (at, count) in counts.iter_mut().take(9).enumerate() {
            *count = 1 << (20 - at);
        }
        let ideal: u64 = (0..9u64).map(|at| (at + 1) << (20 - at)).sum();
        assert_eq!(check(&counts), ideal);
    }
}

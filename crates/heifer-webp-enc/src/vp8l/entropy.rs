//! Estimates of coded size.

/// Base-2 logarithm of a positive number, within 1e-4, the same on every platform.
#[inline]
pub(super) const fn log2(x: f32) -> f32 {
    let bits = x.to_bits();
    let exponent = (bits >> 23) as i32 - 127;
    // Mantissa in 1..2, then a series in t = (m - s) / (m + s) around s = sqrt(2).
    let m = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000);
    let t = (m - std::f32::consts::SQRT_2) / (m + std::f32::consts::SQRT_2);
    let t2 = t * t;
    let series = t * (2.885_39 + t2 * (0.961_8 + t2 * (0.577_1 + t2 * 0.412_2)));
    exponent as f32 + 0.5 + series
}

/// Bits taken by symbols with these counts under a good prefix code.
///
/// This is the entropy, except that no symbol takes less than one bit: when one makes more than
/// half of the total, it takes one bit, and so does telling the others from it.
pub(super) fn coded_bits(counts: &[u32]) -> f32 {
    let mut total = 0;
    let mut sum = 0.0;
    let mut top = 0;
    // Most symbols do not occur.
    for counts in counts.chunks(16).filter(|c| !are_zeros(c)) {
        for &n in counts {
            total += n;
            top = top.max(n);
            sum += n_log_n(n);
        }
    }
    let mut bits = 0.0;
    if 2 * top > total && top < total {
        bits = total as f32;
        total -= top;
        sum -= n_log_n(top);
    }
    bits + n_log_n(total) - sum
}

/// Whether none of a few symbols occurs. Without an early exit, so that it takes a few instructions.
#[inline]
pub(super) fn are_zeros(counts: &[u32]) -> bool {
    counts.iter().fold(0, |all, n| all | n) == 0
}

#[inline]
pub(super) fn n_log_n(n: u32) -> f32 {
    match SMALL.get(n as usize) {
        Some(&bits) => bits,
        None => n as f32 * log2(n as f32),
    }
}

/// [`n_log_n`] of the most common counts.
static SMALL: [f32; 256] = {
    let mut bits = [0.0; 256];
    let mut n = 1;
    while n < bits.len() {
        bits[n] = n as f32 * log2(n as f32);
        n += 1;
    }
    bits
};

/// Bits that each symbol takes under a good prefix code, given to `cost` in order. `unseen` is
/// added for the symbols that do not occur.
pub(super) fn symbol_bits(counts: &[u32], unseen: f32, mut cost: impl FnMut(f32)) {
    let total: u32 = counts.iter().sum();
    let top = counts.iter().copied().max().unwrap_or(0);
    let whole = log2(total.max(1) as f32);
    // As in `coded_bits`.
    let skewed = 2 * top > total && top < total;
    let rest = if skewed {
        1.0 + log2((total - top) as f32)
    } else {
        whole
    };
    for &n in counts {
        cost(if n == 0 {
            whole + unseen
        } else if skewed && n == top {
            1.0
        } else {
            rest - log2(n as f32)
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn log2_is_accurate() {
        for i in 1..100_000u32 {
            let x = i as f32;
            assert!((super::log2(x) - x.log2()).abs() < 1e-4, "{x}");
        }
    }
}

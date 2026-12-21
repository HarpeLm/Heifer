//! Estimates of coded size.

/// Base-2 logarithm of a positive number, within 1e-4, the same on every platform.
#[inline]
pub(super) fn log2(x: f32) -> f32 {
    let bits = x.to_bits();
    let exponent = (bits >> 23) as i32 - 127;
    // Mantissa in 1..2, then a series in t = (m - s) / (m + s) around s = sqrt(2).
    let m = f32::from_bits((bits & 0x007f_ffff) | 0x3f80_0000);
    let t = (m - std::f32::consts::SQRT_2) / (m + std::f32::consts::SQRT_2);
    let t2 = t * t;
    let series = t * (2.885_39 + t2 * (0.961_8 + t2 * (0.577_1 + t2 * 0.412_2)));
    exponent as f32 + 0.5 + series
}

/// Bits taken by symbols with these counts under an ideal code.
pub(super) fn entropy(counts: &[u32]) -> f32 {
    let mut total = 0;
    let mut sum = 0.0;
    for &n in counts {
        total += n;
        // Zero counts give 0 * log2(1).
        sum += n as f32 * log2(n.max(1) as f32);
    }
    total as f32 * log2(total.max(1) as f32) - sum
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

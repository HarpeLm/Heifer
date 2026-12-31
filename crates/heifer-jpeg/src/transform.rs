//! The inverse transform of JPEG, with the integer arithmetic of the "islow" algorithm of the
//! Independent JPEG Group.

use std::num::Wrapping;

/// Rows of coefficients, or of values between the two passes: 16 bits are enough for every valid
/// stream. Damaged ones may overflow, so everything wraps. In little-endian bytes, so that
/// `transpose` moves four values at once.
pub(crate) type Square = [[[u8; 2]; 8]; 8];

/// One pass of the inverse transform on the columns, rounded and shifted right by `SHIFT`. With
/// `LOW`, the rows from 4 on are zero.
///
/// A single loop with everything in its body is what the compiler vectorizes.
#[inline(always)]
fn pass<const SHIFT: u32, const LOW: bool>(input: &Square, output: &mut Square) {
    const fn w(value: i32) -> Wrapping<i32> {
        Wrapping(value)
    }
    for x in 0..8 {
        let row = |y: usize| {
            if LOW && y >= 4 {
                w(0)
            } else {
                w(i32::from(i16::from_le_bytes(input[y][x])))
            }
        };
        // Constants of the Loeffler-Ligtenberg-Moschytz algorithm, times 2^13.
        let (i0, i2, i4, i6) = (row(0), row(2), row(4), row(6));
        let z = (i2 + i6) * w(4433);
        let t2 = z - i6 * w(15137);
        let t3 = z + i2 * w(6270);
        let t0 = (i0 + i4) * w(1 << 13);
        let t1 = (i0 - i4) * w(1 << 13);
        let even = [t0 + t3, t1 + t2, t1 - t2, t0 - t3];

        let (i1, i3, i5, i7) = (row(1), row(3), row(5), row(7));
        let z5 = (i7 + i3 + i5 + i1) * w(9633);
        let z1 = (i7 + i1) * w(-7373);
        let z2 = (i5 + i3) * w(-20995);
        let z3 = (i7 + i3) * w(-16069) + z5;
        let z4 = (i5 + i1) * w(-3196) + z5;
        let odd = [
            i1 * w(12299) + z1 + z4,
            i3 * w(25172) + z2 + z3,
            i5 * w(16819) + z2 + z4,
            i7 * w(2446) + z1 + z3,
        ];
        let round = |value: Wrapping<i32>| ((value + w(1 << (SHIFT - 1))).0 >> SHIFT) as i16;
        output[0][x] = round(even[0] + odd[0]).to_le_bytes();
        output[1][x] = round(even[1] + odd[1]).to_le_bytes();
        output[2][x] = round(even[2] + odd[2]).to_le_bytes();
        output[3][x] = round(even[3] + odd[3]).to_le_bytes();
        output[4][x] = round(even[3] - odd[3]).to_le_bytes();
        output[5][x] = round(even[2] - odd[2]).to_le_bytes();
        output[6][x] = round(even[1] - odd[1]).to_le_bytes();
        output[7][x] = round(even[0] - odd[0]).to_le_bytes();
    }
}

/// Transposes the first `COLUMNS` columns, 4 values at a time.
#[inline(always)]
pub(crate) fn transpose<const COLUMNS: usize>(input: &Square, output: &mut Square) {
    const EVEN: u64 = 0x0000_FFFF_0000_FFFF;
    for top in [0, 4] {
        for left in (0..COLUMNS).step_by(4) {
            let load = |y: usize| {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(input[top + y][left..left + 4].as_flattened());
                u64::from_le_bytes(bytes)
            };
            let (a, b, c, d) = (load(0), load(1), load(2), load(3));
            let (ab, cd) = (a & EVEN | (b & EVEN) << 16, c & EVEN | (d & EVEN) << 16);
            let (ab_odd, cd_odd) = (a >> 16 & EVEN | b & !EVEN, c >> 16 & EVEN | d & !EVEN);
            let rows = [
                ab & 0xFFFF_FFFF | cd << 32,
                ab_odd & 0xFFFF_FFFF | cd_odd << 32,
                ab >> 32 | cd >> 32 << 32,
                ab_odd >> 32 | cd_odd >> 32 << 32,
            ];
            for (y, bits) in rows.into_iter().enumerate() {
                let row = output[left + y][top..top + 4].as_flattened_mut();
                row.copy_from_slice(&bits.to_le_bytes());
            }
        }
    }
}

/// Transposes 8 rows of 8 bytes. Without a loop, which link-time optimization would keep as one.
#[inline(always)]
pub(crate) fn transpose_bytes([a, b, c, d, e, f, g, h]: [u64; 8]) -> [u64; 8] {
    /// Exchanges the high parts of `a` with the low parts of `b`.
    #[inline(always)]
    fn exchange(a: u64, b: u64, bits: u32, low: u64) -> (u64, u64) {
        (a & low | (b & low) << bits, a >> bits & low | b & !low)
    }
    let wide = |a, b| exchange(a, b, 32, 0x0000_0000_FFFF_FFFF);
    let ((a, e), (b, f), (c, g), (d, h)) = (wide(a, e), wide(b, f), wide(c, g), wide(d, h));
    let pairs = |a, b| exchange(a, b, 16, 0x0000_FFFF_0000_FFFF);
    let ((a, c), (b, d), (e, g), (f, h)) = (pairs(a, c), pairs(b, d), pairs(e, g), pairs(f, h));
    let bytes = |a, b| exchange(a, b, 8, 0x00FF_00FF_00FF_00FF);
    let ((a, b), (c, d), (e, f), (g, h)) = (bytes(a, b), bytes(c, d), bytes(e, f), bytes(g, h));
    [a, b, c, d, e, f, g, h]
}

/// Writes the samples of `block` at the start of `target`. `last` is the zigzag index of its last
/// coefficient.
#[inline(always)]
pub(crate) fn write_block(block: &Square, last: usize, target: &mut [u8], stride: usize) {
    if last == 0 {
        // Only the average: what the transform gives for it.
        let average = i32::from(i16::from_le_bytes(block[0][0]));
        let value = clamp(((average + 4) >> 3) as i16);
        for row in target.chunks_mut(stride).take(8) {
            row[..8].fill(value);
        }
    } else {
        transform(block, last, target, stride);
    }
}

/// Writes the inverse transform of `block` at the start of `target`. `last` is the zigzag index of
/// its last coefficient.
fn transform(block: &Square, last: usize, target: &mut [u8], stride: usize) {
    let mut columns = [[[0; 2]; 8]; 8];
    let mut turned = columns;
    let mut values = columns;
    if last < 10 {
        // The first ten coefficients are in the first four rows and columns.
        pass::<11, true>(block, &mut columns);
        transpose::<4>(&columns, &mut turned);
        pass::<18, true>(&turned, &mut values);
    } else {
        pass::<11, false>(block, &mut columns);
        transpose::<8>(&columns, &mut turned);
        pass::<18, false>(&turned, &mut values);
    }
    let mut samples = [0; 64];
    for (sample, &value) in samples.iter_mut().zip(values.as_flattened()) {
        *sample = clamp(i16::from_le_bytes(value));
    }
    let mut rows = [0; 8];
    for (row, samples) in rows.iter_mut().zip(samples.as_chunks::<8>().0) {
        *row = u64::from_le_bytes(*samples);
    }
    for (target, row) in target.chunks_mut(stride).zip(transpose_bytes(rows)) {
        target[..8].copy_from_slice(&row.to_le_bytes());
    }
}

#[inline(always)]
fn clamp(value: i16) -> u8 {
    value.wrapping_add(128).clamp(0, 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The formula of T.81 A.3.3, which the integers follow within one step.
    #[test]
    fn close_to_the_exact_transform() {
        let mut seed = 1u32;
        for count in [0, 1, 3, 9, 64] {
            for _ in 0..50 {
                let mut values = [[0f64; 8]; 8];
                let mut block = [[[0; 2]; 8]; 8];
                let mut last = 0;
                let mut set = |x: usize, y: usize, zigzag: usize, value: i16| {
                    values[y][x] = value.into();
                    block[y][x] = value.to_le_bytes();
                    last = last.max(zigzag);
                };
                set(0, 0, 0, 90);
                for zigzag in 1..count {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let at = usize::from(crate::decode::ZIGZAG[zigzag]);
                    set(at % 8, at / 8, zigzag, (seed >> 26) as i16 - 32);
                }
                let mut samples = [0; 64];
                write_block(&block, last, &mut samples, 8);
                for (at, &sample) in samples.iter().enumerate() {
                    let wave = |x: usize, u: usize| {
                        let scale = if u == 0 { 0.5f64.sqrt() } else { 1.0 };
                        let angle = (2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.0;
                        scale * angle.cos()
                    };
                    let mut sum = 0.0;
                    for (v, row) in values.iter().enumerate() {
                        for (u, value) in row.iter().enumerate() {
                            sum += value * wave(at % 8, u) * wave(at / 8, v) / 4.0;
                        }
                    }
                    let exact = (sum + 128.0).clamp(0.0, 255.0);
                    assert!((f64::from(sample) - exact).abs() < 1.0, "{sample} {exact}");
                }
            }
        }
    }
}

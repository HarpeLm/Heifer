//! CRC-32 of the chunks.

const TABLES: [[u32; 256]; 16] = {
    let mut tables = [[0; 256]; 16];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = crc >> 1 ^ if crc & 1 != 0 { 0xEDB8_8320 } else { 0 };
            bit += 1;
        }
        tables[0][byte] = crc;
        byte += 1;
    }
    let mut table = 1;
    while table < 16 {
        let mut byte = 0;
        while byte < 256 {
            let crc = tables[table - 1][byte];
            tables[table][byte] = crc >> 8 ^ tables[0][(crc & 255) as usize];
            byte += 1;
        }
        table += 1;
    }
    tables
};

/// The CRC of `parts`, one after the other.
pub(crate) fn crc32(parts: &[&[u8]]) -> u32 {
    !parts.iter().fold(!0, |crc, part| {
        if part.len() < 1024 {
            by_tables(crc, part)
        } else {
            by_moves(crc, part)
        }
    })
}

fn by_tables(mut crc: u32, data: &[u8]) -> u32 {
    let (rows, rest) = data.as_chunks::<16>();
    for row in rows {
        let mut row = *row;
        for (byte, crc) in row.iter_mut().zip(crc.to_le_bytes()) {
            *byte ^= crc;
        }
        crc = 0;
        for (&byte, table) in row.iter().zip(TABLES.iter().rev()) {
            crc ^= table[usize::from(byte)];
        }
    }
    for &byte in rest {
        crc = crc >> 8 ^ TABLES[0][usize::from(crc as u8 ^ byte)];
    }
    crc
}

/// x³⁰⁰ + x¹⁵⁵ + x¹¹⁷ + x⁸⁹ + 1 is a multiple of the polynomial of the CRC. So is its 8th power,
/// which has the same exponents in bytes. So the CRC does not change if a byte moves to these four
/// places after it; and those are so far that whole blocks can move at once.
const MOVES: [usize; 4] = [145, 183, 211, FURTHEST];
const FURTHEST: usize = 300;
const BLOCK: usize = 128;

/// Moves the data to its last bytes, then reads these. The data must have a block more than
/// `FURTHEST`.
fn by_moves(crc: u32, data: &[u8]) -> u32 {
    // Blocks after what they gave, with the last `FURTHEST` bytes before them.
    let mut moved = [0; FURTHEST + 32 * BLOCK];
    let (blocks, _) = data[..data.len() - FURTHEST].as_chunks::<BLOCK>();
    let mut end = FURTHEST;
    for (index, block) in blocks.iter().enumerate() {
        if end == moved.len() {
            moved.copy_within(end - FURTHEST.., 0);
            end = FURTHEST;
        }
        let (before, now) = moved.split_at_mut(end);
        let from = MOVES.map(|far| before[end - far..].first_chunk::<BLOCK>());
        let ([Some(a), Some(b), Some(c), Some(d)], Some(now)) =
            (from, now.first_chunk_mut::<BLOCK>())
        else {
            unreachable!("blocks are shorter than the moves");
        };
        for i in 0..BLOCK {
            now[i] = block[i] ^ a[i] ^ b[i] ^ c[i] ^ d[i];
        }
        if index == 0 {
            for (byte, crc) in now.iter_mut().zip(crc.to_le_bytes()) {
                *byte ^= crc;
            }
        }
        end += BLOCK;
    }
    let mut last = [0; FURTHEST + BLOCK];
    let rest = &data[blocks.len() * BLOCK..];
    let last = &mut last[..rest.len()];
    last.copy_from_slice(rest);
    for far in MOVES {
        for (byte, moved) in last.iter_mut().zip(&moved[end - far..end]) {
            *byte ^= moved;
        }
    }
    by_tables(0, last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_checksums() {
        assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
        assert_eq!(crc32(&[b"IEND"]), 0xAE42_6082);
        let data: Vec<u8> = (0..1000u32).map(|i| ((i * 7) >> 2) as u8).collect();
        let whole = crc32(&[&data]);
        for split in 0..40 {
            assert_eq!(crc32(&[&data[..split], &data[split..]]), whole);
        }
        let data: Vec<u8> = (0..20_000u32).map(|i| ((i * i) >> 7) as u8).collect();
        for length in (FURTHEST + BLOCK..FURTHEST + 4 * BLOCK).chain([5000, 19_999]) {
            let data = &data[..length];
            assert_eq!(by_moves(7, data), by_tables(7, data), "{length}");
        }
    }
}

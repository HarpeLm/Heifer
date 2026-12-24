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
    let mut crc = !0u32;
    for part in parts {
        let (rows, rest) = part.as_chunks::<16>();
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
    }
    !crc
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
    }
}

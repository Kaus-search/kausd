//! CRC-32 (IEEE 802.3, the zlib/gzip polynomial) over WAL records.
//!
//! Implemented here rather than pulled in as a dependency: the workspace pins its
//! dependency set deliberately and this is twenty lines. It is the standard
//! reflected algorithm, so the values match `crc32` from zlib and are stable
//! across versions of this crate — a WAL written by one build must verify under
//! the next.

const POLY: u32 = 0xEDB8_8320;

const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static TABLE: [u32; 256] = make_table();

/// Continue a checksum over another slice. Start from [`crc32_begin`].
#[inline]
pub fn crc32_update(mut state: u32, data: &[u8]) -> u32 {
    for byte in data {
        state = TABLE[((state ^ (*byte as u32)) & 0xFF) as usize] ^ (state >> 8);
    }
    state
}

#[inline]
pub fn crc32_begin() -> u32 {
    0xFFFF_FFFF
}

#[inline]
pub fn crc32_finish(state: u32) -> u32 {
    !state
}

/// One-shot checksum of a single slice.
#[inline]
pub fn crc32(data: &[u8]) -> u32 {
    crc32_finish(crc32_update(crc32_begin(), data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        // The canonical IEEE CRC-32 check values.
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            crc32(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
    }

    #[test]
    fn incremental_matches_one_shot() {
        let whole = b"wagon write-ahead log record";
        let (a, b) = whole.split_at(9);
        let state = crc32_update(crc32_update(crc32_begin(), a), b);
        assert_eq!(crc32_finish(state), crc32(whole));
    }

    #[test]
    fn single_bit_flip_changes_checksum() {
        let mut data = b"wagon write-ahead log record".to_vec();
        let before = crc32(&data);
        data[3] ^= 0b0000_1000;
        assert_ne!(before, crc32(&data));
    }
}

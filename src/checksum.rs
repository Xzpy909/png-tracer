//! CRC-32 (PNG annex D) and Adler-32 (RFC 1950).

const fn crc_tables() -> [[u32; 256]; 16] {
    let mut t = [[0u32; 256]; 16];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[0][n] = c;
        n += 1;
    }
    let mut s = 1;
    while s < 16 {
        let mut n = 0;
        while n < 256 {
            let c = t[s - 1][n];
            t[s][n] = t[0][(c & 0xFF) as usize] ^ (c >> 8);
            n += 1;
        }
        s += 1;
    }
    t
}

static CRC: [[u32; 256]; 16] = crc_tables();

/// A running CRC-32.
#[derive(Clone, Copy)]
pub(crate) struct Crc32(u32);

impl Crc32 {
    pub fn new() -> Self {
        Crc32(!0)
    }

    /// Adds bytes.
    pub fn update(&mut self, data: &[u8]) {
        #[cfg(target_arch = "x86_64")]
        let (state, data) = crate::x86::crc32(self.0, data);
        #[cfg(not(target_arch = "x86_64"))]
        let (state, data) = (self.0, data);
        self.0 = crc_continue(state, data);
    }

    pub fn finish(self) -> u32 {
        !self.0
    }
}

/// Adds bytes to the state of a CRC-32, sixteen at a time ("slicing-by-16").
pub(crate) fn crc_continue(state: u32, data: &[u8]) -> u32 {
    let mut c = state;
    let (blocks, rest) = data.as_chunks::<16>();
    for b in blocks {
        let x = c ^ u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        c = CRC[15][(x & 0xFF) as usize]
            ^ CRC[14][(x >> 8 & 0xFF) as usize]
            ^ CRC[13][(x >> 16 & 0xFF) as usize]
            ^ CRC[12][(x >> 24) as usize]
            ^ CRC[11][b[4] as usize]
            ^ CRC[10][b[5] as usize]
            ^ CRC[9][b[6] as usize]
            ^ CRC[8][b[7] as usize]
            ^ CRC[7][b[8] as usize]
            ^ CRC[6][b[9] as usize]
            ^ CRC[5][b[10] as usize]
            ^ CRC[4][b[11] as usize]
            ^ CRC[3][b[12] as usize]
            ^ CRC[2][b[13] as usize]
            ^ CRC[1][b[14] as usize]
            ^ CRC[0][b[15] as usize];
    }
    for &b in rest {
        c = CRC[0][((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c
}

/// Adler-32 of `data`.
pub(crate) fn adler32(data: &[u8]) -> u32 {
    adler32_continue(1, data)
}

/// Adler-32 of `data` after bytes whose checksum is `before`; 1 if there are none.
pub(crate) fn adler32_continue(before: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    let (before, data) = crate::x86::adler32(before, data);
    adler32_portable(before, data)
}

fn adler32_portable(before: u32, data: &[u8]) -> u32 {
    const MOD: u64 = 65521;
    const LANES: usize = 32;
    // Few enough blocks for sums of bytes to fit 16 bits, which vectorises best.
    const RUN: usize = LANES * 128;
    let (mut a, mut b) = (before as u64 & 0xFFFF, before as u64 >> 16);
    for run in data.chunks(RUN) {
        let (blocks, rest) = run.as_chunks::<LANES>();
        // b adds up a after every byte. So a byte counts in b once for itself
        // and once for each byte after it: those of its block, going by its
        // column, and those of the blocks that follow.
        let mut columns = [0u16; LANES];
        let (mut sum, mut sums_before) = (0u64, 0u64);
        for block in blocks {
            sums_before += sum;
            let mut block_sum = 0u16;
            for &v in block {
                block_sum += v as u16;
            }
            for (column, &v) in columns.iter_mut().zip(block) {
                *column += v as u16;
            }
            sum += block_sum as u64;
        }
        b += LANES as u64 * (a * blocks.len() as u64 + sums_before);
        for (i, &column) in columns.iter().enumerate() {
            b += column as u64 * (LANES - i) as u64;
        }
        a += sum;
        for &v in rest {
            a += v as u64;
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16 | a) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        let mut c = Crc32::new();
        c.update(b"123456789");
        assert_eq!(c.finish(), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert_eq!(adler32(b""), 1);
    }

    #[test]
    fn every_length_and_implementation_agrees() {
        let data: Vec<u8> = (0..600u32).map(|i| ((i * i) >> 3) as u8).collect();
        for len in 0..data.len() {
            let data = &data[len / 7..len];
            let mut crc = Crc32::new();
            crc.update(data);
            assert_eq!(crc.0, crc_continue(!0, data), "{len}");
            assert_eq!(adler32(data), adler32_portable(1, data), "{len}");
        }
    }

    #[test]
    fn blocks_match_bytewise() {
        let data = vec![0xFFu8; 100_003];
        let (mut a, mut b) = (1u64, 0u64);
        for &v in &data {
            a = (a + v as u64) % 65521;
            b = (b + a) % 65521;
        }
        assert_eq!(adler32(&data) as u64, b << 16 | a);
        assert_eq!(adler32_portable(1, &data) as u64, b << 16 | a);
        let first = adler32(&data[..777]);
        assert_eq!(adler32_continue(first, &data[777..]), adler32(&data));
        let mut whole = Crc32::new();
        whole.update(&data);
        let mut split = Crc32::new();
        for piece in data.chunks(7) {
            split.update(piece);
        }
        assert_eq!(whole.finish(), split.finish());
    }
}

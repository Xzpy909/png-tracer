#![allow(dead_code)] // Each test binary uses a part of this.

use png_tracer::{ColorType, Info, Transparency};

/// A small generator of repeatable noise.
pub struct Noise(pub u64);

impl Noise {
    pub fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405_7B7E_F767_814F);
        (self.0 >> 32) as u32
    }

    pub fn below(&mut self, n: usize) -> usize {
        self.next() as usize % n
    }
}

/// CRC-32 of samples as big-endian bytes.
pub fn crc(samples: &[u16]) -> u32 {
    let mut c = !0u32;
    for b in samples.iter().flat_map(|v| v.to_be_bytes()) {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ c >> 1 } else { c >> 1 };
        }
    }
    !c
}

/// Every color type with every bit depth it allows.
pub fn formats() -> Vec<(ColorType, u8)> {
    use ColorType::*;
    [Gray, Rgb, Indexed, GrayAlpha, Rgba]
        .into_iter()
        .flat_map(|c| [1, 2, 4, 8, 16].map(|d| (c, d)))
        .filter(|(c, d)| c.allows_depth(*d))
        .collect()
}

/// An image that is part gradient, part flat and part noise.
pub fn picture(width: u32, height: u32, color_type: ColorType, depth: u8) -> (Info, Vec<u8>) {
    let mut info = Info::new(width, height, color_type, depth);
    if color_type == ColorType::Indexed {
        info.palette = (0..1u32 << depth)
            .map(|i| [(i * 37) as u8, (i * 11 + 5) as u8, (255 - i) as u8])
            .collect();
        info.transparency = Some(Transparency::Palette(vec![0, 128]));
    }
    let mut noise = Noise(width as u64 * 31 + height as u64);
    let mut data = Vec::new();
    let max = (1u32 << depth) - 1;
    for y in 0..height {
        let (mut byte, mut filled) = (0u8, 0);
        for x in 0..width {
            for c in 0..color_type.channels() as u32 {
                let v = match (x / 16 + y / 16) % 3 {
                    0 => (x * 3 + y * 5) * (c + 1) * max.div_ceil(256),
                    1 => max / (c + 1),
                    _ => noise.next(),
                } & max;
                match depth {
                    16 => data.extend_from_slice(&(v as u16).to_be_bytes()),
                    8 => data.push(v as u8),
                    _ => {
                        byte = byte << depth | v as u8;
                        filled += depth;
                        if filled == 8 {
                            data.push(byte);
                            (byte, filled) = (0, 0);
                        }
                    }
                }
            }
        }
        if filled > 0 {
            data.push(byte << (8 - filled));
        }
    }
    (info, data)
}

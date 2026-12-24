//! Decoded images and their conversion to common pixel formats.

use crate::info::{ColorType, Info, Transparency};
use crate::interlace::get_sample;

/// A decoded image.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    /// Size, format and metadata.
    pub info: Info,
    /// The pixels as PNG stores them: rows from top to bottom, each of
    /// [`Info::row_bytes`] bytes. Samples of 16 bits are big-endian; samples of
    /// fewer than 8 bits are packed with the leftmost pixel in the high bits.
    pub data: Vec<u8>,
    /// Whether a [tolerant](crate::Decoder::tolerant) decoder found damage, so
    /// that pixels may be wrong or missing.
    pub damaged: bool,
}

impl Image {
    /// Converts to red, green, blue, alpha with 8 bits each, which is what most
    /// graphics interfaces take. Alpha is not premultiplied.
    pub fn to_rgba8(&self) -> Vec<u8> {
        rgba8(&self.info, self.info.width, self.info.height, &self.data)
    }

    /// Like [`Image::to_rgba8`], without a copy if the image already is in that format.
    pub fn into_rgba8(self) -> Vec<u8> {
        if self.info.color_type == ColorType::Rgba && self.info.bit_depth == 8 {
            self.data
        } else {
            self.to_rgba8()
        }
    }

    /// Converts to red, green, blue, alpha with 16 bits each. Loses nothing.
    pub fn to_rgba16(&self) -> Vec<u16> {
        rgba16(&self.info, self.info.width, self.info.height, &self.data)
    }
}

/// Samples in an RGBA picture. Saturates, which no allocation survives.
pub(crate) fn rgba_len(width: u32, height: u32) -> usize {
    usize::try_from(width as u128 * height as u128 * 4).unwrap_or(usize::MAX)
}

/// Scales 16 bits to 8, rounding to nearest.
fn scale_16_to_8(v: u16) -> u8 {
    ((v as u32 * 255 + 32895) >> 16) as u8
}

/// The colors of all values of a gray or indexed sample of up to 8 bits.
fn lookup_table(info: &Info) -> [[u8; 4]; 256] {
    let mut table = [[0, 0, 0, 255]; 256];
    if info.color_type == ColorType::Indexed {
        for (entry, color) in table.iter_mut().zip(&info.palette) {
            entry[..3].copy_from_slice(color);
        }
        if let Some(Transparency::Palette(alpha)) = &info.transparency {
            for (entry, &a) in table.iter_mut().zip(alpha) {
                entry[3] = a;
            }
        }
    } else {
        let max = (1usize << info.bit_depth) - 1;
        for (v, entry) in table.iter_mut().enumerate().take(max + 1) {
            let gray = (v * 255 / max) as u8;
            *entry = [gray, gray, gray, 255];
        }
        if let Some(Transparency::Gray(key)) = info.transparency {
            if let Some(entry) = table.get_mut(key as usize) {
                entry[3] = 0;
            }
        }
    }
    table
}

fn is_lookup(info: &Info) -> bool {
    matches!(info.color_type, ColorType::Gray | ColorType::Indexed) && info.bit_depth <= 8
}

/// Expands rows of samples through a table.
fn expand<T: Copy>(
    info: &Info,
    width: u32,
    data: &[u8],
    out: &mut [[T; 4]],
    table: &[[T; 4]; 256],
) {
    let bits = info.bit_depth as usize;
    let width = width as usize;
    if bits == 8 {
        for (to, &v) in out.iter_mut().zip(data) {
            *to = table[v as usize];
        }
        return;
    }
    let row_bytes = (width * bits).div_ceil(8);
    for (to, row) in out.chunks_exact_mut(width).zip(data.chunks_exact(row_bytes)) {
        for (i, to) in to.iter_mut().enumerate() {
            *to = table[get_sample(row, i, bits) as usize];
        }
    }
}

fn u16_at(pair: &[u8]) -> u16 {
    u16::from_be_bytes([pair[0], pair[1]])
}

/// The transparent color of an RGB image.
fn rgb_key(info: &Info) -> Option<[u16; 3]> {
    match info.transparency {
        Some(Transparency::Rgb(key)) => Some(key),
        _ => None,
    }
}

/// Converts `width` x `height` pixels in the format of `info`.
pub(crate) fn rgba8(info: &Info, width: u32, height: u32, data: &[u8]) -> Vec<u8> {
    if info.color_type == ColorType::Rgba && info.bit_depth == 8 {
        return data.to_vec();
    }
    let mut bytes = vec![0; rgba_len(width, height)];
    let out = bytes.as_chunks_mut::<4>().0;
    if is_lookup(info) {
        expand(info, width, data, out, &lookup_table(info));
        return bytes;
    }
    if info.bit_depth == 8 {
        match info.color_type {
            ColorType::Rgb => {
                for (to, &[r, g, b]) in out.iter_mut().zip(data.as_chunks().0) {
                    *to = [r, g, b, 255];
                }
                if let Some(key) = rgb_key(info) {
                    for to in out.iter_mut() {
                        if [to[0] as u16, to[1] as u16, to[2] as u16] == key {
                            to[3] = 0;
                        }
                    }
                }
            }
            _ => {
                for (to, &[v, a]) in out.iter_mut().zip(data.as_chunks().0) {
                    *to = [v, v, v, a];
                }
            }
        }
        return bytes;
    }
    wide(info, data, out, |c| c.map(scale_16_to_8));
    bytes
}

/// Converts `width` x `height` pixels in the format of `info`.
fn rgba16(info: &Info, width: u32, height: u32, data: &[u8]) -> Vec<u16> {
    let mut samples = vec![0; rgba_len(width, height)];
    let out = samples.as_chunks_mut::<4>().0;
    if is_lookup(info) {
        let table = lookup_table(info).map(|c| c.map(|v| v as u16 * 257));
        expand(info, width, data, out, &table);
    } else if info.bit_depth == 8 {
        for (to, from) in out.iter_mut().zip(rgba8(info, width, height, data).as_chunks::<4>().0) {
            *to = from.map(|v| v as u16 * 257);
        }
    } else {
        wide(info, data, out, |c| c);
    }
    samples
}

/// Converts images with 16 bits per sample.
fn wide<T>(info: &Info, data: &[u8], out: &mut [[T; 4]], convert: impl Fn([u16; 4]) -> [T; 4]) {
    let gray_key = match info.transparency {
        Some(Transparency::Gray(key)) => Some(key),
        _ => None,
    };
    let rgb_key = rgb_key(info);
    let alpha = |transparent: bool| if transparent { 0 } else { 0xFFFF };
    for (to, p) in out.iter_mut().zip(data.chunks_exact(info.color_type.channels() * 2)) {
        *to = convert(match info.color_type {
            ColorType::Gray | ColorType::Indexed => {
                let v = u16_at(p);
                [v, v, v, alpha(Some(v) == gray_key)]
            }
            ColorType::GrayAlpha => {
                let v = u16_at(p);
                [v, v, v, u16_at(&p[2..])]
            }
            ColorType::Rgb => {
                let c = [u16_at(p), u16_at(&p[2..]), u16_at(&p[4..])];
                [c[0], c[1], c[2], alpha(Some(c) == rgb_key)]
            }
            ColorType::Rgba => [u16_at(p), u16_at(&p[2..]), u16_at(&p[4..]), u16_at(&p[6..])],
        });
    }
}

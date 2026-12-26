//! Decoded images and their conversion to common pixel formats.

use crate::info::{row_bytes, ColorType, Info, Transparency};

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

    /// Like [`Image::to_rgba8`], but uses the memory of this image. If all you need
    /// is this format, [`Decoder::decode_rgba8`](crate::Decoder::decode_rgba8) is faster.
    pub fn into_rgba8(self) -> Vec<u8> {
        let from_row = self.info.row_bytes();
        if from_row == 0 || self.data.len() != from_row * self.info.height as usize {
            // Not an image that came from here.
            return self.to_rgba8();
        }
        let Image { info, mut data, .. } = self;
        let to_row = rgba_len(info.width, 1);
        let mut row = Vec::with_capacity(from_row);
        let converter = ToRgba8::new(&info);
        let mut convert = |data: &mut [u8], y: usize| {
            row.clear();
            row.extend_from_slice(&data[y * from_row..][..from_row]);
            converter.convert(&row, data[y * to_row..][..to_row].as_chunks_mut().0);
        };
        // In place, in an order that overwrites no row that is still needed.
        if converter.is_identity() {
            return data;
        }
        if from_row <= to_row {
            data.resize(rgba_len(info.width, info.height), 0);
            (0..info.height as usize).rev().for_each(|y| convert(&mut data, y));
        } else {
            (0..info.height as usize).for_each(|y| convert(&mut data, y));
            data.truncate(rgba_len(info.width, info.height));
            data.shrink_to_fit();
        }
        data
    }

    /// Converts to red, green, blue, alpha with 16 bits each. Loses nothing.
    pub fn to_rgba16(&self) -> Vec<u16> {
        rgba16(&self.info, self.info.width, self.info.height, &self.data)
    }
}

/// An image decoded to red, green, blue, alpha with 8 bits each.
/// [`Decoder::decode_rgba8`](crate::Decoder::decode_rgba8) makes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Rgba8Image {
    /// Size, format and metadata of the file. The format is that of the file,
    /// not that of `data`.
    pub info: Info,
    /// Four bytes per pixel, rows from top to bottom. Alpha is not premultiplied.
    pub data: Vec<u8>,
    /// See [`Image::damaged`].
    pub damaged: bool,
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

/// Expands a row of samples through a table.
fn expand<T: Copy>(bits: u8, row: &[u8], out: &mut [[T; 4]], table: &[[T; 4]; 256]) {
    match bits {
        1 => expand_packed::<T, 1, 8>(row, out, table),
        2 => expand_packed::<T, 2, 4>(row, out, table),
        4 => expand_packed::<T, 4, 2>(row, out, table),
        _ => {
            for (to, &v) in out.iter_mut().zip(row) {
                *to = table[v as usize];
            }
        }
    }
}

/// The same for `COUNT` samples of `BITS` bits in each byte.
fn expand_packed<T: Copy, const BITS: usize, const COUNT: usize>(
    row: &[u8],
    out: &mut [[T; 4]],
    table: &[[T; 4]; 256],
) {
    let table = &table[..1 << BITS];
    let sample =
        |byte: u8, i: usize| table[byte as usize >> (8 - BITS - i * BITS) & ((1 << BITS) - 1)];
    let (whole, rest) = out.as_chunks_mut::<COUNT>();
    for (to, &byte) in whole.iter_mut().zip(row) {
        *to = std::array::from_fn(|i| sample(byte, i));
    }
    if let Some(&byte) = row.get(whole.len()) {
        for (i, to) in rest.iter_mut().enumerate() {
            *to = sample(byte, i);
        }
    }
}

/// The transparent color of an RGB image.
fn rgb_key(info: &Info) -> Option<[u16; 3]> {
    match info.transparency {
        Some(Transparency::Rgb(key)) => Some(key),
        _ => None,
    }
}

/// Converts rows from the format of an image to RGBA with 8 bits each.
pub(crate) struct ToRgba8<'a> {
    info: &'a Info,
    /// Colors by sample, for formats with few of them.
    table: Option<Box<[[u8; 4]; 256]>>,
}

impl<'a> ToRgba8<'a> {
    pub fn new(info: &'a Info) -> Self {
        let plain = info.color_type == ColorType::Gray && info.transparency.is_none();
        let lookup = is_lookup(info) && !(plain && info.bit_depth == 8);
        ToRgba8 { info, table: lookup.then(|| Box::new(lookup_table(info))) }
    }

    /// Whether the image is in that format already.
    pub fn is_identity(&self) -> bool {
        self.info.color_type == ColorType::Rgba && self.info.bit_depth == 8
    }

    pub fn convert(&self, row: &[u8], out: &mut [[u8; 4]]) {
        if let Some(table) = &self.table {
            return expand(self.info.bit_depth, row, out, table);
        }
        if self.info.bit_depth == 16 {
            return wide(self.info, row, out, |c| c.map(scale_16_to_8));
        }
        match self.info.color_type {
            ColorType::Gray | ColorType::Indexed => gray_to_rgba(row, out),
            ColorType::Rgba => out.as_flattened_mut().copy_from_slice(row),
            ColorType::Rgb => {
                rgb_to_rgba(row, out);
                if let Some(key) = rgb_key(self.info) {
                    for to in out {
                        if [to[0] as u16, to[1] as u16, to[2] as u16] == key {
                            to[3] = 0;
                        }
                    }
                }
            }
            ColorType::GrayAlpha => {
                for (to, &[v, a]) in out.iter_mut().zip(row.as_chunks().0) {
                    *to = [v, v, v, a];
                }
            }
        }
    }
}

/// Adds an opaque alpha to each pixel.
fn rgb_to_rgba(row: &[u8], out: &mut [[u8; 4]]) {
    #[cfg(target_arch = "x86_64")]
    let (row, out) = crate::x86::rgb_to_rgba(row, out);
    for (to, &[r, g, b]) in out.iter_mut().zip(row.as_chunks().0) {
        *to = [r, g, b, 255];
    }
}

/// Turns gray values into opaque pixels.
fn gray_to_rgba(row: &[u8], out: &mut [[u8; 4]]) {
    #[cfg(target_arch = "x86_64")]
    let (row, out) = crate::x86::gray_to_rgba(row, out);
    for (to, &v) in out.iter_mut().zip(row) {
        *to = [v, v, v, 255];
    }
}

/// Converts `width` x `height` pixels in the format of `info`.
pub(crate) fn rgba8(info: &Info, width: u32, height: u32, data: &[u8]) -> Vec<u8> {
    let converter = ToRgba8::new(info);
    if converter.is_identity() {
        return data.to_vec();
    }
    let mut out = vec![0; rgba_len(width, height)];
    if !out.is_empty() {
        let rows = data.chunks_exact(row_bytes(width, info.bits_per_pixel()));
        for (to, from) in out.chunks_exact_mut(rgba_len(width, 1)).zip(rows) {
            converter.convert(from, to.as_chunks_mut().0);
        }
    }
    out
}

/// Converts `width` x `height` pixels in the format of `info`.
fn rgba16(info: &Info, width: u32, height: u32, data: &[u8]) -> Vec<u16> {
    let mut samples = vec![0; rgba_len(width, height)];
    if samples.is_empty() {
        return samples;
    }
    let table = is_lookup(info).then(|| lookup_table(info).map(|c| c.map(|v| v as u16 * 257)));
    let converter = ToRgba8::new(info);
    let mut narrow = vec![[0; 4]; width as usize];
    let rows = data.chunks_exact(row_bytes(width, info.bits_per_pixel()));
    for (to, from) in samples.chunks_exact_mut(rgba_len(width, 1)).zip(rows) {
        let to = to.as_chunks_mut::<4>().0;
        if let Some(table) = &table {
            expand(info.bit_depth, from, to, table);
        } else if info.bit_depth == 8 {
            converter.convert(from, &mut narrow);
            for (to, from) in to.iter_mut().zip(&narrow) {
                *to = from.map(|v| v as u16 * 257);
            }
        } else {
            wide(info, from, to, |c| c);
        }
    }
    samples
}

/// Converts pixels with 16 bits per sample.
#[inline(always)]
fn wide<T>(info: &Info, row: &[u8], out: &mut [[T; 4]], convert: impl Fn([u16; 4]) -> [T; 4]) {
    #[inline(always)]
    fn each<T, const N: usize>(row: &[u8], out: &mut [[T; 4]], f: impl Fn([u16; N]) -> [T; 4]) {
        let samples = row.as_chunks::<2>().0;
        for (to, pixel) in out.iter_mut().zip(samples.as_chunks::<N>().0) {
            *to = f(pixel.map(u16::from_be_bytes));
        }
    }
    let alpha = |transparent: bool| if transparent { 0 } else { 0xFFFF };
    match info.color_type {
        ColorType::Gray | ColorType::Indexed => match info.transparency {
            Some(Transparency::Gray(key)) => {
                each(row, out, |[v]| convert([v, v, v, alpha(v == key)]));
            }
            _ => each(row, out, |[v]| convert([v, v, v, 0xFFFF])),
        },
        ColorType::GrayAlpha => each(row, out, |[v, a]| convert([v, v, v, a])),
        ColorType::Rgb => match rgb_key(info) {
            Some(key) => each(row, out, |c: [u16; 3]| convert([c[0], c[1], c[2], alpha(c == key)])),
            None => each(row, out, |[r, g, b]| convert([r, g, b, 0xFFFF])),
        },
        ColorType::Rgba => each(row, out, convert),
    }
}

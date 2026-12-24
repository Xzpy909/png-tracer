//! Finding more compact formats that decode to the same colors.

use crate::image::rgba8;
use crate::info::*;
use crate::interlace::set_sample;
use std::borrow::Cow;

type Variant<'a> = (Cow<'a, Info>, Cow<'a, [u8]>);

/// Formats worth compressing the image in, most promising first. Empty if it
/// is best left alone. Without `all` there is at most one.
pub(crate) fn variants<'a>(info: &'a Info, pixels: &'a [u8], all: bool) -> Vec<Variant<'a>> {
    // What depends on the format is adapted where that is simple.
    let mut adapted = Cow::Borrowed(info);
    if says_nothing(info) {
        adapted.to_mut().metadata.significant_bits.clear();
    }
    let m = &adapted.metadata;
    let background = match background_color(info) {
        Ok(color) => color,
        Err(NotEightBits) => return Vec::new(),
    };
    let tied = !m.significant_bits.is_empty()
        || m.other.iter().any(|c| c.kind == *b"hIST")
        || (!info.palette.is_empty() && info.color_type != ColorType::Indexed);
    if tied {
        return Vec::new();
    }
    let original = (info, pixels);
    let info = &*adapted;
    // A profile describes either gray or color images.
    let may_change_gray = m.icc_profile.is_none() && m.cicp.is_none();
    let is_gray_type = matches!(info.color_type, ColorType::Gray | ColorType::GrayAlpha);

    if info.bit_depth == 16 && !pixels.as_chunks::<2>().0.iter().all(|[hi, lo]| hi == lo) {
        if background.is_some() {
            return Vec::new();
        }
        return reduce_wide(info, pixels, may_change_gray).into_iter().collect();
    }
    let rgba = if info.bit_depth == 16 {
        let Some(narrow) = narrowed(info) else { return Vec::new() };
        let bytes: Vec<u8> = pixels.as_chunks::<2>().0.iter().map(|p| p[0]).collect();
        rgba8(&narrow, info.width, info.height, &bytes)
    } else {
        rgba8(info, info.width, info.height, pixels)
    };
    let rgba = rgba.as_chunks::<4>().0;

    let mut variants: Vec<(Info, Vec<u8>)> = Vec::new();
    let gray = rgba.iter().all(|&[r, g, b, _]| r == g && g == b)
        && background.is_none_or(|[r, g, b]| r == g && g == b);
    if gray == is_gray_type || may_change_gray {
        variants.push(direct(info, rgba, gray, background));
    }
    if !is_gray_type || may_change_gray {
        variants.extend(indexed(info, rgba, background));
    }
    if info.color_type == ColorType::Indexed || info.bit_depth < 8 {
        // The palette's order may have a point.
        let original = (original.0.clone(), original.1.to_vec());
        if !variants.contains(&original) {
            variants.push(original);
        }
    }
    let size = |(info, pixels): &(Info, Vec<u8>)| pixels.len() + info.palette.len() * 4;
    variants.sort_by_key(size);
    if !all {
        variants.truncate(1);
    }
    // Something much larger before compression is not going to win after it,
    // unless the image is so small that a palette weighs in.
    let limit = variants.first().map_or(0, |v| 2 * size(v)).max(1 << 16);
    variants.retain(|v| size(v) < limit);
    variants.into_iter().map(|(info, pixels)| (Cow::Owned(info), Cow::Owned(pixels))).collect()
}

/// Whether the significant bits are just all there are.
fn says_nothing(info: &Info) -> bool {
    let depth = if info.color_type == ColorType::Indexed { 8 } else { info.bit_depth };
    info.metadata.significant_bits.iter().all(|&b| b == depth)
}

struct NotEightBits;

/// The background as 8-bit RGB, if there is one.
fn background_color(info: &Info) -> Result<Option<[u8; 3]>, NotEightBits> {
    let max = (1u32 << info.bit_depth) - 1;
    let scale = |v: u16| {
        let scaled = v as u32 * 255;
        if scaled.is_multiple_of(max) {
            Ok((scaled / max) as u8)
        } else {
            Err(NotEightBits)
        }
    };
    Ok(match info.metadata.background {
        None => None,
        Some(Background::Gray(v)) => Some([scale(v)?; 3]),
        Some(Background::Rgb([r, g, b])) => Some([scale(r)?, scale(g)?, scale(b)?]),
        Some(Background::Index(i)) => Some(*info.palette.get(i as usize).ok_or(NotEightBits)?),
    })
}

fn with_format(info: &Info, color_type: ColorType, bit_depth: u8) -> Info {
    Info { color_type, bit_depth, palette: Vec::new(), transparency: None, ..info.clone() }
}

/// The description of a 16-bit image after dropping the low bytes, which equal
/// the high ones.
fn narrowed(info: &Info) -> Option<Info> {
    let mut narrow = with_format(info, info.color_type, 8);
    // A key that is not such a doubled byte matches no pixel.
    let byte = |v: u16| (v >> 8 == v & 0xFF).then_some(v >> 8);
    narrow.transparency = match info.transparency {
        Some(Transparency::Gray(v)) => byte(v).map(Transparency::Gray),
        Some(Transparency::Rgb([r, g, b])) => match (byte(r), byte(g), byte(b)) {
            (Some(r), Some(g), Some(b)) => Some(Transparency::Rgb([r, g, b])),
            _ => None,
        },
        Some(Transparency::Palette(_)) => return None,
        None => None,
    };
    Some(narrow)
}

/// Drops channels of an image that needs its 16 bits.
fn reduce_wide<'a>(info: &Info, pixels: &[u8], may_change_gray: bool) -> Option<Variant<'a>> {
    let channels = info.color_type.channels();
    let rows = || pixels.chunks_exact(channels * 2);
    let has_alpha = matches!(info.color_type, ColorType::GrayAlpha | ColorType::Rgba);
    let has_color = matches!(info.color_type, ColorType::Rgb | ColorType::Rgba);
    let drop_alpha = has_alpha && rows().all(|p| p[channels * 2 - 2..] == [0xFF, 0xFF]);
    let drop_color = has_color
        && may_change_gray
        && info.transparency.is_none()
        && rows().all(|p| p[..2] == p[2..4] && p[..2] == p[4..6]);
    if !drop_alpha && !drop_color {
        return None;
    }
    let color = if has_color && !drop_color { 0..6 } else { 0..2 };
    let alpha = if has_alpha && !drop_alpha { channels * 2 - 2..channels * 2 } else { 0..0 };
    let color_type = match (color.len(), alpha.len()) {
        (6, 0) => ColorType::Rgb,
        (6, _) => ColorType::Rgba,
        (_, 0) => ColorType::Gray,
        _ => ColorType::GrayAlpha,
    };
    let data =
        rows().flat_map(|p| p[color.clone()].iter().chain(&p[alpha.clone()])).copied().collect();
    let mut reduced = with_format(info, color_type, 16);
    reduced.transparency = info.transparency.clone();
    Some((Cow::Owned(reduced), Cow::Owned(data)))
}

/// Stores the colors themselves, in as few channels and bits as they allow.
fn direct(
    info: &Info,
    rgba: &[[u8; 4]],
    gray: bool,
    background: Option<[u8; 3]>,
) -> (Info, Vec<u8>) {
    let opaque = rgba.iter().all(|p| p[3] == 255);
    let key = if opaque { None } else { transparent_color(rgba) };
    let has_alpha = !opaque && key.is_none();
    if !gray {
        let color_type = if has_alpha { ColorType::Rgba } else { ColorType::Rgb };
        let mut info = with_format(info, color_type, 8);
        info.transparency = key.map(|c| Transparency::Rgb(c.map(u16::from)));
        info.metadata.background = background.map(|c| Background::Rgb(c.map(u16::from)));
        let data = if has_alpha {
            rgba.as_flattened().to_vec()
        } else {
            rgba.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect()
        };
        return (info, data);
    }
    if has_alpha {
        let data = rgba.iter().flat_map(|&[v, _, _, a]| [v, a]).collect();
        let mut info = with_format(info, ColorType::GrayAlpha, 8);
        info.metadata.background = background.map(|c| Background::Gray(c[0] as u16));
        return (info, data);
    }
    // Levels of n bits, spread over 0 to 255, are multiples of 255 / (2^n - 1).
    let depth = [(1, 255), (2, 85), (4, 17), (8, 1)].into_iter().find(|&(_, step)| {
        let fits = |v: u8| v.is_multiple_of(step);
        rgba.iter().all(|p| fits(p[0])) && background.is_none_or(|c| fits(c[0]))
    });
    let (depth, step) = depth.expect("everything is a multiple of one");
    let mut info = with_format(info, ColorType::Gray, depth);
    info.transparency = key.map(|c| Transparency::Gray((c[0] / step) as u16));
    info.metadata.background = background.map(|c| Background::Gray((c[0] / step) as u16));
    let samples = rgba.iter().map(|p| p[0] / step);
    let data = pack(info.width, depth, samples);
    (info, data)
}

/// The color of all transparent pixels, if they have the same one, no opaque
/// pixel has it, and there are no half-transparent pixels.
fn transparent_color(rgba: &[[u8; 4]]) -> Option<[u8; 3]> {
    let &[r, g, b, _] = rgba.iter().find(|p| p[3] == 0)?;
    let fits = |p: &[u8; 4]| match p[3] {
        0 => p[..3] == [r, g, b],
        255 => p[..3] != [r, g, b],
        _ => false,
    };
    rgba.iter().all(fits).then_some([r, g, b])
}

/// Stores indices into a palette, if there are at most 256 colors.
fn indexed(info: &Info, rgba: &[[u8; 4]], background: Option<[u8; 3]>) -> Option<(Info, Vec<u8>)> {
    let mut colors = Colors::new();
    let mut last = None;
    for &p in rgba {
        if last != Some(p) {
            colors.find_or_add(p)?;
            last = Some(p);
        }
    }
    if let Some([r, g, b]) = background {
        // Any entry of that color will do, whatever its alpha.
        if !colors.list.iter().any(|c| c[..3] == [r, g, b]) {
            colors.find_or_add([r, g, b, 255])?;
        }
    }
    // Transparent colors first keeps tRNS short; similar ones next to each
    // other helps the compression.
    let mut order: Vec<u16> = (0..colors.list.len() as u16).collect();
    order.sort_by_key(|&i| {
        let c = colors.list[i as usize];
        let brightness = c[0] as u32 * 299 + c[1] as u32 * 587 + c[2] as u32 * 114;
        (c[3] == 255, brightness, c)
    });
    let mut rank = [0u8; 256];
    for (new, &old) in order.iter().enumerate() {
        rank[old as usize] = new as u8;
    }

    let depth = match order.len() {
        0..=2 => 1,
        3..=4 => 2,
        5..=16 => 4,
        _ => 8,
    };
    let mut info = with_format(info, ColorType::Indexed, depth);
    let sorted = order.iter().map(|&i| colors.list[i as usize]);
    info.palette = sorted.clone().map(|[r, g, b, _]| [r, g, b]).collect();
    info.metadata.background = background.map(|color| {
        let i = info.palette.iter().position(|c| *c == color).expect("added above");
        Background::Index(i as u8)
    });
    let alpha: Vec<u8> = sorted.map(|c| c[3]).take_while(|&a| a != 255).collect();
    info.transparency = (!alpha.is_empty()).then_some(Transparency::Palette(alpha));

    let mut last = (rgba[0], rank[colors.find_or_add(rgba[0])?]);
    let samples = rgba.iter().map(|&p| {
        if p != last.0 {
            last = (p, rank[colors.find_or_add(p).expect("all were added")]);
        }
        last.1
    });
    let data = pack(info.width, depth, samples);
    Some((info, data))
}

/// Packs samples into rows that start at byte boundaries.
fn pack(width: u32, depth: u8, samples: impl Iterator<Item = u8>) -> Vec<u8> {
    if depth == 8 {
        return samples.collect();
    }
    let row = row_bytes(width, depth as usize);
    let mut data = Vec::new();
    for (i, v) in samples.enumerate() {
        let x = i % width as usize;
        if x == 0 {
            data.resize(data.len() + row, 0);
        }
        let start = data.len() - row;
        set_sample(&mut data[start..], x, depth as usize, v);
    }
    data
}

/// A set of up to 256 colors, by order of appearance.
struct Colors {
    list: Vec<[u8; 4]>,
    /// Open addressing; zero is free, others are index + 1.
    slots: [u16; 1024],
}

impl Colors {
    fn new() -> Self {
        Colors { list: Vec::with_capacity(256), slots: [0; 1024] }
    }

    fn find_or_add(&mut self, color: [u8; 4]) -> Option<usize> {
        let mut slot = (u32::from_le_bytes(color).wrapping_mul(0x9E37_79B1) >> 22) as usize;
        loop {
            match self.slots[slot] {
                0 => break,
                i if self.list[i as usize - 1] == color => return Some(i as usize - 1),
                _ => slot = (slot + 1) % 1024,
            }
        }
        if self.list.len() == 256 {
            return None;
        }
        self.list.push(color);
        self.slots[slot] = self.list.len() as u16;
        Some(self.list.len() - 1)
    }
}

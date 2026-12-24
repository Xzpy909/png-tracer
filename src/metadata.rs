//! Reading and writing the ancillary chunks. PNG clause 11.3.

use crate::chunk::{self, MAX_LENGTH};
use crate::deflate::{zlib_compress_to, zlib_decompress, Effort};
use crate::info::*;
use crate::EncodeError;

/// Reads big-endian fields one after another.
struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take().map(|[b]| b)
    }

    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_be_bytes)
    }

    fn end(&self) -> Option<()> {
        self.0.is_empty().then_some(())
    }
}

/// Splits at the first zero byte.
fn split_zero(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = data.iter().position(|&b| b == 0)?;
    Some((&data[..i], &data[i + 1..]))
}

fn from_latin1(data: &[u8]) -> String {
    data.iter().map(|&b| b as char).collect()
}

fn to_latin1(text: &str) -> Option<Vec<u8>> {
    text.chars().map(|c| u8::try_from(c as u32).ok()).collect()
}

/// Splits off a keyword and its terminator.
fn keyword(data: &[u8]) -> Option<(String, &[u8])> {
    let (keyword, rest) = split_zero(data)?;
    matches!(keyword.len(), 1..=79).then(|| (from_latin1(keyword), rest))
}

/// Files may expand to this many bytes of text and profiles in total.
pub(crate) const EXPANSION_LIMIT: usize = 64 << 20;

/// Reads ancillary chunks into an [`Info`].
pub(crate) struct Reader {
    pub position: ChunkPosition,
    /// Bytes of compressed metadata that may still be expanded.
    budget: usize,
}

impl Reader {
    pub fn new() -> Self {
        Reader { position: ChunkPosition::BeforePalette, budget: EXPANSION_LIMIT }
    }

    /// Takes in a chunk. Malformed, misplaced and repeated ones are ignored:
    /// the image can be shown without them.
    pub fn read(&mut self, kind: [u8; 4], data: &[u8], info: &mut Info) {
        // None means "ignored", which is not of interest to anyone.
        let _ = self.try_read(kind, data, info);
    }

    fn try_read(&mut self, kind: [u8; 4], data: &[u8], info: &mut Info) -> Option<()> {
        let mut f = Fields(data);
        let before_pixels = self.position < ChunkPosition::AfterPixels;
        // Color space chunks belong before the palette, but one after it is
        // just as clear.
        let m = &mut info.metadata;
        match &kind {
            b"cICP" if before_pixels && m.cicp.is_none() => {
                let [primaries, transfer, matrix, range @ (0 | 1)] = f.take()? else {
                    return None;
                };
                f.end()?;
                m.cicp = Some(Cicp { primaries, transfer, matrix, full_range: range == 1 });
            }
            b"iCCP" if before_pixels && m.icc_profile.is_none() => {
                let (name, rest) = keyword(data)?;
                let data = self.expand(rest)?;
                m.icc_profile = Some(IccProfile { name, data });
            }
            b"sRGB" if before_pixels && m.srgb.is_none() => {
                let intent = match f.u8()? {
                    0 => RenderingIntent::Perceptual,
                    1 => RenderingIntent::RelativeColorimetric,
                    2 => RenderingIntent::Saturation,
                    3 => RenderingIntent::AbsoluteColorimetric,
                    _ => return None,
                };
                f.end()?;
                m.srgb = Some(intent);
            }
            b"gAMA" if before_pixels && m.gamma.is_none() => {
                let gamma = f.u32()?;
                f.end()?;
                m.gamma = (gamma != 0).then_some(gamma);
            }
            b"cHRM" if before_pixels && m.chromaticities.is_none() => {
                let mut point = || Some([f.u32()?, f.u32()?]);
                let (white, red, green, blue) = (point()?, point()?, point()?, point()?);
                f.end()?;
                m.chromaticities = Some(Chromaticities { white, red, green, blue });
            }
            b"mDCV" if before_pixels && m.mastering_display.is_none() => {
                let mut point = || Some([f.u16()?, f.u16()?]);
                let primaries = [point()?, point()?, point()?];
                let white = point()?;
                let (max_luminance, min_luminance) = (f.u32()?, f.u32()?);
                f.end()?;
                m.mastering_display =
                    Some(MasteringDisplay { primaries, white, max_luminance, min_luminance });
            }
            b"cLLI" if before_pixels && m.content_light.is_none() => {
                let (max_content, max_frame_average) = (f.u32()?, f.u32()?);
                f.end()?;
                m.content_light = Some(ContentLight { max_content, max_frame_average });
            }
            b"sBIT" if before_pixels && m.significant_bits.is_empty() => {
                if significant_bits_fit(info.color_type, info.bit_depth, data) {
                    m.significant_bits = data.to_vec();
                }
            }
            b"bKGD" if before_pixels && m.background.is_none() => {
                let mask = ((1u32 << info.bit_depth) - 1) as u16;
                let background = match info.color_type {
                    ColorType::Indexed => {
                        let i = f.u8()?;
                        if i as usize >= info.palette.len() {
                            return None;
                        }
                        Background::Index(i)
                    }
                    ColorType::Gray | ColorType::GrayAlpha => Background::Gray(f.u16()? & mask),
                    ColorType::Rgb | ColorType::Rgba => {
                        Background::Rgb([f.u16()? & mask, f.u16()? & mask, f.u16()? & mask])
                    }
                };
                f.end()?;
                m.background = Some(background);
            }
            b"pHYs" if before_pixels && m.pixel_size.is_none() => {
                let (x, y, unit) = (f.u32()?, f.u32()?, f.u8()?);
                f.end()?;
                if unit > 1 {
                    return None;
                }
                m.pixel_size = Some(PixelSize { x, y, per_metre: unit == 1 });
            }
            b"tIME" if m.modified.is_none() => {
                let year = f.u16()?;
                let [month, day, hour, minute, second] = f.take()?;
                f.end()?;
                let time = Time { year, month, day, hour, minute, second };
                m.modified = time_is_valid(&time).then_some(time);
            }
            // The specification wants it before the pixels; some writers append it.
            b"eXIf" if m.exif.is_none() => {
                if exif_is_valid(data) {
                    m.exif = Some(data.to_vec());
                }
            }
            b"tEXt" => {
                let (keyword, text) = keyword(data)?;
                m.text.push(Text::new(keyword, from_latin1(text)));
            }
            b"zTXt" => {
                let (keyword, rest) = keyword(data)?;
                let text = self.expand(rest)?;
                m.text.push(Text::new(keyword, from_latin1(&text)));
            }
            b"iTXt" => {
                let (keyword, rest) = keyword(data)?;
                let (&compressed, rest) = rest.split_first()?;
                // The method byte stays in front of the text for `expand`.
                let method = rest.first()?;
                let (language, rest) = split_zero(&rest[1..])?;
                let (translated, text) = split_zero(rest)?;
                let text = match compressed {
                    0 => text.to_vec(),
                    1 if *method == 0 => self.expand_stream(text)?,
                    _ => return None,
                };
                m.text.push(Text {
                    keyword,
                    text: String::from_utf8(text).ok()?,
                    language: from_latin1(language),
                    translated_keyword: String::from_utf8(translated.to_vec()).ok()?,
                });
            }
            b"cICP" | b"iCCP" | b"sRGB" | b"gAMA" | b"cHRM" | b"mDCV" | b"cLLI" | b"sBIT"
            | b"bKGD" | b"pHYs" | b"tIME" | b"eXIf" => {}
            _ => {
                m.other.push(RawChunk { kind, data: data.to_vec(), position: self.position });
            }
        }
        Some(())
    }

    /// Expands a compression method byte and the stream after it.
    fn expand(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        match data {
            [0, stream @ ..] => self.expand_stream(stream),
            _ => None,
        }
    }

    fn expand_stream(&mut self, stream: &[u8]) -> Option<Vec<u8>> {
        let out = zlib_decompress(stream, self.budget).ok()?;
        self.budget -= out.len();
        Some(out)
    }
}

fn significant_bits_fit(color_type: ColorType, bit_depth: u8, bits: &[u8]) -> bool {
    let (channels, depth) = match color_type {
        ColorType::Indexed => (3, 8),
        other => (other.channels(), bit_depth),
    };
    bits.len() == channels && bits.iter().all(|b| (1..=depth).contains(b))
}

fn time_is_valid(t: &Time) -> bool {
    matches!(t.month, 1..=12)
        && matches!(t.day, 1..=31)
        && t.hour <= 23
        && t.minute <= 59
        && t.second <= 60
}

fn exif_is_valid(data: &[u8]) -> bool {
    data.starts_with(b"II*\0") || data.starts_with(b"MM\0*")
}

fn keyword_is_valid(keyword: &str) -> bool {
    to_latin1(keyword).is_some_and(|k| {
        matches!(k.len(), 1..=79)
            && k.iter().all(|b| matches!(b, 0x20..=0x7E | 0xA1..=0xFF))
            && k.first() != Some(&b' ')
            && k.last() != Some(&b' ')
            && !k.windows(2).any(|w| w == b"  ")
    })
}

// ---------------------------------------------------------------------------
// Writing

/// Checks that the metadata can be written and belongs to such an image.
pub(crate) fn validate(info: &Info) -> Result<(), EncodeError> {
    let m = &info.metadata;
    let check = |ok: bool, what| if ok { Ok(()) } else { Err(EncodeError::Invalid(what)) };
    if let Some(profile) = &m.icc_profile {
        check(keyword_is_valid(&profile.name), "ICC profile name")?;
        check(profile.data.len() < MAX_LENGTH / 2, "ICC profile too long")?;
    }
    check(
        m.significant_bits.is_empty()
            || significant_bits_fit(info.color_type, info.bit_depth, &m.significant_bits),
        "significant bits do not fit the color type",
    )?;
    if let Some(background) = m.background {
        let fits = |v: u16| (v as u32) < 1 << info.bit_depth;
        let ok = match (background, info.color_type) {
            (Background::Gray(v), ColorType::Gray | ColorType::GrayAlpha) => fits(v),
            (Background::Rgb(v), ColorType::Rgb | ColorType::Rgba) => v.into_iter().all(fits),
            (Background::Index(i), ColorType::Indexed) => (i as usize) < info.palette.len(),
            _ => false,
        };
        check(ok, "background does not fit the color type")?;
    }
    check(m.modified.as_ref().is_none_or(time_is_valid), "modification time")?;
    if let Some(exif) = &m.exif {
        check(exif_is_valid(exif) && exif.len() <= MAX_LENGTH, "Exif data")?;
    }
    for t in &m.text {
        check(keyword_is_valid(&t.keyword), "text keyword")?;
        check(
            !t.text.contains('\0') && !t.translated_keyword.contains('\0'),
            "text contains a null character",
        )?;
        check(t.language.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "language tag")?;
        check(t.text.len() < MAX_LENGTH / 2, "text too long")?;
        check(t.translated_keyword.len() < MAX_LENGTH / 4, "text too long")?;
        check(t.language.len() < MAX_LENGTH / 4, "text too long")?;
    }
    for c in &m.other {
        let letters = c.kind.iter().all(u8::is_ascii_alphabetic);
        check(letters && c.kind[0] & 0x20 != 0, "extra chunk is not ancillary")?;
        check(c.kind[2] & 0x20 == 0, "extra chunk has a reserved type")?;
        check(c.data.len() <= MAX_LENGTH, "extra chunk too long")?;
        check(!matches!(&c.kind, b"acTL" | b"fcTL" | b"fdAT" | b"tRNS"), "extra chunk type")?;
    }
    Ok(())
}

/// Writes the ancillary chunks that belong at `position`.
pub(crate) fn write(info: &Info, position: ChunkPosition, out: &mut Vec<u8>) {
    let m = &info.metadata;
    match position {
        ChunkPosition::BeforePalette => write_color_space(m, out),
        ChunkPosition::BeforePixels => {
            if let Some(background) = m.background {
                chunk::write_with(out, b"bKGD", |out| match background {
                    Background::Index(i) => out.push(i),
                    Background::Gray(v) => out.extend_from_slice(&v.to_be_bytes()),
                    Background::Rgb(v) => out.extend(v.iter().flat_map(|v| v.to_be_bytes())),
                });
            }
            if let Some(size) = m.pixel_size {
                chunk::write_with(out, b"pHYs", |out| {
                    out.extend_from_slice(&size.x.to_be_bytes());
                    out.extend_from_slice(&size.y.to_be_bytes());
                    out.push(size.per_metre as u8);
                });
            }
            if let Some(t) = m.modified {
                chunk::write_with(out, b"tIME", |out| {
                    out.extend_from_slice(&t.year.to_be_bytes());
                    out.extend_from_slice(&[t.month, t.day, t.hour, t.minute, t.second]);
                });
            }
            if let Some(exif) = &m.exif {
                chunk::write(out, b"eXIf", exif);
            }
            for text in &m.text {
                write_text(text, out);
            }
        }
        ChunkPosition::AfterPixels => {}
    }
    for c in m.other.iter().filter(|c| c.position == position) {
        chunk::write(out, &c.kind, &c.data);
    }
}

fn write_color_space(m: &Metadata, out: &mut Vec<u8>) {
    if let Some(c) = m.cicp {
        let data = [c.primaries, c.transfer, c.matrix, c.full_range as u8];
        chunk::write(out, b"cICP", &data);
    }
    if let Some(d) = m.mastering_display {
        chunk::write_with(out, b"mDCV", |out| {
            let points = d.primaries.iter().chain([&d.white]).flatten();
            out.extend(points.flat_map(|v| v.to_be_bytes()));
            out.extend_from_slice(&d.max_luminance.to_be_bytes());
            out.extend_from_slice(&d.min_luminance.to_be_bytes());
        });
    }
    if let Some(l) = m.content_light {
        chunk::write_with(out, b"cLLI", |out| {
            out.extend_from_slice(&l.max_content.to_be_bytes());
            out.extend_from_slice(&l.max_frame_average.to_be_bytes());
        });
    }
    if let Some(profile) = &m.icc_profile {
        chunk::write_with(out, b"iCCP", |out| {
            out.extend(to_latin1(&profile.name).expect("validated"));
            out.extend_from_slice(&[0, 0]);
            zlib_compress_to(&profile.data, Effort::Best, out);
        });
    }
    if let Some(intent) = m.srgb {
        chunk::write(out, b"sRGB", &[intent as u8]);
    }
    if let Some(gamma) = m.gamma {
        chunk::write(out, b"gAMA", &gamma.to_be_bytes());
    }
    if let Some(c) = m.chromaticities {
        chunk::write_with(out, b"cHRM", |out| {
            let points = [c.white, c.red, c.green, c.blue];
            out.extend(points.iter().flatten().flat_map(|v| v.to_be_bytes()));
        });
    }
    if !m.significant_bits.is_empty() {
        chunk::write(out, b"sBIT", &m.significant_bits);
    }
}

/// Writes text as tEXt or zTXt where Latin-1 can hold it, and as iTXt otherwise.
fn write_text(t: &Text, out: &mut Vec<u8>) {
    // Below this length compression rarely gains.
    const COMPRESS_FROM: usize = 1024;
    let keyword = to_latin1(&t.keyword).expect("validated");
    // XMP readers want iTXt without compression.
    let xmp = t.keyword == "XML:com.adobe.xmp";
    let compress = t.text.len() >= COMPRESS_FROM && !xmp;
    // Of the control characters, Latin-1 chunks may hold only the line feed.
    let plain = |c: char| c == '\n' || !c.is_control();
    let latin1 = if t.language.is_empty()
        && t.translated_keyword.is_empty()
        && !xmp
        && t.text.chars().all(plain)
    {
        to_latin1(&t.text)
    } else {
        None
    };
    match latin1 {
        Some(text) if compress => chunk::write_with(out, b"zTXt", |out| {
            out.extend_from_slice(&keyword);
            out.extend_from_slice(&[0, 0]);
            zlib_compress_to(&text, Effort::Best, out);
        }),
        Some(text) => chunk::write_with(out, b"tEXt", |out| {
            out.extend_from_slice(&keyword);
            out.push(0);
            out.extend_from_slice(&text);
        }),
        None => chunk::write_with(out, b"iTXt", |out| {
            out.extend_from_slice(&keyword);
            out.extend_from_slice(&[0, compress as u8, 0]);
            out.extend_from_slice(t.language.as_bytes());
            out.push(0);
            out.extend_from_slice(t.translated_keyword.as_bytes());
            out.push(0);
            if compress {
                zlib_compress_to(t.text.as_bytes(), Effort::Best, out);
            } else {
                out.extend_from_slice(t.text.as_bytes());
            }
        }),
    }
}

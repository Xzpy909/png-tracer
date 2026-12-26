//! The PNG decoder.

use crate::animation::{BlendOp, Canvas, DisposeOp, Frame, FrameInfo, Frames};
use crate::chunk::{Chunk, Chunks};
use crate::image::{rgba_len, Image, Rgba8Image, ToRgba8};
use crate::info::*;
use crate::interlace::Pass;
use crate::metadata::Reader;
use crate::pixels::{self, Append, Each};
use crate::DecodeError;

/// Decodes a PNG or APNG held in memory.
///
/// ```
/// # let file = png_tracer::encode_rgba8(1, 1, &[1, 2, 3, 4]).unwrap();
/// let image = png_tracer::Decoder::new(&file).decode()?;
/// assert_eq!((image.info.width, image.info.height), (1, 1));
/// assert_eq!(image.to_rgba8(), [1, 2, 3, 4]);
/// # Ok::<(), png_tracer::DecodeError>(())
/// ```
#[derive(Clone, Debug)]
pub struct Decoder<'a> {
    file: &'a [u8],
    max_bytes: usize,
    tolerant: bool,
}

impl<'a> Decoder<'a> {
    /// A decoder for the given file contents. Nothing is read yet.
    pub fn new(file: &'a [u8]) -> Self {
        Decoder { file, max_bytes: 1 << 30, tolerant: false }
    }

    /// Sets the most bytes the pixels of an image may take up, as a guard
    /// against files that claim to be huge. The default is 1 GiB.
    pub fn max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Whether to get what can be got from damaged files: wrong checksums are
    /// accepted and pixels that cannot be read are left zero. Meant for
    /// viewers. [`Image::damaged`] tells whether that happened.
    pub fn tolerant(mut self, tolerant: bool) -> Self {
        self.tolerant = tolerant;
        self
    }

    /// Reads everything up to the pixels, which takes next to no time.
    /// Information stored after the pixels is missing.
    pub fn read_info(&self) -> Result<Info, DecodeError> {
        Ok(self.scan(true)?.info)
    }

    /// Decodes the image. For an animation this is the still image that
    /// programs without animation support show.
    pub fn decode(&self) -> Result<Image, DecodeError> {
        let scan = self.scan(false)?;
        let (width, height) = (scan.info.width, scan.info.height);
        let (data, damaged) = self.pixels(&scan.info, width, height, &scan.image)?;
        Ok(Image { info: scan.info, data, damaged: damaged || scan.damaged })
    }

    /// Decodes the image to red, green, blue, alpha with 8 bits each, like
    /// [`decode`](Self::decode) and then [`Image::into_rgba8`]. This converts
    /// rows as they come, which is faster and takes no memory for the pixels in
    /// their stored format. The limit applies to the converted pixels.
    pub fn decode_rgba8(&self) -> Result<Rgba8Image, DecodeError> {
        let scan = self.scan(false)?;
        let info = scan.info;
        let (width, height) = (info.width, info.height);
        let converter = ToRgba8::new(&info);
        let (data, damaged) = if converter.is_identity() {
            self.pixels(&info, width, height, &scan.image)?
        } else {
            let row = rgba_len(width, 1);
            let size = self.checked_size(row, height)?;
            pixels::filtered_size(&info, width, height, &scan.image, self.tolerant)?;
            let (mut data, mut narrow) = if info.interlaced {
                (vec![0; size], vec![[0; 4]; width as usize])
            } else {
                (Vec::with_capacity(size), Vec::new())
            };
            let mut rows = Each::new(|pass: &Pass, y, from: &[u8]| {
                if info.interlaced {
                    let pixels = &mut narrow[..pass.width(width) as usize];
                    converter.convert(from, pixels);
                    let to = &mut data[pass.row(y) * row..][..row];
                    pass.scatter(32, width, pixels.as_flattened(), to);
                } else {
                    data.resize((y + 1) * row, 0);
                    converter.convert(from, data[y * row..].as_chunks_mut().0);
                }
            });
            let damaged =
                pixels::read(&info, width, height, &scan.image, self.tolerant, &mut rows)?;
            (data, damaged)
        };
        Ok(Rgba8Image { info, data, damaged: damaged || scan.damaged })
    }

    /// Reads the frames of an animation. A still image gives one frame.
    pub fn frames(&self) -> Result<Frames<'a>, DecodeError> {
        let scan = self.scan(false)?;
        let (frames, error) = if scan.info.animation.is_some() {
            (scan.frames, scan.animation_error)
        } else {
            let info = FrameInfo::new(scan.info.width, scan.info.height, (0, 0));
            (vec![(info, scan.image)], None)
        };
        Ok(Frames::new(self.clone(), scan.info, frames, error))
    }

    /// Draws a frame of an animation. The canvas must be ready for it.
    pub(crate) fn draw(
        &self,
        info: &Info,
        frame: &FrameInfo,
        parts: &[&[u8]],
        canvas: &mut Canvas,
    ) -> Result<(), DecodeError> {
        let converter = ToRgba8::new(info);
        let mut converted = vec![[0; 4]; frame.width as usize];
        let mut rows = Each::new(|pass: &Pass, y, from: &[u8]| {
            let pixels = &mut converted[..pass.width(frame.width) as usize];
            converter.convert(from, pixels);
            canvas.draw(frame, pass, y, pixels);
        });
        pixels::read(info, frame.width, frame.height, parts, self.tolerant, &mut rows)?;
        Ok(())
    }

    pub(crate) fn frame(
        &self,
        info: &Info,
        frame: FrameInfo,
        parts: &[&[u8]],
    ) -> Result<Frame, DecodeError> {
        let (data, damaged) = self.pixels(info, frame.width, frame.height, parts)?;
        Ok(Frame { info: frame, data, damaged })
    }

    fn scan(&self, info_only: bool) -> Result<Scan<'a>, DecodeError> {
        let mut chunks = Chunks::new(self.file)?;
        let first = chunks.next()?.ok_or(DecodeError::Truncated)?;
        if first.kind != *b"IHDR" {
            return Err(DecodeError::Invalid("the first chunk is not IHDR"));
        }
        let damaged = self.check(&first)?;
        let mut scan = Scan {
            info: header(first.data)?,
            image: Vec::new(),
            damaged,
            frames: Vec::new(),
            image_is_frame: false,
            animation_error: None,
        };
        let mut reader = Reader::new();
        let mut sequence = 0;
        // Whether the chunk before was part of the pixels.
        let mut in_image = false;
        let mut ended = false;
        while let Some(chunk) = chunks.next()? {
            let was_in_image = std::mem::replace(&mut in_image, chunk.kind == *b"IDAT");
            match &chunk.kind {
                b"IDAT" => {
                    if scan.info.color_type == ColorType::Indexed && scan.info.palette.is_empty() {
                        return Err(DecodeError::Invalid("no palette"));
                    }
                    if info_only {
                        return Ok(scan);
                    }
                    if !scan.image.is_empty() && !was_in_image {
                        // Pixels must be in one go. If the ones so far do not
                        // make an image, decoding them will tell.
                        in_image = false;
                        continue;
                    }
                    scan.damaged |= self.check(&chunk)?;
                    scan.image.push(chunk.data);
                    reader.position = ChunkPosition::AfterPixels;
                }
                b"IEND" => {
                    ended = true;
                    break;
                }
                b"PLTE" => {
                    scan.damaged |= self.check(&chunk)?;
                    // Gray images have no use for one, and it cannot change later.
                    let useful =
                        !matches!(scan.info.color_type, ColorType::Gray | ColorType::GrayAlpha);
                    if useful
                        && scan.info.palette.is_empty()
                        && reader.position == ChunkPosition::BeforePalette
                    {
                        scan.info.palette = palette(&scan.info, chunk.data)?;
                        reader.position = ChunkPosition::BeforePixels;
                    }
                }
                b"IHDR" => return Err(DecodeError::Invalid("more than one IHDR")),
                kind if chunk.is_critical() => return Err(DecodeError::UnknownCritical(*kind)),
                // The image does not depend on the others, so a bad one is dropped.
                _ if !chunk.crc_matches() => {}
                b"tRNS" => {
                    if scan.image.is_empty() && scan.info.transparency.is_none() {
                        scan.info.transparency = transparency(&scan.info, chunk.data);
                    }
                }
                b"acTL" => {
                    if scan.image.is_empty() && scan.info.animation.is_none() {
                        scan.info.animation = animation_info(chunk.data);
                    }
                }
                b"fcTL" | b"fdAT" => {
                    // Without an acTL before the pixels it is not an animation.
                    if scan.info.animation.is_some() && scan.animation_error.is_none() {
                        scan.animation_error = scan.animation_chunk(&chunk, &mut sequence).err();
                    }
                }
                _ => reader.read(chunk.kind, chunk.data, &mut scan.info),
            }
        }
        if scan.image.is_empty() {
            return Err(if ended {
                DecodeError::Invalid("no pixel data")
            } else {
                DecodeError::Truncated
            });
        }
        scan.finish_animation(ended);
        Ok(scan)
    }

    /// Checks a critical chunk. Returns whether it is damaged but tolerated.
    fn check(&self, chunk: &Chunk) -> Result<bool, DecodeError> {
        if chunk.crc_matches() {
            Ok(false)
        } else if self.tolerant {
            Ok(true)
        } else if chunk.is_whole() {
            Err(DecodeError::BadCrc(chunk.kind))
        } else {
            Err(DecodeError::Truncated)
        }
    }

    /// Decodes the pixels of an image or frame, in the format they are stored in.
    fn pixels(
        &self,
        info: &Info,
        width: u32,
        height: u32,
        parts: &[&[u8]],
    ) -> Result<(Vec<u8>, bool), DecodeError> {
        let bits = info.bits_per_pixel();
        let row = row_bytes(width, bits);
        let size = self.checked_size(row, height)?;
        pixels::filtered_size(info, width, height, parts, self.tolerant)?;
        if !info.interlaced {
            let mut rows = Append::new(row, height);
            let damaged = pixels::read(info, width, height, parts, self.tolerant, &mut rows)?;
            return Ok((rows.data, damaged));
        }
        let mut data = vec![0; size];
        let mut rows = Each::new(|pass: &Pass, y, from: &[u8]| {
            let start = pass.row(y) * row;
            pass.scatter(bits, width, from, &mut data[start..start + row]);
        });
        let damaged = pixels::read(info, width, height, parts, self.tolerant, &mut rows)?;
        Ok((data, damaged))
    }

    /// The size of a picture, if it is within the limit.
    pub(crate) fn checked_size(&self, row: usize, height: u32) -> Result<usize, DecodeError> {
        let size = row.checked_mul(height as usize).ok_or(DecodeError::TooLarge)?;
        if size > self.max_bytes {
            return Err(DecodeError::TooLarge);
        }
        Ok(size)
    }
}

/// The parts of a file, found but not decompressed.
struct Scan<'a> {
    info: Info,
    /// Contents of the IDAT chunks.
    image: Vec<&'a [u8]>,
    damaged: bool,
    frames: Vec<(FrameInfo, Vec<&'a [u8]>)>,
    /// Whether the first frame came before the pixels and so uses them.
    image_is_frame: bool,
    /// What is wrong with the animation after these frames.
    animation_error: Option<DecodeError>,
}

impl<'a> Scan<'a> {
    fn animation_chunk(
        &mut self,
        chunk: &Chunk<'a>,
        expected: &mut u32,
    ) -> Result<(), DecodeError> {
        let (sequence, data) = chunk
            .data
            .split_first_chunk::<4>()
            .ok_or(DecodeError::Invalid("animation chunk too short"))?;
        if u32::from_be_bytes(*sequence) != *expected {
            return Err(DecodeError::Invalid("animation chunks out of order"));
        }
        *expected += 1;
        if chunk.kind == *b"fcTL" {
            let frame = frame_info(&self.info, data)?;
            if self.image.is_empty() {
                let whole = (frame.x, frame.y, frame.width, frame.height)
                    == (0, 0, self.info.width, self.info.height);
                if !whole || !self.frames.is_empty() {
                    return Err(DecodeError::Invalid("first frame does not cover the image"));
                }
                self.image_is_frame = true;
            }
            self.frames.push((frame, Vec::new()));
        } else {
            // The image itself may not be continued by fdAT chunks.
            if self.image.is_empty() || (self.frames.len() == 1 && self.image_is_frame) {
                return Err(DecodeError::Invalid("frame data without a frame"));
            }
            let (_, parts) =
                self.frames.last_mut().ok_or(DecodeError::Invalid("frame data without a frame"))?;
            parts.push(data);
        }
        Ok(())
    }

    /// Completes the list of frames once all chunks are known.
    fn finish_animation(&mut self, ended: bool) {
        let Some(animation) = self.info.animation else { return };
        if let (true, Some((_, parts))) = (self.image_is_frame, self.frames.first_mut()) {
            parts.clone_from(&self.image);
        }
        let error = if let Some(i) = self.frames.iter().position(|(_, parts)| parts.is_empty()) {
            self.frames.truncate(i);
            Some(DecodeError::Invalid("frame without data"))
        } else if self.frames.len() != animation.frames as usize {
            Some(DecodeError::Invalid("number of frames"))
        } else {
            None
        };
        if self.animation_error.is_none() {
            self.animation_error = error.map(|e| if ended { e } else { DecodeError::Truncated });
        }
    }
}

fn header(data: &[u8]) -> Result<Info, DecodeError> {
    let &[w0, w1, w2, w3, h0, h1, h2, h3, depth, color, compression, filter, interlace] = data
    else {
        return Err(DecodeError::Invalid("IHDR length"));
    };
    let width = u32::from_be_bytes([w0, w1, w2, w3]);
    let height = u32::from_be_bytes([h0, h1, h2, h3]);
    if width == 0 || height == 0 || width > 0x7FFF_FFFF || height > 0x7FFF_FFFF {
        return Err(DecodeError::Invalid("image dimensions"));
    }
    let color_type = ColorType::from_byte(color)
        .filter(|c| c.allows_depth(depth))
        .ok_or(DecodeError::Invalid("color type and bit depth"))?;
    if compression != 0 {
        return Err(DecodeError::Invalid("compression method"));
    }
    if filter != 0 {
        return Err(DecodeError::Invalid("filter method"));
    }
    if interlace > 1 {
        return Err(DecodeError::Invalid("interlace method"));
    }
    let mut info = Info::new(width, height, color_type, depth);
    info.interlaced = interlace == 1;
    Ok(info)
}

fn palette(info: &Info, data: &[u8]) -> Result<Vec<[u8; 3]>, DecodeError> {
    let (colors, rest) = data.as_chunks::<3>();
    if !rest.is_empty() || !matches!(colors.len(), 1..=256) {
        return Err(DecodeError::Invalid("palette length"));
    }
    // Entries no pixel can refer to are of no use.
    let limit = if info.color_type == ColorType::Indexed { 1 << info.bit_depth } else { 256 };
    Ok(colors[..colors.len().min(limit)].to_vec())
}

fn transparency(info: &Info, data: &[u8]) -> Option<Transparency> {
    let mask = ((1u32 << info.bit_depth) - 1) as u16;
    match (info.color_type, data) {
        (ColorType::Gray, &[a, b]) => Some(Transparency::Gray(u16::from_be_bytes([a, b]) & mask)),
        (ColorType::Rgb, &[r0, r1, g0, g1, b0, b1]) => Some(Transparency::Rgb(
            [[r0, r1], [g0, g1], [b0, b1]].map(|v| u16::from_be_bytes(v) & mask),
        )),
        (ColorType::Indexed, alpha) if !alpha.is_empty() && !info.palette.is_empty() => {
            Some(Transparency::Palette(alpha[..alpha.len().min(info.palette.len())].to_vec()))
        }
        _ => None,
    }
}

fn animation_info(data: &[u8]) -> Option<AnimationInfo> {
    let &[f0, f1, f2, f3, p0, p1, p2, p3] = data else { return None };
    let frames = u32::from_be_bytes([f0, f1, f2, f3]);
    let plays = u32::from_be_bytes([p0, p1, p2, p3]);
    (frames > 0).then_some(AnimationInfo { frames, plays })
}

/// Reads an fcTL chunk after its sequence number.
fn frame_info(image: &Info, data: &[u8]) -> Result<FrameInfo, DecodeError> {
    let invalid = DecodeError::Invalid;
    let &[numbers @ .., n0, n1, d0, d1, dispose, blend] =
        data.first_chunk::<22>().filter(|_| data.len() == 22).ok_or(invalid("fcTL length"))?;
    let mut fields = numbers.as_chunks::<4>().0.iter().map(|b| u32::from_be_bytes(*b));
    let mut field = || fields.next().expect("four fields");
    let (width, height, x, y) = (field(), field(), field(), field());
    let fits = |start: u32, len: u32, all: u32| len > 0 && start as u64 + len as u64 <= all as u64;
    if !fits(x, width, image.width) || !fits(y, height, image.height) {
        return Err(invalid("frame outside the image"));
    }
    Ok(FrameInfo {
        width,
        height,
        x,
        y,
        delay: (u16::from_be_bytes([n0, n1]), u16::from_be_bytes([d0, d1])),
        dispose: match dispose {
            0 => DisposeOp::None,
            1 => DisposeOp::Background,
            2 => DisposeOp::Previous,
            _ => return Err(invalid("frame disposal")),
        },
        blend: match blend {
            0 => BlendOp::Source,
            1 => BlendOp::Over,
            _ => return Err(invalid("frame blending")),
        },
    })
}

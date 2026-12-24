//! The PNG encoder.

use crate::animation::Frame;
use crate::checksum::adler32;
use crate::chunk::{self, MAX_LENGTH, SIGNATURE};
use crate::deflate::{deflate, estimate, zlib_compress_best, zlib_compress_to, Effort};
use crate::filter::{filter, filter_distance, RowFilter};
use crate::info::*;
use crate::interlace::{get_sample, passes};
use crate::parallel::parallel;
use crate::{metadata, reduce, EncodeError};
use std::borrow::Cow;

/// How the encoder picks a filter for each row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filtering {
    /// Whatever suits the image and the [`Effort`]. [`Effort::Best`] tries
    /// many ways and keeps the smallest result.
    #[default]
    Auto,
    /// The filter that leaves the smallest differences, row by row.
    Adaptive,
    /// The same filter everywhere.
    Fixed(RowFilter),
}

/// Encodes images as PNG.
///
/// ```
/// use png_tracer::{ColorType, Decoder, Effort, Encoder, Info, Text};
///
/// let mut info = Info::new(2, 1, ColorType::Rgb, 8);
/// info.metadata.text.push(Text::new("Title", "Two pixels"));
/// let file = Encoder::new(info).effort(Effort::Best).encode(&[255, 0, 0, 0, 0, 255])?;
///
/// assert_eq!(Decoder::new(&file).decode().unwrap().data, [255, 0, 0, 0, 0, 255]);
/// # Ok::<(), png_tracer::EncodeError>(())
/// ```
#[derive(Clone, Debug)]
pub struct Encoder {
    info: Info,
    effort: Effort,
    filtering: Filtering,
    optimize_format: bool,
    threads: usize,
}

impl Encoder {
    /// An encoder for images of this size, format and metadata.
    /// [`Info::animation`] is not used.
    pub fn new(info: Info) -> Self {
        Encoder {
            info,
            effort: Effort::default(),
            filtering: Filtering::default(),
            optimize_format: false,
            threads: 0,
        }
    }

    /// Sets how much work to put into a small file.
    pub fn effort(mut self, effort: Effort) -> Self {
        self.effort = effort;
        self
    }

    /// Sets how to choose row filters.
    pub fn filtering(mut self, filtering: Filtering) -> Self {
        self.filtering = filtering;
        self
    }

    /// Whether [`Encoder::encode`] may store the image in a more compact format
    /// that decodes to exactly the same colors, such as a palette for an image
    /// with few of them. Off by default. Images whose metadata depends on their
    /// format keep it.
    pub fn optimize_format(mut self, optimize: bool) -> Self {
        self.optimize_format = optimize;
        self
    }

    /// Sets how many threads [`Effort::Best`] may use; 0, the default, means one
    /// per processor. The others use one. The result does not depend on it.
    pub fn threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    /// Encodes an image. `pixels` are laid out like [`Image::data`](crate::Image::data).
    pub fn encode(&self, pixels: &[u8]) -> Result<Vec<u8>, EncodeError> {
        self.validate()?;
        let (width, height) = (self.info.width, self.info.height);
        self.validate_pixels(width, height, pixels)?;

        let variants = if self.optimize_format {
            reduce::variants(&self.info, pixels, self.effort == Effort::Best)
        } else {
            Vec::new()
        };
        let variants = if variants.is_empty() {
            vec![(Cow::Borrowed(&self.info), Cow::Borrowed(pixels))]
        } else {
            variants
        };
        let jobs: Vec<Job> =
            variants.iter().map(|(info, pixels)| Job { info, width, height, pixels }).collect();
        let (chosen, stream) = self.compress(&jobs);
        let info = jobs[chosen].info;

        let mut out = Vec::with_capacity(stream.len() + 1024);
        write_head(info, &mut out);
        metadata::write(info, ChunkPosition::BeforePixels, &mut out);
        write_image_data(&stream, &mut out);
        metadata::write(info, ChunkPosition::AfterPixels, &mut out);
        chunk::write(&mut out, b"IEND", &[]);
        Ok(out)
    }

    /// Encodes an animation that plays `plays` times, or forever if that is 0.
    ///
    /// Programs without support for animations show `still`. Without one they
    /// show the first frame, which must then cover the whole image.
    pub fn encode_animation(
        &self,
        still: Option<&[u8]>,
        frames: &[Frame],
        plays: u32,
    ) -> Result<Vec<u8>, EncodeError> {
        let invalid = |what| Err(EncodeError::Invalid(what));
        self.validate()?;
        let (width, height) = (self.info.width, self.info.height);
        let Some(first) = frames.first() else { return invalid("no frames") };
        // Every frame takes up to two numbers of the sequence, if none is huge.
        if frames.len() > MAX_LENGTH / 2 || plays > MAX_LENGTH as u32 {
            return invalid("too many frames or plays");
        }
        if let Some(still) = still {
            self.validate_pixels(width, height, still)?;
        } else {
            let f = &first.info;
            if (f.x, f.y, f.width, f.height) != (0, 0, width, height) {
                return invalid("the first frame does not cover the image");
            }
        }
        for frame in frames {
            let f = &frame.info;
            let fits =
                |start: u32, len: u32, all: u32| len > 0 && start as u64 + len as u64 <= all as u64;
            if !fits(f.x, f.width, width) || !fits(f.y, f.height, height) {
                return invalid("frame outside the image");
            }
            self.validate_pixels(f.width, f.height, &frame.data)?;
        }

        let mut out = Vec::new();
        write_head(&self.info, &mut out);
        metadata::write(&self.info, ChunkPosition::BeforePixels, &mut out);
        chunk::write_with(&mut out, b"acTL", |out| {
            out.extend_from_slice(&(frames.len() as u32).to_be_bytes());
            out.extend_from_slice(&plays.to_be_bytes());
        });
        let compress = |width, height, pixels| {
            self.compress(&[Job { info: &self.info, width, height, pixels }]).1
        };
        if let Some(still) = still {
            write_image_data(&compress(width, height, still), &mut out);
        }
        let mut sequence = 0u32;
        let mut next = || {
            sequence += 1;
            (sequence - 1).to_be_bytes()
        };
        for (i, frame) in frames.iter().enumerate() {
            let f = &frame.info;
            chunk::write_with(&mut out, b"fcTL", |out| {
                out.extend_from_slice(&next());
                for v in [f.width, f.height, f.x, f.y] {
                    out.extend_from_slice(&v.to_be_bytes());
                }
                out.extend_from_slice(&f.delay.0.to_be_bytes());
                out.extend_from_slice(&f.delay.1.to_be_bytes());
                out.extend_from_slice(&[f.dispose as u8, f.blend as u8]);
            });
            let stream = compress(f.width, f.height, &frame.data);
            if i == 0 && still.is_none() {
                write_image_data(&stream, &mut out);
            } else {
                for part in stream.chunks(MAX_LENGTH - 4) {
                    chunk::write_with(&mut out, b"fdAT", |out| {
                        out.extend_from_slice(&next());
                        out.extend_from_slice(part);
                    });
                }
            }
        }
        metadata::write(&self.info, ChunkPosition::AfterPixels, &mut out);
        chunk::write(&mut out, b"IEND", &[]);
        Ok(out)
    }

    /// Checks everything but the pixels.
    fn validate(&self) -> Result<(), EncodeError> {
        let info = &self.info;
        let check = |ok: bool, what| if ok { Ok(()) } else { Err(EncodeError::Invalid(what)) };
        let size = 1..=MAX_LENGTH as u32;
        check(size.contains(&info.width) && size.contains(&info.height), "image dimensions")?;
        check(info.color_type.allows_depth(info.bit_depth), "color type and bit depth")?;
        let colors = info.palette.len();
        let fits = |v: u16| (v as u32) < 1 << info.bit_depth;
        match info.color_type {
            ColorType::Indexed => {
                check((1..=1 << info.bit_depth).contains(&colors), "number of palette colors")?
            }
            ColorType::Rgb | ColorType::Rgba => check(colors <= 256, "number of palette colors")?,
            _ => check(colors == 0, "a gray image cannot have a palette")?,
        }
        let ok = match (&info.transparency, info.color_type) {
            (None, _) => true,
            (Some(Transparency::Gray(v)), ColorType::Gray) => fits(*v),
            (Some(Transparency::Rgb(v)), ColorType::Rgb) => v.iter().all(|&v| fits(v)),
            (Some(Transparency::Palette(a)), ColorType::Indexed) => (1..=colors).contains(&a.len()),
            _ => false,
        };
        check(ok, "transparency does not fit the color type")?;
        metadata::validate(info)
    }

    fn validate_pixels(&self, width: u32, height: u32, pixels: &[u8]) -> Result<(), EncodeError> {
        let row = row_bytes(width, self.info.bits_per_pixel());
        let expected = row.saturating_mul(height as usize);
        if pixels.len() != expected {
            return Err(EncodeError::WrongLength { expected, actual: pixels.len() });
        }
        let depth = self.info.bit_depth as usize;
        let colors = self.info.palette.len();
        if self.info.color_type == ColorType::Indexed && colors < 1 << depth {
            let max = pixels
                .chunks_exact(row)
                .flat_map(|row| (0..width as usize).map(move |i| get_sample(row, i, depth)));
            if max.max().is_some_and(|v| v as usize >= colors) {
                return Err(EncodeError::Invalid("a pixel refers to a missing palette color"));
            }
        }
        Ok(())
    }

    /// Compresses the first job, or with [`Effort::Best`] the one that comes out
    /// smallest. Returns its index and zlib stream.
    fn compress(&self, jobs: &[Job]) -> (usize, Vec<u8>) {
        if self.effort != Effort::Best {
            let job = &jobs[0];
            let strategy = match self.filtering {
                Filtering::Fixed(filter) => Strategy::Fixed(filter),
                Filtering::Adaptive => Strategy::SmallestSum,
                Filtering::Auto if self.effort == Effort::Store => Strategy::Fixed(RowFilter::None),
                Filtering::Auto => job.usual_strategy(),
            };
            let mut stream = Vec::new();
            zlib_compress_to(&job.filtered(strategy), self.effort, &mut stream);
            return (0, stream);
        }

        let threads = match self.threads {
            0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
            n => n,
        };
        let strategies = match self.filtering {
            Filtering::Fixed(filter) => vec![Strategy::Fixed(filter)],
            Filtering::Adaptive => vec![Strategy::SmallestSum],
            Filtering::Auto => Vec::new(),
        };
        let mut tries: Vec<(usize, Strategy)> = (0..jobs.len())
            .flat_map(|job| {
                let suited =
                    if strategies.is_empty() { jobs[job].suited_strategies() } else { &strategies };
                suited.iter().map(move |&strategy| (job, strategy))
            })
            .collect();
        if tries.len() > FINALISTS {
            // An estimate for each tells which few are worth the full treatment.
            // Different strategies often agree on every row; the checksum shows it.
            let mut ranking = parallel(threads, tries.len(), |i| {
                let (job, strategy) = tries[i];
                let filtered = jobs[job].filtered(strategy);
                (jobs[job].overhead() + estimate(&filtered), adler32(&filtered), i)
            });
            ranking.sort_unstable();
            ranking.dedup_by_key(|&mut (size, checksum, _)| (size, checksum));
            tries = ranking.iter().take(FINALISTS).map(|&(_, _, i)| tries[i]).collect();
        }
        // Large images keep all threads busy by themselves, one after another.
        let large = jobs[0].pixels.len() > 1 << 21;
        let (outer, inner) = if large { (1, threads) } else { (threads, 1) };
        let streams = parallel(outer, tries.len(), |i| {
            let (job, strategy) = tries[i];
            let mut stream = Vec::new();
            zlib_compress_best(&jobs[job].filtered(strategy), inner, &mut stream);
            stream
        });
        let (i, stream) = streams
            .into_iter()
            .enumerate()
            .min_by_key(|(i, stream)| jobs[tries[*i].0].overhead() + stream.len())
            .expect("at least one try");
        (tries[i].0, stream)
    }
}

/// How many ways of filtering get the full treatment.
const FINALISTS: usize = 2;

/// Encodes 8-bit RGBA pixels, `width * height * 4` bytes, with default settings.
pub fn encode_rgba8(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, EncodeError> {
    Encoder::new(Info::new(width, height, ColorType::Rgba, 8)).encode(pixels)
}

/// Encodes 8-bit RGB pixels, `width * height * 3` bytes, with default settings.
pub fn encode_rgb8(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, EncodeError> {
    Encoder::new(Info::new(width, height, ColorType::Rgb, 8)).encode(pixels)
}

/// Writes everything up to the palette and its transparency.
fn write_head(info: &Info, out: &mut Vec<u8>) {
    out.extend_from_slice(&SIGNATURE);
    chunk::write_with(out, b"IHDR", |out| {
        out.extend_from_slice(&info.width.to_be_bytes());
        out.extend_from_slice(&info.height.to_be_bytes());
        out.extend_from_slice(&[
            info.bit_depth,
            info.color_type as u8,
            0,
            0,
            info.interlaced as u8,
        ]);
    });
    metadata::write(info, ChunkPosition::BeforePalette, out);
    if !info.palette.is_empty() {
        chunk::write(out, b"PLTE", info.palette.as_flattened());
    }
    if let Some(transparency) = &info.transparency {
        chunk::write_with(out, b"tRNS", |out| match transparency {
            Transparency::Palette(alpha) => out.extend_from_slice(alpha),
            Transparency::Gray(v) => out.extend_from_slice(&v.to_be_bytes()),
            Transparency::Rgb(v) => out.extend(v.iter().flat_map(|v| v.to_be_bytes())),
        });
    }
}

fn write_image_data(stream: &[u8], out: &mut Vec<u8>) {
    for part in stream.chunks(MAX_LENGTH) {
        chunk::write(out, b"IDAT", part);
    }
}

/// Pixels to compress.
struct Job<'a> {
    info: &'a Info,
    width: u32,
    height: u32,
    pixels: &'a [u8],
}

impl Job<'_> {
    /// Bytes this format costs outside the pixels, compared to others.
    fn overhead(&self) -> usize {
        let palette = match self.info.palette.len() {
            0 => 0,
            n => 12 + 3 * n,
        };
        palette
            + match &self.info.transparency {
                None => 0,
                Some(Transparency::Gray(_)) => 14,
                Some(Transparency::Rgb(_)) => 18,
                Some(Transparency::Palette(alpha)) => 12 + alpha.len(),
            }
    }

    /// Filters do not help where numerically close samples do not look alike.
    fn usual_strategy(&self) -> Strategy {
        if self.info.color_type == ColorType::Indexed || self.info.bit_depth < 8 {
            Strategy::Fixed(RowFilter::None)
        } else {
            Strategy::SmallestSum
        }
    }

    /// Those worth trying.
    fn suited_strategies(&self) -> &'static [Strategy] {
        match self.usual_strategy() {
            Strategy::Fixed(_) => &Strategy::UNRELATED_SAMPLES,
            _ => &Strategy::ALL,
        }
    }

    /// The filtered rows of all passes, each after its filter's number.
    fn filtered(&self, strategy: Strategy) -> Vec<u8> {
        let bits = self.info.bits_per_pixel();
        let bpp = filter_distance(bits);
        let row = row_bytes(self.width, bits);
        let mut out = Vec::with_capacity(self.pixels.len() + self.height as usize * 2);
        let mut chooser = Chooser::new(strategy);
        for (pass, w, h) in passes(self.info.interlaced, self.width, self.height) {
            let pass_row = row_bytes(w, bits);
            let mut above = vec![0; pass_row];
            let mut current = Vec::new();
            for y in 0..h as usize {
                let from = &self.pixels[pass.row(y) * row..][..row];
                if self.info.interlaced {
                    current.clear();
                    current.resize(pass_row, 0);
                    pass.gather(bits, from, w as usize, &mut current);
                    chooser.filter_row(bpp, &above, &current, &mut out);
                    std::mem::swap(&mut above, &mut current);
                } else if y == 0 {
                    chooser.filter_row(bpp, &above, from, &mut out);
                } else {
                    let above = &self.pixels[(y - 1) * row..][..row];
                    chooser.filter_row(bpp, above, from, &mut out);
                }
            }
        }
        out
    }
}

/// A rule for picking the filter of each row.
#[derive(Clone, Copy, Debug)]
enum Strategy {
    Fixed(RowFilter),
    /// Smallest sum of differences, taken as signed numbers.
    SmallestSum,
    /// Lowest entropy of the bytes.
    LowestEntropy,
    /// Fewest different pairs of bytes.
    FewestPairs,
    /// Lowest entropy of the pairs of bytes.
    LowestPairEntropy,
    /// Smallest when compressed along with the rows before it.
    Trial,
}

impl Strategy {
    /// For pixels whose numbers are not related to how they look.
    const UNRELATED_SAMPLES: [Strategy; 5] = [
        Strategy::Fixed(RowFilter::None),
        Strategy::Fixed(RowFilter::Up),
        Strategy::SmallestSum,
        Strategy::LowestPairEntropy,
        Strategy::Trial,
    ];
    const ALL: [Strategy; 10] = [
        Strategy::Fixed(RowFilter::None),
        Strategy::Fixed(RowFilter::Sub),
        Strategy::Fixed(RowFilter::Up),
        Strategy::Fixed(RowFilter::Average),
        Strategy::Fixed(RowFilter::Paeth),
        Strategy::SmallestSum,
        Strategy::LowestEntropy,
        Strategy::FewestPairs,
        Strategy::LowestPairEntropy,
        Strategy::Trial,
    ];
}

struct Chooser {
    strategy: Strategy,
    /// The row under the filter being tried, and under the best so far.
    trial: Vec<u8>,
    best: Vec<u8>,
    /// One bit for each pair of bytes.
    pairs: Vec<u64>,
    /// How often each pair of bytes occurs.
    pair_counts: Vec<u32>,
    compressed: Vec<u8>,
}

impl Chooser {
    fn new(strategy: Strategy) -> Self {
        let pairs = match strategy {
            Strategy::FewestPairs => vec![0; 65536 / 64],
            _ => Vec::new(),
        };
        let pair_counts = match strategy {
            Strategy::LowestPairEntropy => vec![0; 65536],
            _ => Vec::new(),
        };
        Chooser {
            strategy,
            trial: Vec::new(),
            best: Vec::new(),
            pairs,
            pair_counts,
            compressed: Vec::new(),
        }
    }

    fn filter_row(&mut self, bpp: usize, above: &[u8], row: &[u8], out: &mut Vec<u8>) {
        if let Strategy::Fixed(kind) = self.strategy {
            out.push(kind as u8);
            let start = out.len();
            out.resize(start + row.len(), 0);
            filter(kind, bpp, above, row, &mut out[start..]);
            return;
        }
        if let Strategy::Trial = self.strategy {
            return self.filter_row_by_trial(bpp, above, row, out);
        }
        self.trial.resize(row.len(), 0);
        self.best.resize(row.len(), 0);
        let mut best = (u64::MAX, RowFilter::None);
        for kind in RowFilter::ALL {
            filter(kind, bpp, above, row, &mut self.trial);
            let score = self.score();
            if score < best.0 {
                best = (score, kind);
                std::mem::swap(&mut self.trial, &mut self.best);
            }
        }
        out.push(best.1 as u8);
        out.extend_from_slice(&self.best);
    }

    fn filter_row_by_trial(&mut self, bpp: usize, above: &[u8], row: &[u8], out: &mut Vec<u8>) {
        /// Rows before this one that take part.
        const CONTEXT: usize = 3;
        let start = out.len();
        let context = start.saturating_sub(CONTEXT * (row.len() + 1));
        let mut best = (usize::MAX, RowFilter::None);
        for kind in RowFilter::ALL {
            out.truncate(start);
            out.push(kind as u8);
            out.resize(start + 1 + row.len(), 0);
            filter(kind, bpp, above, row, &mut out[start + 1..]);
            self.compressed.clear();
            deflate(&out[context..], Effort::Fast, &mut self.compressed);
            if self.compressed.len() < best.0 {
                best = (self.compressed.len(), kind);
            }
        }
        out[start] = best.1 as u8;
        filter(best.1, bpp, above, row, &mut out[start + 1..]);
    }

    fn score(&mut self) -> u64 {
        let row = &self.trial;
        match self.strategy {
            Strategy::Fixed(_) | Strategy::Trial => unreachable!("has no score"),
            Strategy::SmallestSum => {
                // In pieces whose sum fits 32 bits, which is faster.
                let piece =
                    |p: &[u8]| p.iter().map(|&v| (v as i8).unsigned_abs() as u32).sum::<u32>();
                row.chunks(1 << 20).map(|p| piece(p) as u64).sum()
            }
            Strategy::LowestEntropy => {
                let mut counts = [0u32; 256];
                for &v in row {
                    counts[v as usize] += 1;
                }
                // Total size is n log n minus this sum, with n the same for all.
                let sum: f64 = counts.iter().map(|&c| c as f64 * (c.max(1) as f64).log2()).sum();
                u64::MAX / 2 - (sum * 256.0) as u64
            }
            Strategy::FewestPairs => {
                self.pairs.fill(0);
                for w in row.windows(2) {
                    let pair = u16::from_le_bytes([w[0], w[1]]) as usize;
                    self.pairs[pair / 64] |= 1 << (pair % 64);
                }
                self.pairs.iter().map(|b| b.count_ones() as u64).sum()
            }
            Strategy::LowestPairEntropy => {
                let pair = |w: &[u8]| u16::from_le_bytes([w[0], w[1]]) as usize;
                for w in row.windows(2) {
                    self.pair_counts[pair(w)] += 1;
                }
                let mut sum = 0.0;
                for w in row.windows(2) {
                    let count = std::mem::take(&mut self.pair_counts[pair(w)]);
                    if count > 1 {
                        sum += count as f64 * (count as f64).log2();
                    }
                }
                u64::MAX / 2 - (sum * 256.0) as u64
            }
        }
    }
}

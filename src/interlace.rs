//! Adam7 interlacing. PNG clause 8.1.

/// One of the seven passes: every `dx`th pixel of every `dy`th row from (`x`, `y`).
#[derive(Clone, Copy)]
pub(crate) struct Pass {
    x: u32,
    y: u32,
    dx: u32,
    dy: u32,
}

const fn pass(x: u32, y: u32, dx: u32, dy: u32) -> Pass {
    Pass { x, y, dx, dy }
}

const ADAM7: [Pass; 7] = [
    pass(0, 0, 8, 8),
    pass(4, 0, 8, 8),
    pass(0, 4, 4, 8),
    pass(2, 0, 4, 4),
    pass(0, 2, 2, 4),
    pass(1, 0, 2, 2),
    pass(0, 1, 1, 2),
];

/// Without interlacing there is one pass with everything.
const WHOLE: [Pass; 1] = [pass(0, 0, 1, 1)];

/// The passes of an image that have pixels, with their widths and heights.
pub(crate) fn passes(
    interlaced: bool,
    width: u32,
    height: u32,
) -> impl Iterator<Item = (Pass, u32, u32)> {
    let all: &[Pass] = if interlaced { &ADAM7 } else { &WHOLE };
    all.iter().filter_map(move |&p| {
        let w = width.saturating_sub(p.x).div_ceil(p.dx);
        let h = height.saturating_sub(p.y).div_ceil(p.dy);
        (w > 0 && h > 0).then_some((p, w, h))
    })
}

impl Pass {
    /// The image row that row `y` of the pass belongs to.
    pub fn row(&self, y: usize) -> usize {
        self.y as usize + y * self.dy as usize
    }

    /// Spreads a row of the pass over a row of the image.
    pub fn scatter(&self, bits_per_pixel: usize, from: &[u8], count: usize, to: &mut [u8]) {
        let (x, dx) = (self.x as usize, self.dx as usize);
        if bits_per_pixel >= 8 {
            let n = bits_per_pixel / 8;
            let targets = to[x * n..].chunks_mut(n * dx);
            for (src, dst) in from.chunks_exact(n).take(count).zip(targets) {
                dst[..n].copy_from_slice(src);
            }
        } else {
            for i in 0..count {
                set_sample(to, x + i * dx, bits_per_pixel, get_sample(from, i, bits_per_pixel));
            }
        }
    }

    /// Collects a row of the pass from a row of the image. `to` must be zeroed.
    pub fn gather(&self, bits_per_pixel: usize, from: &[u8], count: usize, to: &mut [u8]) {
        let (x, dx) = (self.x as usize, self.dx as usize);
        if bits_per_pixel >= 8 {
            let n = bits_per_pixel / 8;
            let sources = from[x * n..].chunks(n * dx);
            for (dst, src) in to.chunks_exact_mut(n).take(count).zip(sources) {
                dst.copy_from_slice(&src[..n]);
            }
        } else {
            for i in 0..count {
                set_sample(to, i, bits_per_pixel, get_sample(from, x + i * dx, bits_per_pixel));
            }
        }
    }
}

/// Reads sample `i` of a row packed with 1, 2 or 4 bits per sample, or 8.
#[inline(always)]
pub(crate) fn get_sample(row: &[u8], i: usize, bits: usize) -> u8 {
    let bit = i * bits;
    row[bit / 8] >> (8 - bits - bit % 8) & (0xFF >> (8 - bits)) as u8
}

/// Writes a sample whose bits in the row are still zero.
#[inline(always)]
pub(crate) fn set_sample(row: &mut [u8], i: usize, bits: usize, value: u8) {
    let bit = i * bits;
    row[bit / 8] |= value << (8 - bits - bit % 8);
}

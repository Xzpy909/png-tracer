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
        let w = p.width(width);
        let h = height.saturating_sub(p.y).div_ceil(p.dy);
        (w > 0 && h > 0).then_some((p, w, h))
    })
}

impl Pass {
    /// Pixels per row of the pass in an image with rows of `width` pixels.
    pub fn width(&self, width: u32) -> u32 {
        width.saturating_sub(self.x).div_ceil(self.dx)
    }

    /// First column of the pixels in the image, and distance between them.
    pub fn columns(&self) -> (usize, usize) {
        (self.x as usize, self.dx as usize)
    }

    /// The image row that row `y` of the pass belongs to.
    pub fn row(&self, y: usize) -> usize {
        self.y as usize + y * self.dy as usize
    }

    /// Spreads a row of the pass over a row of the image, which has `width`
    /// pixels and is still zero.
    pub fn scatter(&self, bits_per_pixel: usize, width: u32, from: &[u8], to: &mut [u8]) {
        match bits_per_pixel {
            8 => self.scatter_bytes::<1>(from, to),
            16 => self.scatter_bytes::<2>(from, to),
            24 => self.scatter_bytes::<3>(from, to),
            32 => self.scatter_bytes::<4>(from, to),
            48 => self.scatter_bytes::<6>(from, to),
            64 => self.scatter_bytes::<8>(from, to),
            bits => {
                let targets = (self.x as usize..width as usize).step_by(self.dx as usize);
                for (i, x) in targets.enumerate() {
                    set_sample(to, x, bits, get_sample(from, i, bits));
                }
            }
        }
    }

    fn scatter_bytes<const N: usize>(&self, from: &[u8], to: &mut [u8]) {
        let targets = to.as_chunks_mut::<N>().0[self.x as usize..].iter_mut();
        for (to, from) in targets.step_by(self.dx as usize).zip(from.as_chunks::<N>().0) {
            *to = *from;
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

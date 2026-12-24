//! Row filters. PNG clause 9.
//!
//! A filter replaces each byte by its difference from a prediction made from
//! the bytes to the left (`a`), above (`b`) and above left (`c`), where "left"
//! means the corresponding byte of the previous pixel.

/// A row filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RowFilter {
    /// Bytes are stored as they are.
    None = 0,
    /// Predicts the byte to the left.
    Sub = 1,
    /// Predicts the byte above.
    Up = 2,
    /// Predicts the mean of left and above.
    Average = 3,
    /// Predicts whichever of the three neighbours is nearest to left + above - above left.
    Paeth = 4,
}

impl RowFilter {
    pub(crate) const ALL: [RowFilter; 5] =
        [RowFilter::None, RowFilter::Sub, RowFilter::Up, RowFilter::Average, RowFilter::Paeth];

    pub(crate) fn from_byte(b: u8) -> Option<Self> {
        Self::ALL.get(b as usize).copied()
    }
}

/// Distance in bytes to the previous pixel.
pub(crate) fn filter_distance(bits_per_pixel: usize) -> usize {
    bits_per_pixel.div_ceil(8)
}

/// Calls a function with the pixel size as a constant, for speed.
macro_rules! with_bpp {
    ($bpp:expr, $f:ident($($arg:expr),*)) => {
        match $bpp {
            1 => $f::<1>($($arg),*),
            2 => $f::<2>($($arg),*),
            3 => $f::<3>($($arg),*),
            4 => $f::<4>($($arg),*),
            6 => $f::<6>($($arg),*),
            8 => $f::<8>($($arg),*),
            _ => unreachable!("no PNG pixel has this size"),
        }
    };
}

/// Restores a row in place. `above` is the restored row before it, or zeros.
pub(crate) fn unfilter(filter: RowFilter, bpp: usize, above: &[u8], row: &mut [u8]) {
    match filter {
        RowFilter::None => {}
        RowFilter::Sub if bpp == 4 => unfilter_sub4(row),
        RowFilter::Sub => with_bpp!(bpp, unfilter_sub(row)),
        RowFilter::Up => {
            for (x, &b) in row.iter_mut().zip(above) {
                *x = x.wrapping_add(b);
            }
        }
        RowFilter::Average => with_bpp!(bpp, unfilter_average(above, row)),
        RowFilter::Paeth => with_bpp!(bpp, unfilter_paeth(above, row)),
    }
}

fn unfilter_sub<const N: usize>(row: &mut [u8]) {
    let mut a = [0u8; N];
    for x in row.as_chunks_mut::<N>().0 {
        for i in 0..N {
            a[i] = x[i].wrapping_add(a[i]);
        }
        *x = a;
    }
}

/// Adds four bytes at once inside a u32, which the compiler does not find by itself.
fn unfilter_sub4(row: &mut [u8]) {
    const LOW: u32 = 0x7F7F_7F7F;
    let mut a = 0u32;
    for pixel in row.as_chunks_mut::<4>().0 {
        let x = u32::from_le_bytes(*pixel);
        // The top bits are added without carry, so nothing spills over.
        a = ((x & LOW) + (a & LOW)) ^ ((x ^ a) & !LOW);
        *pixel = a.to_le_bytes();
    }
}

fn unfilter_average<const N: usize>(above: &[u8], row: &mut [u8]) {
    let mut a = [0u8; N];
    for (x, b) in row.as_chunks_mut::<N>().0.iter_mut().zip(above.as_chunks::<N>().0) {
        for i in 0..N {
            a[i] = x[i].wrapping_add(((a[i] as u16 + b[i] as u16) / 2) as u8);
        }
        *x = a;
    }
}

fn unfilter_paeth<const N: usize>(above: &[u8], row: &mut [u8]) {
    let mut a = [0i16; N];
    let mut c = [0i16; N];
    for (x, b) in row.as_chunks_mut::<N>().0.iter_mut().zip(above.as_chunks::<N>().0) {
        for i in 0..N {
            let b = b[i] as i16;
            a[i] = x[i].wrapping_add(paeth(a[i], b, c[i]) as u8) as i16;
            x[i] = a[i] as u8;
            c[i] = b;
        }
    }
}

/// The Paeth predictor. PNG clause 9.4.
///
/// The definition picks the neighbour nearest to `a + b - c`. That is `c` when
/// `c` lies well between the other two, and otherwise the one of `a` and `b`
/// that is further from `c`. Written this way it needs no absolute values.
#[inline(always)]
fn paeth(a: i16, b: i16, c: i16) -> i16 {
    let (low, high) = (a.min(b), a.max(b));
    let threshold = 3 * c - (a + b);
    let low_or_c = if high <= threshold { low } else { c };
    if threshold <= low {
        high
    } else {
        low_or_c
    }
}

/// Filters `row` into `out`. `above` is the unfiltered row before it, or zeros.
pub(crate) fn filter(kind: RowFilter, bpp: usize, above: &[u8], row: &[u8], out: &mut [u8]) {
    let n = row.len();
    let (above, out) = (&above[..n], &mut out[..n]);
    // The first pixel has nothing to its left.
    let first = bpp.min(n);
    for i in 0..first {
        out[i] = match kind {
            RowFilter::None | RowFilter::Sub => row[i],
            RowFilter::Up | RowFilter::Paeth => row[i].wrapping_sub(above[i]),
            RowFilter::Average => row[i].wrapping_sub(above[i] / 2),
        };
    }
    // Equal-length slices of every neighbour let the loops vectorise.
    let len = n - first;
    let (x, a) = (&row[first..], &row[..len]);
    let (b, c) = (&above[first..], &above[..len]);
    let out = &mut out[first..];
    match kind {
        RowFilter::None => out.copy_from_slice(x),
        RowFilter::Sub => {
            for i in 0..len {
                out[i] = x[i].wrapping_sub(a[i]);
            }
        }
        RowFilter::Up => {
            for i in 0..len {
                out[i] = x[i].wrapping_sub(b[i]);
            }
        }
        RowFilter::Average => {
            for i in 0..len {
                out[i] = x[i].wrapping_sub(((a[i] as u16 + b[i] as u16) / 2) as u8);
            }
        }
        RowFilter::Paeth => {
            for i in 0..len {
                let predicted = paeth(a[i] as i16, b[i] as i16, c[i] as i16);
                out[i] = x[i].wrapping_sub(predicted as u8);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paeth_follows_its_definition() {
        for (a, b, c) in (0..64i16).flat_map(|a| {
            (0..64).flat_map(move |b| (0..64).map(move |c| (a * 4 + a / 16, b * 4 + b / 16, c * 4)))
        }) {
            let p = a + b - c;
            let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
            let expected = if pa <= pb && pa <= pc {
                a
            } else if pb <= pc {
                b
            } else {
                c
            };
            assert_eq!(paeth(a, b, c), expected, "{a} {b} {c}");
        }
    }

    #[test]
    fn unfilter_reverses_filter() {
        let mut seed = 1u32;
        let mut noise = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(0x915F_77F5).wrapping_add(1);
                    (seed >> 24) as u8
                })
                .collect()
        };
        for bpp in [1, 2, 3, 4, 6, 8] {
            for pixels in [1, 2, 7, 64] {
                let above = noise(bpp * pixels);
                let row = noise(bpp * pixels);
                for kind in RowFilter::ALL {
                    let mut out = vec![0; row.len()];
                    filter(kind, bpp, &above, &row, &mut out);
                    unfilter(kind, bpp, &above, &mut out);
                    assert_eq!(out, row, "{kind:?} {bpp} {pixels}");
                }
            }
        }
    }
}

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
    ($bpp:expr, $($f:ident)::+($($arg:expr),*)) => {
        match $bpp {
            1 => $($f)::+::<1>($($arg),*),
            2 => $($f)::+::<2>($($arg),*),
            3 => $($f)::+::<3>($($arg),*),
            4 => $($f)::+::<4>($($arg),*),
            6 => $($f)::+::<6>($($arg),*),
            8 => $($f)::+::<8>($($arg),*),
            _ => unreachable!("no PNG pixel has this size"),
        }
    };
}

/// The most rows that it pays to restore in one go.
pub(crate) fn max_batch(bpp: usize) -> usize {
    match bpp {
        1 if cfg!(target_arch = "x86_64") => 8,
        2..=4 if cfg!(target_arch = "x86_64") => 4,
        _ => 1,
    }
}

/// How many rows to restore in one go, given the filters of the rows that are
/// ready. None if it is better to wait until there are [`max_batch`] of them.
pub(crate) fn batch(bpp: usize, filters: impl ExactSizeIterator<Item = u8>) -> Option<usize> {
    let ready = filters.len();
    match max_batch(bpp) {
        4 => match filters.take(4).take_while(|&f| f == RowFilter::Paeth as u8).count() {
            4 => Some(4),
            run if run > 0 && run == ready => None,
            _ => Some(1),
        },
        most => (ready >= most).then_some(most),
    }
}

/// Restores rows that each start with a filter byte into `to`, where they have
/// none. `above` is the restored row before them, or zeros.
pub(crate) fn unfilter_rows(bpp: usize, above: &[u8], from: &[u8], to: &mut [u8]) {
    let len = above.len();
    #[cfg(target_arch = "x86_64")]
    {
        const PAETH: u8 = RowFilter::Paeth as u8;
        let filters = from.iter().step_by(1 + len);
        if bpp == 1 && filters.len() == 8 && filters.clone().filter(|&&f| f == PAETH).count() > 1 {
            let mut filters = filters.copied();
            let filters = std::array::from_fn(|_| filters.next().expect("eight rows"));
            let (from, to) = split_rows(len, from, to);
            if crate::x86::unfilter_gray8(filters, above, from, to) {
                return;
            }
        } else if matches!(bpp, 2..=4) && filters.len() == 4 && filters.clone().all(|&f| f == PAETH)
        {
            let (from, to) = split_rows(len, from, to);
            if with_bpp!(bpp, crate::x86::unfilter_paeth4(above, from, to)) {
                return;
            }
        }
    }
    let mut above = above;
    for (from, to) in from.chunks_exact(1 + len).zip(to.chunks_exact_mut(len)) {
        let filter = RowFilter::from_byte(from[0]).unwrap_or(RowFilter::None);
        unfilter(filter, bpp, above, &from[1..], to);
        above = to;
    }
}

/// The single rows, those in `from` without their filter bytes.
#[cfg(target_arch = "x86_64")]
fn split_rows<'a, 'b, const R: usize>(
    len: usize,
    from: &'a [u8],
    to: &'b mut [u8],
) -> ([&'a [u8]; R], [&'b mut [u8]; R]) {
    let mut from = from.chunks_exact(1 + len).map(|row| &row[1..]);
    let mut to = to.chunks_exact_mut(len);
    let from = std::array::from_fn(|_| from.next().expect("enough rows"));
    (from, std::array::from_fn(|_| to.next().expect("enough rows")))
}

/// Restores the row `from` into `to`. `above` is the restored row before it, or
/// zeros. All have the same length.
pub(crate) fn unfilter(filter: RowFilter, bpp: usize, above: &[u8], from: &[u8], to: &mut [u8]) {
    match filter {
        RowFilter::None => to.copy_from_slice(from),
        RowFilter::Up => {
            for ((to, &x), &b) in to.iter_mut().zip(from).zip(above) {
                *to = x.wrapping_add(b);
            }
        }
        #[cfg(target_arch = "x86_64")]
        _ => with_bpp!(bpp, crate::x86::unfilter(filter, above, from, to)),
        #[cfg(not(target_arch = "x86_64"))]
        _ => with_bpp!(bpp, unfilter_portable(filter, above, from, to)),
    }
}

/// Restores a row with a filter that looks to the left.
#[cfg_attr(target_arch = "x86_64", allow(dead_code))]
fn unfilter_portable<const N: usize>(filter: RowFilter, above: &[u8], from: &[u8], to: &mut [u8]) {
    let (above, from, to) =
        (above.as_chunks::<N>().0, from.as_chunks::<N>().0, to.as_chunks_mut::<N>().0);
    let pixels = to.iter_mut().zip(from).zip(above);
    match filter {
        RowFilter::Sub => {
            let mut a = [0u8; N];
            for ((to, x), _) in pixels {
                for i in 0..N {
                    a[i] = x[i].wrapping_add(a[i]);
                }
                *to = a;
            }
        }
        RowFilter::Average => {
            let mut a = [0u8; N];
            for ((to, x), b) in pixels {
                for i in 0..N {
                    a[i] = x[i].wrapping_add(((a[i] as u16 + b[i] as u16) / 2) as u8);
                }
                *to = a;
            }
        }
        RowFilter::Paeth => {
            // Kept in 16 bits, and in loops rather than `map`: the compiler
            // makes twice as fast code of that.
            let (mut a, mut c) = ([0i16; N], [0i16; N]);
            for ((to, x), b) in pixels {
                for i in 0..N {
                    let b = b[i] as i16;
                    a[i] = x[i].wrapping_add(paeth(a[i], b, c[i]) as u8) as i16;
                    to[i] = a[i] as u8;
                    c[i] = b;
                }
            }
        }
        RowFilter::None | RowFilter::Up => unreachable!("handled by the caller"),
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

    fn noise(seed: &mut u32, len: usize) -> Vec<u8> {
        let mut next = || {
            *seed = seed.wrapping_mul(0x915F_77F5).wrapping_add(1);
            (*seed >> 24) as u8
        };
        (0..len).map(|_| next()).collect()
    }

    /// Filtering is simple enough to trust, so it tells whether all the ways to
    /// restore rows are right.
    #[test]
    fn unfilter_reverses_filter() {
        let seed = &mut 1;
        for bpp in [1, 2, 3, 4, 6, 8] {
            for pixels in [1, 2, 7, 15, 16, 17, 31, 32, 33, 64, 201] {
                let len = bpp * pixels;
                for round in 0..50 {
                    let count = [1, 4, 8][round % 3];
                    let mut kinds = noise(seed, count);
                    for kind in &mut kinds {
                        *kind = if round % 2 == 0 { 4 } else { *kind % 5 };
                    }
                    let above = noise(seed, len);
                    let mut rows = noise(seed, len * count);
                    if round % 7 == 0 {
                        // Extreme values, which might overflow something.
                        rows.iter_mut().for_each(|v| *v = if *v > 127 { 255 } else { 0 });
                    }
                    let mut filtered = vec![0; (1 + len) * count];
                    let mut previous = &above[..];
                    for ((&kind, row), out) in kinds
                        .iter()
                        .zip(rows.chunks_exact(len))
                        .zip(filtered.chunks_exact_mut(1 + len))
                    {
                        out[0] = kind;
                        let kind = RowFilter::from_byte(kind).unwrap();
                        filter(kind, bpp, previous, row, &mut out[1..]);
                        let mut again = vec![0; len];
                        unfilter(kind, bpp, previous, &out[1..], &mut again);
                        assert_eq!(again, row, "{kind:?} {bpp} {pixels}");
                        if !matches!(kind, RowFilter::None | RowFilter::Up) {
                            again.fill(0);
                            with_bpp!(
                                bpp,
                                unfilter_portable(kind, previous, &out[1..], &mut again)
                            );
                            assert_eq!(again, row, "{kind:?} {bpp} {pixels}");
                        }
                        previous = row;
                    }
                    let mut out = vec![0; rows.len()];
                    unfilter_rows(bpp, &above, &filtered, &mut out);
                    assert!(out == rows, "{kinds:?} {bpp} {pixels}");
                }
            }
        }
    }
}

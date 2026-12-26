//! From compressed pixels to rows.
//!
//! The decompressor writes into a small buffer that slides over the pixel data.
//! Rows are restored from there as soon as they are complete and go to where
//! they are wanted, so that nothing but the result has the size of the image.

use crate::checksum::adler32_continue;
use crate::deflate::{inflate_to, Bits, InflateError, Output, ROOM, WINDOW};
use crate::filter::{batch, filter_distance, max_batch, unfilter_rows};
use crate::info::{row_bytes, Info};
use crate::interlace::{passes, Pass};
use crate::DecodeError;

/// How much is decompressed between two times of restoring rows. Enough to
/// make moving the window rare, and little enough to stay in the cache.
const STRIDE: usize = 128 << 10;

/// How much data may wait until there are enough rows to restore at once.
const MAX_WAITING: usize = 512 << 10;

/// Takes the rows of an image.
pub(crate) trait Target {
    /// Takes some rows of a pass, from row `y` on. They are `row` bytes long and
    /// have their filter bytes in front. Rows of a pass come in order. An image
    /// without interlacing has a single pass.
    fn rows(&mut self, pass: &Pass, y: usize, row: usize, bpp: usize, filtered: &[u8]);
}

/// Appends the rows of an image that is not interlaced to a vector.
pub(crate) struct Append {
    pub data: Vec<u8>,
    /// What stands in for the row above the first one.
    zeros: Vec<u8>,
}

impl Append {
    pub fn new(row: usize, height: u32) -> Self {
        Append { data: Vec::with_capacity(row * height as usize), zeros: vec![0; row] }
    }
}

impl Target for Append {
    fn rows(&mut self, _: &Pass, y: usize, row: usize, bpp: usize, filtered: &[u8]) {
        let start = self.data.len();
        self.data.resize(start + filtered.len() / (1 + row) * row, 0);
        let (done, rows) = self.data.split_at_mut(start);
        let above = if y == 0 { &self.zeros } else { &done[start - row..] };
        unfilter_rows(bpp, above, filtered, rows);
    }
}

/// Calls a function with each restored row.
pub(crate) struct Each<F> {
    /// The row above and the rows being restored.
    rows: Vec<u8>,
    f: F,
}

impl<F: FnMut(&Pass, usize, &[u8])> Each<F> {
    pub fn new(f: F) -> Self {
        Each { rows: Vec::new(), f }
    }
}

impl<F: FnMut(&Pass, usize, &[u8])> Target for Each<F> {
    fn rows(&mut self, pass: &Pass, y: usize, row: usize, bpp: usize, filtered: &[u8]) {
        if y == 0 {
            self.rows.clear();
        } else {
            let last = self.rows.len() - row;
            self.rows.copy_within(last.., 0);
        }
        self.rows.resize(row + filtered.len() / (1 + row) * row, 0);
        let (above, rows) = self.rows.split_at_mut(row);
        unfilter_rows(bpp, above, filtered, rows);
        for (i, row) in rows.chunks_exact(row).enumerate() {
            (self.f)(pass, y + i, row);
        }
    }
}

/// The size of all rows of all passes, each with a filter byte in front. An error
/// if there cannot be as much in `parts`, so that small files do not make us
/// reserve a lot of memory.
pub(crate) fn filtered_size(
    info: &Info,
    width: u32,
    height: u32,
    parts: &[&[u8]],
    tolerant: bool,
) -> Result<usize, DecodeError> {
    let mut passes = passes(info.interlaced, width, height);
    let size = passes.try_fold(0usize, |sum, (_, w, h)| {
        let row = row_bytes(w, info.bits_per_pixel()).checked_add(1)?;
        sum.checked_add(row.checked_mul(h as usize)?)
    });
    let size = size.filter(|&size| size < isize::MAX as usize / 2).ok_or(DecodeError::TooLarge)?;
    // DEFLATE spends at least two bits on 258 bytes.
    if !tolerant && size / 1032 > parts.iter().map(|part| part.len()).sum() {
        return Err(DecodeError::Pixels(InflateError::Truncated));
    }
    Ok(size)
}

/// Decompresses the pixels of an image or frame and hands its rows to `target`.
/// Returns whether there was damage, which only a tolerant decoder accepts.
pub(crate) fn read(
    info: &Info,
    width: u32,
    height: u32,
    parts: &[&[u8]],
    tolerant: bool,
    target: &mut impl Target,
) -> Result<bool, DecodeError> {
    let bits_per_pixel = info.bits_per_pixel();
    let size = filtered_size(info, width, height, parts, tolerant)?;
    let passes = passes(info.interlaced, width, height)
        .map(|(pass, w, h)| (pass, row_bytes(w, bits_per_pixel), h));
    let mut rows = Rows {
        target,
        bpp: filter_distance(bits_per_pixel),
        passes,
        pass: None,
        y: 0,
        size,
        dropped: 0,
        next: 0,
        end: 0,
        adler: 1,
        bad_filter: false,
    };
    let longest = row_bytes(width, bits_per_pixel) + 1;
    // Rows that wait for others to be restored with.
    let batch = max_batch(filter_distance(bits_per_pixel)).saturating_mul(longest);
    let batch = if batch <= MAX_WAITING { batch } else { 0 };
    let kept = WINDOW.max(longest).max(batch);
    let mut buf = vec![0; size.min(kept + STRIDE) + ROOM];
    let result = decompress(parts, &mut buf, &mut rows);
    let mut damaged = false;
    if let Err(e) = result {
        if !tolerant || rows.dropped + rows.end == 0 {
            return Err(DecodeError::Pixels(e));
        }
        damaged = true;
        rows.fill_up(&buf);
    }
    if rows.bad_filter && !tolerant {
        return Err(DecodeError::Invalid("unknown row filter"));
    }
    Ok(damaged || rows.bad_filter)
}

/// Decompresses the zlib stream with the pixels.
fn decompress<T: Target, P: Iterator<Item = (Pass, usize, u32)>>(
    parts: &[&[u8]],
    buf: &mut Vec<u8>,
    rows: &mut Rows<T, P>,
) -> Result<(), InflateError> {
    let mut bits = Bits::new(parts, &[]);
    bits.zlib_header()?;
    let result = inflate_to(&mut bits, buf, rows);
    match (rows.dropped + rows.end).cmp(&rows.size) {
        // Surplus data after the last row does no harm.
        std::cmp::Ordering::Greater => Ok(()),
        std::cmp::Ordering::Equal => result.and_then(|_| bits.check_adler(rows.adler)),
        std::cmp::Ordering::Less => result.and(Err(InflateError::Truncated)),
    }
}

/// Finds the rows in the decompressed data.
struct Rows<'t, T, P> {
    target: &'t mut T,
    /// Bytes per pixel, for the filters.
    bpp: usize,
    /// Passes to come, with their row length and number of rows.
    passes: P,
    pass: Option<(Pass, usize, u32)>,
    /// The next row in the pass.
    y: u32,
    /// Size of all rows with their filter bytes.
    size: usize,
    /// Bytes that are no longer in the buffer.
    dropped: usize,
    /// Where in the buffer the next row starts, and where the data ends.
    next: usize,
    end: usize,
    /// Checksum of the data so far.
    adler: u32,
    bad_filter: bool,
}

impl<T: Target, P: Iterator<Item = (Pass, usize, u32)>> Rows<'_, T, P> {
    /// The pass of the next row, its row length and the number of rows left in it,
    /// or none after the last row.
    fn pass(&mut self) -> Option<(Pass, usize, u32)> {
        if self.pass.is_none_or(|(_, _, height)| self.y == height) {
            self.pass = self.passes.next();
            self.y = 0;
        }
        self.pass.map(|(pass, row, height)| (pass, row, height - self.y))
    }

    /// Hands out rows that are `len` bytes long after their filter bytes.
    fn emit(&mut self, pass: &Pass, len: usize, rows: &[u8]) {
        self.bad_filter |= rows.iter().step_by(1 + len).any(|&filter| filter > 4);
        self.target.rows(pass, self.y as usize, len, self.bpp, rows);
        self.y += (rows.len() / (1 + len)) as u32;
    }

    /// Makes up for missing data with zeros.
    fn fill_up(&mut self, buf: &[u8]) {
        let mut rest = &buf[self.next..self.end];
        while let Some((pass, len, _)) = self.pass() {
            let (row, others) = rest.split_at(rest.len().min(1 + len));
            let mut row = row.to_vec();
            row.resize(1 + len, 0);
            self.emit(&pass, len, &row);
            rest = others;
        }
    }
}

impl<T: Target, P: Iterator<Item = (Pass, usize, u32)>> Output for Rows<'_, T, P> {
    fn make_room(&mut self, buf: &mut Vec<u8>, pos: &mut usize) -> Result<(), InflateError> {
        self.adler = adler32_continue(self.adler, &buf[self.end..*pos]);
        self.end = *pos;
        while let Some((pass, len, left)) = self.pass() {
            let ready = ((self.end - self.next) / (1 + len)).min(left as usize);
            if ready == 0 {
                break;
            }
            let filters = buf[self.next..self.end].iter().step_by(1 + len).take(ready).copied();
            let more = left as usize > ready && self.dropped + self.end < self.size;
            let count = match batch(self.bpp, filters) {
                Some(count) => count,
                None if more && max_batch(self.bpp) * (1 + len) <= MAX_WAITING => break,
                None => 1,
            };
            let end = self.next + count * (1 + len);
            self.emit(&pass, len, &buf[self.next..end]);
            self.next = end;
        }
        if self.dropped + self.end > self.size {
            return Err(InflateError::TooLarge);
        }
        if buf.len() - self.end < ROOM {
            let keep = self.next.min(self.end.saturating_sub(WINDOW));
            buf.copy_within(keep..self.end, 0);
            self.dropped += keep;
            self.next -= keep;
            self.end -= keep;
            *pos = self.end;
        }
        Ok(())
    }
}

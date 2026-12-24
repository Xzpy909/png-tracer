//! DEFLATE (RFC 1951) and the zlib wrapper around it (RFC 1950).
//!
//! PNG stores its pixels and some of its metadata as zlib streams. The codec is
//! usable on its own for other formats built on DEFLATE.

mod compress;
mod costs;
mod huffman;
mod inflate;
mod optimal;

use crate::checksum::adler32;
pub use compress::deflate;
pub(crate) use inflate::{inflate_to, Consumer};
pub(crate) use optimal::estimate;
use std::fmt;

/// How much work the encoder puts into making the output small.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effort {
    /// No compression at all. Very fast, very large.
    Store,
    /// Quick matching, for temporary files and caches.
    Fast,
    /// A good trade between size and time.
    #[default]
    Balanced,
    /// The smallest output this crate can make, at many times the cost.
    Best,
}

/// Why a DEFLATE or zlib stream could not be decompressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InflateError {
    /// The input ended before the stream did.
    Truncated,
    /// The stream breaks the format's rules.
    Corrupt(&'static str),
    /// The data does not match the checksum stored after it.
    Checksum,
    /// The output would be larger than the given limit.
    TooLarge,
}

impl fmt::Display for InflateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InflateError::Truncated => f.write_str("compressed data ends too early"),
            InflateError::Corrupt(what) => write!(f, "corrupt compressed data: {what}"),
            InflateError::Checksum => f.write_str("decompressed data does not match its checksum"),
            InflateError::TooLarge => f.write_str("decompressed data exceeds the size limit"),
        }
    }
}

impl std::error::Error for InflateError {}

/// Decompresses a raw DEFLATE stream of at most `max_len` output bytes.
///
/// Returns the data and the number of input bytes the stream occupied.
pub fn inflate(input: &[u8], max_len: usize) -> Result<(Vec<u8>, usize), InflateError> {
    let mut out = Vec::new();
    let r = inflate_to(input, &mut out, max_len, &mut ());
    match r.error {
        Some(e) => Err(e),
        None => {
            out.truncate(r.written);
            Ok((out, r.consumed))
        }
    }
}

/// Decompresses a zlib stream of at most `max_len` output bytes and checks its Adler-32.
pub fn zlib_decompress(input: &[u8], max_len: usize) -> Result<Vec<u8>, InflateError> {
    let body = zlib_body(input)?;
    let (out, used) = inflate(body, max_len)?;
    check_adler(&body[used..], adler32(&out))?;
    Ok(out)
}

/// Compresses `data` into a zlib stream.
pub fn zlib_compress(data: &[u8], effort: Effort) -> Vec<u8> {
    let mut out = Vec::new();
    zlib_compress_to(data, effort, &mut out);
    out
}

pub(crate) fn zlib_compress_to(data: &[u8], effort: Effort, out: &mut Vec<u8>) {
    // 0x78: DEFLATE with a 32 KiB window. The second byte holds the level hint
    // and makes the pair a multiple of 31.
    out.extend_from_slice(match effort {
        Effort::Store | Effort::Fast => &[0x78, 0x01],
        Effort::Balanced => &[0x78, 0x9C],
        Effort::Best => &[0x78, 0xDA],
    });
    deflate(data, effort, out);
    out.extend_from_slice(&adler32(data).to_be_bytes());
}

/// Compresses with [`Effort::Best`] on several threads. The result does not
/// depend on their number.
pub(crate) fn zlib_compress_best(data: &[u8], threads: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(&[0x78, 0xDA]);
    compress::deflate_best(data, threads, out);
    out.extend_from_slice(&adler32(data).to_be_bytes());
}

/// Checks the two-byte zlib header and returns what follows it.
pub(crate) fn zlib_body(input: &[u8]) -> Result<&[u8], InflateError> {
    let [cmf, flg, body @ ..] = input else {
        return Err(InflateError::Truncated);
    };
    if cmf & 0x0F != 8 || cmf >> 4 > 7 {
        return Err(InflateError::Corrupt("unknown compression method"));
    }
    if !(*cmf as u32 * 256 + *flg as u32).is_multiple_of(31) {
        return Err(InflateError::Corrupt("bad zlib header check"));
    }
    if flg & 0x20 != 0 {
        return Err(InflateError::Corrupt("preset dictionary"));
    }
    Ok(body)
}

/// Compares the big-endian Adler-32 at the start of `trailer` with the actual one.
pub(crate) fn check_adler(trailer: &[u8], actual: u32) -> Result<(), InflateError> {
    let stored = trailer.first_chunk::<4>().ok_or(InflateError::Truncated)?;
    if u32::from_be_bytes(*stored) != actual {
        return Err(InflateError::Checksum);
    }
    Ok(())
}

/// Match lengths by symbol - 257: (base length, extra bits). RFC 1951, 3.2.5.
#[rustfmt::skip]
pub(crate) const LENGTHS: [(u16, u8); 29] = [
    (3, 0), (4, 0), (5, 0), (6, 0), (7, 0), (8, 0), (9, 0), (10, 0),
    (11, 1), (13, 1), (15, 1), (17, 1), (19, 2), (23, 2), (27, 2), (31, 2),
    (35, 3), (43, 3), (51, 3), (59, 3), (67, 4), (83, 4), (99, 4), (115, 4),
    (131, 5), (163, 5), (195, 5), (227, 5), (258, 0),
];

/// Match distances by symbol: (base distance, extra bits). RFC 1951, 3.2.5.
#[rustfmt::skip]
pub(crate) const DISTANCES: [(u16, u8); 30] = [
    (1, 0), (2, 0), (3, 0), (4, 0), (5, 1), (7, 1), (9, 2), (13, 2),
    (17, 3), (25, 3), (33, 4), (49, 4), (65, 5), (97, 5), (129, 6), (193, 6),
    (257, 7), (385, 7), (513, 8), (769, 8), (1025, 9), (1537, 9), (2049, 10), (3073, 10),
    (4097, 11), (6145, 11), (8193, 12), (12289, 12), (16385, 13), (24577, 13),
];

/// The order in which code length code lengths are stored. RFC 1951, 3.2.7.
pub(crate) const CODE_LENGTH_ORDER: [usize; 19] =
    [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

pub(crate) const END_OF_BLOCK: usize = 256;
pub(crate) const MIN_MATCH: usize = 3;
pub(crate) const MAX_MATCH: usize = 258;
pub(crate) const WINDOW: usize = 32768;

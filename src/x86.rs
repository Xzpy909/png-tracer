//! Code for x86-64 processors with instructions that the compiler does not
//! find by itself.
#![allow(unsafe_code)]

use crate::checksum::crc_continue;
use crate::filter::RowFilter;
use std::arch::x86_64::*;

/// Calls a function, which should be inlined, compiled for processors that can
/// shift by any register. False if this one cannot; then nothing was done.
#[inline]
pub(crate) fn with_bmi2<T>(state: &mut T, f: impl FnOnce(&mut T)) -> bool {
    #[target_feature(enable = "bmi1,bmi2")]
    fn call<T>(state: &mut T, f: impl FnOnce(&mut T)) {
        f(state)
    }
    let able = is_x86_feature_detected!("bmi1") && is_x86_feature_detected!("bmi2");
    if able {
        // SAFETY: the processor has BMI1 and BMI2.
        unsafe { call(state, f) }
    }
    able
}

/// Restores a row with a filter that looks to the left.
pub(crate) fn unfilter<const N: usize>(
    filter: RowFilter,
    above: &[u8],
    from: &[u8],
    to: &mut [u8],
) {
    // SAFETY: every x86-64 processor has SSE2.
    unsafe { unfilter_sse2::<N>(filter, above, from, to) }
}

/// Restores four rows with the Paeth filter at once. False if this processor
/// cannot, or if the rows are too short for it.
pub(crate) fn unfilter_paeth4<const N: usize>(
    above: &[u8],
    from: [&[u8]; 4],
    to: [&mut [u8]; 4],
) -> bool {
    let able = above.len() >= 16 * N && is_x86_feature_detected!("avx2");
    if able {
        // SAFETY: the processor has AVX2.
        unsafe { paeth4_avx2::<N>(above, from, to) }
    }
    able
}

/// Four rows being restored at once, each in a quarter of a vector and two
/// pixels behind the row above it.
struct Wave {
    /// The last pixels, and the ones before those.
    last: __m256i,
    before: __m256i,
    /// The pixels above the last ones.
    above: __m256i,
}

impl Wave {
    #[target_feature(enable = "avx2")]
    fn new() -> Self {
        let zero = _mm256_setzero_si256();
        Wave { last: zero, before: zero, above: zero }
    }

    /// Restores the next pixel `x` of each row. `above` is that above the first row.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn step(&mut self, above: u32, x: [u32; 4]) -> [u32; 4] {
        let x = _mm_set_epi32(x[3] as i32, x[2] as i32, x[1] as i32, x[0] as i32);
        let x = _mm256_cvtepu8_epi16(x);
        let above = _mm256_castsi128_si256(_mm_cvtepu8_epi16(_mm_cvtsi32_si128(above as i32)));
        let b = _mm256_blend_epi32::<0b11>(
            _mm256_permute4x64_epi64::<0b10_01_00_00>(self.before),
            above,
        );
        // As in `paeth`.
        let s = _mm256_sub_epi16(
            _mm256_add_epi16(_mm256_add_epi16(self.above, self.above), self.above),
            b,
        );
        let t = _mm256_sub_epi16(s, b);
        let half = _mm256_srai_epi16::<1>(s);
        let not_low = _mm256_cmpgt_epi16(self.last, _mm256_min_epi16(half, t));
        let not_high =
            _mm256_cmpgt_epi16(_mm256_max_epi16(_mm256_sub_epi16(s, half), t), self.last);
        // Both can only be false if a = b, and then either will do.
        let p = _mm256_or_si256(
            _mm256_or_si256(
                _mm256_andnot_si256(not_low, _mm256_min_epi16(self.last, b)),
                _mm256_andnot_si256(not_high, _mm256_max_epi16(self.last, b)),
            ),
            _mm256_and_si256(_mm256_and_si256(not_low, not_high), self.above),
        );
        self.before = self.last;
        self.last = _mm256_add_epi8(p, x);
        self.above = b;
        let out = _mm256_packus_epi16(self.last, self.last);
        let (low, high) = (_mm256_castsi256_si128(out), _mm256_extracti128_si256::<1>(out));
        let (low, high) = (_mm_cvtsi128_si64(low) as u64, _mm_cvtsi128_si64(high) as u64);
        [low as u32, (low >> 32) as u32, high as u32, (high >> 32) as u32]
    }
}

/// A pixel depends on the one before it, which leaves the processor waiting.
/// But a row can be restored while the row above is, two pixels behind it. So
/// each quarter of a vector works on a row of its own.
#[target_feature(enable = "avx2")]
fn paeth4_avx2<const N: usize>(above: &[u8], from: [&[u8]; 4], mut to: [&mut [u8]; 4]) {
    let mut wave = Wave::new();
    let pixels = above.len() / N;
    // In step `i`, row `r` is at pixel `i - 2 * r`. At both ends some rows have none.
    let careful = |i: usize, wave: &mut Wave, to: &mut [&mut [u8]; 4]| {
        let at = |r: usize| i.checked_sub(2 * r).filter(|&p| p < pixels).map(|p| p * N..p * N + N);
        let read = |row: &[u8], r| {
            let mut bytes = [0; 4];
            if let Some(range) = at(r) {
                bytes[..N].copy_from_slice(&row[range]);
            }
            u32::from_le_bytes(bytes)
        };
        let out = wave.step(read(above, 0), std::array::from_fn(|r| read(from[r], r)));
        for (r, out) in out.into_iter().enumerate() {
            if let Some(range) = at(r) {
                to[r][range].copy_from_slice(&out.to_le_bytes()[..N]);
            }
        }
    };
    (0..6).for_each(|i| careful(i, &mut wave, &mut to));

    // In between all have one.
    let mut steps = pixels - 6;
    if N == 3 {
        // Reading and writing four bytes at a time is quicker, except at the
        // end. The fourth is one of the next pixel, which the next step corrects.
        steps -= 1;
        let len = 3 * steps + 1;
        let above = &above[6 * N..][..len];
        let from: [&[u8]; 4] = std::array::from_fn(|r| &from[r][(6 - 2 * r) * N..][..len]);
        let mut r = 4;
        let [to0, to1, to2, to3] = to.each_mut().map(|row| {
            r -= 1;
            &mut row[2 * r * N..][..len]
        });
        for i in 0..steps {
            let at = 3 * i..3 * i + 4;
            let read = |row: &[u8]| number::<4>(row[at.clone()].first_chunk().expect("four bytes"));
            let out = wave.step(read(above), from.map(read)).map(u32::to_le_bytes);
            to0[at.clone()].copy_from_slice(&out[0]);
            to1[at.clone()].copy_from_slice(&out[1]);
            to2[at.clone()].copy_from_slice(&out[2]);
            to3[at].copy_from_slice(&out[3]);
        }
    } else {
        // Slices of equal length need no checks in the loop.
        let above = &above.as_chunks::<N>().0[6..][..steps];
        let from: [&[[u8; N]]; 4] =
            std::array::from_fn(|r| &from[r].as_chunks::<N>().0[6 - 2 * r..][..steps]);
        let mut r = 4;
        let [to0, to1, to2, to3] = to.each_mut().map(|row| {
            r -= 1;
            &mut row.as_chunks_mut::<N>().0[2 * r..][..steps]
        });
        for i in 0..steps {
            let out = wave.step(number(&above[i]), from.map(|row| number(&row[i])));
            let out = out.map(u32::to_le_bytes);
            to0[i].copy_from_slice(&out[0][..N]);
            to1[i].copy_from_slice(&out[1][..N]);
            to2[i].copy_from_slice(&out[2][..N]);
            to3[i].copy_from_slice(&out[3][..N]);
        }
    }
    (6 + steps..pixels + 6).for_each(|i| careful(i, &mut wave, &mut to));
}

/// The bytes of a pixel as a number.
#[inline(always)]
fn number<const N: usize>(pixel: &[u8; N]) -> u32 {
    match pixel[..] {
        [a] => a as u32,
        [a, b] => u16::from_le_bytes([a, b]) as u32,
        [a, b, c] => u16::from_le_bytes([a, b]) as u32 | (c as u32) << 16,
        [a, b, c, d] => u32::from_le_bytes([a, b, c, d]),
        _ => unreachable!("up to four bytes"),
    }
}

#[inline]
#[target_feature(enable = "sse2")]
fn load<const N: usize>(pixel: &[u8; N]) -> __m128i {
    let mut bytes = [0; 8];
    bytes[..N].copy_from_slice(pixel);
    _mm_cvtsi64_si128(i64::from_le_bytes(bytes))
}

#[inline]
#[target_feature(enable = "sse2")]
fn store<const N: usize>(pixel: &mut [u8; N], v: __m128i) {
    pixel.copy_from_slice(&_mm_cvtsi128_si64(v).to_le_bytes()[..N]);
}

/// The Paeth predictor for eight 16-bit numbers.
///
/// The definition, written as in `filter::paeth`, picks max(a, b) if
/// 3c - a - b <= min(a, b), else min(a, b) if max(a, b) <= 3c - a - b, else c.
/// Solved for a, which is known last, that is
///
///   max(a, b)  if a >= (3c - b) / 2  and  a >= 3c - 2b
///   min(a, b)  if a <= (3c - b) / 2  and  a <= 3c - 2b
///   c          otherwise
///
/// so that only comparisons with known limits have to wait for a.
#[inline]
#[target_feature(enable = "sse2")]
fn paeth(a: __m128i, b: __m128i, c: __m128i) -> __m128i {
    let s = _mm_sub_epi16(_mm_add_epi16(_mm_add_epi16(c, c), c), b);
    let t = _mm_sub_epi16(s, b);
    let half = _mm_srai_epi16::<1>(s);
    let not_low = _mm_cmpgt_epi16(a, _mm_min_epi16(half, t));
    let not_high = _mm_cmpgt_epi16(_mm_max_epi16(_mm_sub_epi16(s, half), t), a);
    // Both can only be false if a = b, and then either will do.
    _mm_or_si128(
        _mm_or_si128(
            _mm_andnot_si128(not_low, _mm_min_epi16(a, b)),
            _mm_andnot_si128(not_high, _mm_max_epi16(a, b)),
        ),
        _mm_and_si128(_mm_and_si128(not_low, not_high), c),
    )
}

#[target_feature(enable = "sse2")]
fn unfilter_sse2<const N: usize>(filter: RowFilter, above: &[u8], from: &[u8], to: &mut [u8]) {
    let (above, from, to) =
        (above.as_chunks::<N>().0, from.as_chunks::<N>().0, to.as_chunks_mut::<N>().0);
    let pixels = to.iter_mut().zip(from).zip(above);
    let zero = _mm_setzero_si128();
    match filter {
        RowFilter::Sub => {
            let mut a = zero;
            for ((to, x), _) in pixels {
                a = _mm_add_epi8(a, load(x));
                store(to, a);
            }
        }
        RowFilter::Average => {
            // There is an instruction for the mean, but it rounds up. On
            // complements that is rounding down: with n = !a, the restored
            // byte x + (a + b) / 2 is the complement of mean(n, !b) - x.
            let ones = _mm_set1_epi8(-1);
            let mut n = ones;
            for ((to, x), b) in pixels {
                n = _mm_sub_epi8(_mm_avg_epu8(n, _mm_xor_si128(load(b), ones)), load(x));
                store(to, _mm_xor_si128(n, ones));
            }
        }
        RowFilter::Paeth => {
            let (mut a, mut c) = (zero, zero);
            for ((to, x), b) in pixels {
                let b = _mm_unpacklo_epi8(load(b), zero);
                let x = _mm_unpacklo_epi8(load(x), zero);
                let p = paeth(a, b, c);
                // The upper halves stay zero.
                a = _mm_add_epi8(p, x);
                c = b;
                store(to, _mm_packus_epi16(a, a));
            }
        }
        RowFilter::None | RowFilter::Up => unreachable!("handled by the caller"),
    }
}

/// Adds an opaque alpha to the first pixels of a row. Gives what is left to do.
pub(crate) fn rgb_to_rgba<'a, 'b>(
    row: &'a [u8],
    out: &'b mut [[u8; 4]],
) -> (&'a [u8], &'b mut [[u8; 4]]) {
    if !is_x86_feature_detected!("ssse3") {
        return (row, out);
    }
    // SAFETY: the processor has SSSE3.
    let done = unsafe { rgb_to_rgba_ssse3(row, out) };
    (&row[3 * done..], &mut out[done..])
}

#[target_feature(enable = "ssse3")]
fn rgb_to_rgba_ssse3(row: &[u8], out: &mut [[u8; 4]]) -> usize {
    let order = _mm_setr_epi8(0, 1, 2, -1, 3, 4, 5, -1, 6, 7, 8, -1, 9, 10, 11, -1);
    let alpha = _mm_set1_epi32(0xFF << 24);
    let mut done = 0;
    for to in out.as_chunks_mut::<4>().0 {
        // Twelve of these bytes are used.
        let Some(from) = row[3 * done..].first_chunk::<16>() else { break };
        store16(to.as_flattened_mut(), _mm_or_si128(_mm_shuffle_epi8(load16(from), order), alpha));
        done += 4;
    }
    done
}

/// Turns the first gray values of a row into opaque pixels. Gives what is left to do.
pub(crate) fn gray_to_rgba<'a, 'b>(
    row: &'a [u8],
    out: &'b mut [[u8; 4]],
) -> (&'a [u8], &'b mut [[u8; 4]]) {
    // SAFETY: every x86-64 processor has SSE2.
    let done = unsafe { gray_to_rgba_sse2(row, out) };
    (&row[done..], &mut out[done..])
}

#[target_feature(enable = "sse2")]
fn gray_to_rgba_sse2(row: &[u8], out: &mut [[u8; 4]]) -> usize {
    let alpha = _mm_set1_epi8(-1);
    let blocks = out.as_chunks_mut::<16>().0.iter_mut().zip(row.as_chunks::<16>().0);
    let done = 16 * blocks.len();
    for (to, from) in blocks {
        let v = load16(from);
        let (low, high) = (_mm_unpacklo_epi8(v, v), _mm_unpackhi_epi8(v, v));
        let (low_a, high_a) = (_mm_unpacklo_epi8(v, alpha), _mm_unpackhi_epi8(v, alpha));
        let [a, b, c, d] = to.as_chunks_mut::<4>().0 else { unreachable!("sixteen pixels") };
        store16(a.as_flattened_mut(), _mm_unpacklo_epi16(low, low_a));
        store16(b.as_flattened_mut(), _mm_unpackhi_epi16(low, low_a));
        store16(c.as_flattened_mut(), _mm_unpacklo_epi16(high, high_a));
        store16(d.as_flattened_mut(), _mm_unpackhi_epi16(high, high_a));
    }
    done
}

#[inline]
#[target_feature(enable = "sse2")]
fn load16(from: &[u8; 16]) -> __m128i {
    // SAFETY: there are 16 bytes, and the load may be unaligned.
    unsafe { _mm_loadu_si128(from.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "sse2")]
fn store16(to: &mut [u8], v: __m128i) {
    let to: &mut [u8; 16] = to.try_into().expect("sixteen bytes");
    // SAFETY: there are 16 bytes, and the store may be unaligned.
    unsafe { _mm_storeu_si128(to.as_mut_ptr().cast(), v) }
}

/// What to multiply with to move 64 bits of a CRC-32 on by `bits` bits: x to
/// that power, modulo the CRC's polynomial. Everything is bit-reversed, hence
/// the shift to the left.
const fn crc_shift(bits: u32) -> i64 {
    let mut power = 1u32 << 31;
    let mut i = 0;
    while i < bits {
        power = if power & 1 != 0 { 0xEDB8_8320 ^ (power >> 1) } else { power >> 1 };
        i += 1;
    }
    (power as i64) << 1
}

/// Adds the start of `data` to the state of a CRC-32. Gives the new state and
/// the data that is left.
pub(crate) fn crc32(state: u32, data: &[u8]) -> (u32, &[u8]) {
    if data.len() < 128 || !is_x86_feature_detected!("pclmulqdq") {
        return (state, data);
    }
    // SAFETY: the processor has PCLMULQDQ.
    unsafe { crc32_pclmul(state, data) }
}

#[target_feature(enable = "pclmulqdq")]
fn crc32_pclmul(state: u32, data: &[u8]) -> (u32, &[u8]) {
    // Moves `v` on by the distance that `shift` stands for and adds `next`.
    let fold = |v, shift, next| {
        let low = _mm_clmulepi64_si128::<0x00>(v, shift);
        let high = _mm_clmulepi64_si128::<0x11>(v, shift);
        _mm_xor_si128(_mm_xor_si128(low, high), next)
    };
    let (blocks, rest) = data.as_chunks::<16>();
    let (fours, others) = blocks.as_chunks::<4>();
    let [first, fours @ ..] = fours else { return (state, data) };
    let mut v = first.each_ref().map(|block| load16(block));
    v[0] = _mm_xor_si128(v[0], _mm_cvtsi32_si128(state as i32));
    let shift = _mm_set_epi64x(const { crc_shift(512 - 32) }, const { crc_shift(512 + 32) });
    for four in fours {
        for (v, next) in v.iter_mut().zip(four) {
            *v = fold(*v, shift, load16(next));
        }
    }
    let shift = _mm_set_epi64x(const { crc_shift(128 - 32) }, const { crc_shift(128 + 32) });
    let mut all = v[0];
    for &next in &v[1..] {
        all = fold(all, shift, next);
    }
    for next in others {
        all = fold(all, shift, load16(next));
    }
    // What is left has the checksum of all of it.
    let low = _mm_cvtsi128_si64(all) as u64;
    let high = _mm_cvtsi128_si64(_mm_unpackhi_epi64(all, all)) as u64;
    let left = ((high as u128) << 64 | low as u128).to_le_bytes();
    (crc_continue(0, &left), rest)
}

/// Adds the start of `data` to an Adler-32. Gives the new one and the data that
/// is left.
pub(crate) fn adler32(before: u32, data: &[u8]) -> (u32, &[u8]) {
    if data.len() < 32 || !is_x86_feature_detected!("avx2") {
        return (before, data);
    }
    // SAFETY: the processor has AVX2.
    unsafe { adler32_avx2(before, data) }
}

#[target_feature(enable = "avx2")]
fn adler32_avx2(before: u32, data: &[u8]) -> (u32, &[u8]) {
    const MOD: u32 = 65521;
    // As many blocks as cannot overflow 32 bits.
    const RUN: usize = 5552 / 32;
    let (mut a, mut b) = (before & 0xFFFF, before >> 16);
    let (blocks, rest) = data.as_chunks::<32>();
    let zero = _mm256_setzero_si256();
    // How often the bytes of a block count in b by its end.
    let weights = _mm256_sub_epi8(
        _mm256_set1_epi8(32),
        _mm256_setr_epi8(
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
            24, 25, 26, 27, 28, 29, 30, 31,
        ),
    );
    for run in blocks.chunks(RUN) {
        // Sums of bytes, of bytes by weight, and of the first sum before each block.
        let (mut sum, mut weighted, mut sums) = (zero, zero, zero);
        for block in run {
            // SAFETY: a block has 32 bytes, and the load may be unaligned.
            let v = unsafe { _mm256_loadu_si256(block.as_ptr().cast()) };
            sums = _mm256_add_epi32(sums, sum);
            sum = _mm256_add_epi32(sum, _mm256_sad_epu8(v, zero));
            let pairs = _mm256_maddubs_epi16(v, weights);
            weighted = _mm256_add_epi32(weighted, _mm256_madd_epi16(pairs, _mm256_set1_epi16(1)));
        }
        let total = |v| {
            let v = _mm_add_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
            let v = _mm_add_epi32(v, _mm_shuffle_epi32::<0b01_00_11_10>(v));
            _mm_cvtsi128_si32(_mm_add_epi32(v, _mm_shuffle_epi32::<0b00_00_00_01>(v))) as u32
        };
        b = (b + 32 * (a * run.len() as u32 + total(sums)) + total(weighted)) % MOD;
        a = (a + total(sum)) % MOD;
    }
    (b << 16 | a, rest)
}

/// Restores eight rows with one byte per pixel at once, whatever their filters.
/// False if the rows are too short for it.
pub(crate) fn unfilter_gray8(
    filters: [u8; 8],
    above: &[u8],
    from: [&[u8]; 8],
    to: [&mut [u8]; 8],
) -> bool {
    let able = above.len() >= 32;
    if able {
        // SAFETY: every x86-64 processor has SSE2.
        unsafe { gray8_sse2(filters, above, from, to) }
    }
    able
}

/// Eight rows being restored at once, like [`Wave`] but with a row in each sixteen bits.
struct GrayWave {
    /// Which rows have a filter.
    sub: __m128i,
    up: __m128i,
    average: __m128i,
    paeth: __m128i,
    /// The last pixels, and the ones before those.
    last: __m128i,
    before: __m128i,
    /// The pixels above the last ones.
    above: __m128i,
}

impl GrayWave {
    #[target_feature(enable = "sse2")]
    fn new(filters: [u8; 8]) -> Self {
        let rows = |filter: RowFilter| {
            let bytes = _mm_cvtsi64_si128(i64::from_le_bytes(filters));
            let mask = _mm_cmpeq_epi8(bytes, _mm_set1_epi8(filter as i8));
            _mm_unpacklo_epi8(mask, mask)
        };
        GrayWave {
            sub: rows(RowFilter::Sub),
            up: rows(RowFilter::Up),
            average: rows(RowFilter::Average),
            paeth: rows(RowFilter::Paeth),
            last: _mm_setzero_si128(),
            before: _mm_setzero_si128(),
            above: _mm_setzero_si128(),
        }
    }

    /// Restores the next pixel of each row, in 16 bits. `above` is that above the
    /// first row.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn step(&mut self, above: u8, x: __m128i) -> __m128i {
        let (a, c) = (self.last, self.above);
        let b = _mm_or_si128(_mm_slli_si128::<2>(self.before), _mm_cvtsi32_si128(above as i32));
        let mean = _mm_srli_epi16::<1>(_mm_add_epi16(a, b));
        let p = _mm_or_si128(
            _mm_or_si128(_mm_and_si128(a, self.sub), _mm_and_si128(b, self.up)),
            _mm_or_si128(
                _mm_and_si128(mean, self.average),
                _mm_and_si128(paeth(a, b, c), self.paeth),
            ),
        );
        self.before = a;
        self.last = _mm_add_epi8(p, x);
        self.above = b;
        self.last
    }
}

#[target_feature(enable = "sse2")]
fn gray8_sse2(filters: [u8; 8], above: &[u8], from: [&[u8]; 8], mut to: [&mut [u8]; 8]) {
    let mut wave = GrayWave::new(filters);
    let pixels = above.len();
    // In step `i`, row `r` is at pixel `i - 2 * r`. At both ends some rows have none.
    let careful = |i: usize, wave: &mut GrayWave, to: &mut [&mut [u8]; 8]| {
        let at = |r: usize| i.checked_sub(2 * r).filter(|&at| at < pixels);
        let x = std::array::from_fn(|r| at(r).map_or(0, |at| from[r][at]));
        let x = _mm_unpacklo_epi8(_mm_cvtsi64_si128(i64::from_le_bytes(x)), _mm_setzero_si128());
        let out = wave.step(above.get(i).map_or(0, |&b| b), x);
        let out = _mm_cvtsi128_si64(_mm_packus_epi16(out, out)).to_le_bytes();
        for (r, out) in out.into_iter().enumerate() {
            if let Some(at) = at(r) {
                to[r][at] = out;
            }
        }
    };
    (0..14).for_each(|i| careful(i, &mut wave, &mut to));
    // In between all have one. Eight steps at a time, a block of 8 x 8 pixels
    // is turned on its side, restored and turned back.
    let blocks = (pixels - 14) / 8;
    let middle = &above[14..].as_chunks::<8>().0[..blocks];
    let x: [&[[u8; 8]]; 8] =
        std::array::from_fn(|r| &from[r][14 - 2 * r..].as_chunks().0[..blocks]);
    let mut r = 8;
    let mut y = to.each_mut().map(|row| {
        r -= 1;
        &mut row[2 * r..].as_chunks_mut::<8>().0[..blocks]
    });
    for i in 0..blocks {
        let columns = transpose(x.map(|row| _mm_cvtsi64_si128(i64::from_le_bytes(row[i]))));
        let mut out = [_mm_setzero_si128(); 8];
        for ((out, &above), x) in out.iter_mut().zip(&middle[i]).zip(columns) {
            let v = wave.step(above, _mm_unpacklo_epi8(x, _mm_setzero_si128()));
            *out = _mm_packus_epi16(v, v);
        }
        for (row, out) in y.iter_mut().zip(transpose(out)) {
            row[i] = _mm_cvtsi128_si64(out).to_le_bytes();
        }
    }
    (14 + 8 * blocks..pixels + 14).for_each(|i| careful(i, &mut wave, &mut to));
}

/// Swaps rows and columns of 8 x 8 bytes, which are in the lower halves.
#[inline]
#[target_feature(enable = "sse2")]
fn transpose(rows: [__m128i; 8]) -> [__m128i; 8] {
    let [a, b, c, d, e, f, g, h] = rows;
    let (ab, cd) = (_mm_unpacklo_epi8(a, b), _mm_unpacklo_epi8(c, d));
    let (ef, gh) = (_mm_unpacklo_epi8(e, f), _mm_unpacklo_epi8(g, h));
    let (abcd, efgh) = (_mm_unpacklo_epi16(ab, cd), _mm_unpacklo_epi16(ef, gh));
    let (abcd2, efgh2) = (_mm_unpackhi_epi16(ab, cd), _mm_unpackhi_epi16(ef, gh));
    let (v0, v2) = (_mm_unpacklo_epi32(abcd, efgh), _mm_unpackhi_epi32(abcd, efgh));
    let (v4, v6) = (_mm_unpacklo_epi32(abcd2, efgh2), _mm_unpackhi_epi32(abcd2, efgh2));
    let upper = |v| _mm_unpackhi_epi64(v, v);
    [v0, upper(v0), v2, upper(v2), v4, upper(v4), v6, upper(v6)]
}

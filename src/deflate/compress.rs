//! The DEFLATE encoder: block writing and the two quick match finders.

use super::costs::Costs;
use super::huffman::{code_lengths, codes, BitWriter};
use super::{
    Effort, CODE_LENGTH_ORDER, DISTANCES, END_OF_BLOCK, LENGTHS, MAX_MATCH, MIN_MATCH, WINDOW,
};

/// Compresses `data` into a raw DEFLATE stream appended to `out`.
pub fn deflate(data: &[u8], effort: Effort, out: &mut Vec<u8>) {
    let mut writer = BitWriter::new(out);
    match effort {
        _ if data.is_empty() => write_fixed(&mut writer, &[], true),
        Effort::Store => write_stored(&mut writer, data, true),
        Effort::Fast => fast(data, &mut writer),
        Effort::Balanced => lazy(data, &mut writer),
        Effort::Best => super::optimal::compress(data, 1, &mut writer),
    }
    writer.align();
}

/// The same with [`Effort::Best`], on several threads.
pub(super) fn deflate_best(data: &[u8], threads: usize, out: &mut Vec<u8>) {
    let mut writer = BitWriter::new(out);
    super::optimal::compress(data, threads, &mut writer);
    writer.align();
}

// ---------------------------------------------------------------------------
// Tokens

/// A literal byte, or a match with its length and distance.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Token(u32);

impl Token {
    const MATCH: u32 = 1 << 31;

    #[inline(always)]
    pub fn literal(byte: u8) -> Self {
        Token(byte as u32)
    }

    #[inline(always)]
    pub fn matched(len: usize, distance: usize) -> Self {
        Token(Self::MATCH | ((len - MIN_MATCH) as u32) << 16 | (distance - 1) as u32)
    }

    #[inline(always)]
    fn is_match(self) -> bool {
        self.0 & Self::MATCH != 0
    }

    #[inline(always)]
    fn len(self) -> usize {
        (self.0 >> 16 & 0xFF) as usize + MIN_MATCH
    }

    #[inline(always)]
    fn distance(self) -> usize {
        (self.0 & 0x7FFF) as usize + 1
    }

    /// Input bytes the token stands for.
    #[inline(always)]
    pub fn span(self) -> usize {
        if self.is_match() {
            self.len()
        } else {
            1
        }
    }
}

const fn length_symbols() -> [u8; MAX_MATCH + 1] {
    let mut t = [0u8; MAX_MATCH + 1];
    let mut sym = 0;
    while sym < 29 {
        let mut len = LENGTHS[sym].0 as usize;
        // The last symbol overrides the end of the one before it.
        while len <= MAX_MATCH {
            t[len] = sym as u8;
            len += 1;
        }
        sym += 1;
    }
    t
}

static LENGTH_SYMBOLS: [u8; MAX_MATCH + 1] = length_symbols();

/// Length symbol minus 257.
#[inline(always)]
pub(super) fn length_symbol(len: usize) -> usize {
    LENGTH_SYMBOLS[len] as usize
}

/// From distance 5 on, each power of two of (distance - 1) is halved between two symbols.
#[inline(always)]
pub(super) fn distance_symbol(distance: usize) -> usize {
    let d = (distance - 1) as u32;
    if d < 2 {
        return d as usize;
    }
    let log = d.ilog2();
    (2 * log + (d >> (log - 1) & 1)) as usize
}

/// Symbol counts of a block.
#[derive(Clone)]
pub(super) struct Histogram {
    pub litlen: [u32; 286],
    pub dist: [u32; 30],
}

impl Histogram {
    pub fn new() -> Self {
        Histogram { litlen: [0; 286], dist: [0; 30] }
    }

    pub fn of(tokens: &[Token]) -> Self {
        let mut h = Self::new();
        for &t in tokens {
            if t.is_match() {
                h.litlen[257 + length_symbol(t.len())] += 1;
                h.dist[distance_symbol(t.distance())] += 1;
            } else {
                h.litlen[t.0 as usize & 0xFF] += 1;
            }
        }
        h.litlen[END_OF_BLOCK] = 1;
        h
    }

    pub fn add(&mut self, other: &Histogram) {
        for (a, b) in self.litlen.iter_mut().zip(&other.litlen) {
            *a += b;
        }
        for (a, b) in self.dist.iter_mut().zip(&other.dist) {
            *a += b;
        }
        self.litlen[END_OF_BLOCK] = 1;
    }

    /// Extra bits after the symbols, which cost the same under any code.
    fn extra_bits(&self) -> u64 {
        let lengths = self.litlen[257..].iter().zip(&LENGTHS);
        let distances = self.dist.iter().zip(&DISTANCES);
        lengths.chain(distances).map(|(&n, &(_, bits))| n as u64 * bits as u64).sum()
    }

    /// Estimated size in bits of a dynamic block, from entropy.
    pub fn estimate(&self) -> f32 {
        fn part(freqs: &[u32]) -> f32 {
            let total: u32 = freqs.iter().sum();
            if total == 0 {
                return 0.0;
            }
            let log_total = (total as f32).log2();
            let mut bits = 0.0;
            for &f in freqs {
                if f > 0 {
                    // Naming a symbol in the header costs about 3 bits.
                    bits += f as f32 * (log_total - (f as f32).log2()).max(0.5) + 3.0;
                }
            }
            bits
        }
        part(&self.litlen) + part(&self.dist) + self.extra_bits() as f32 + 60.0
    }
}

// ---------------------------------------------------------------------------
// Blocks

/// The codes of a block along with their compressed description.
struct Codes {
    litlen_lens: [u8; 288],
    dist_lens: [u8; 32],
    /// Code length symbols with their extra bits, and the code for them.
    header: Vec<(u8, u8)>,
    header_lens: [u8; 19],
    litlen_count: usize,
    dist_count: usize,
    header_count: usize,
    /// Size of the whole block in bits.
    bits: u64,
}

impl Codes {
    fn fixed(hist: &Histogram) -> Self {
        let mut litlen_lens = [8u8; 288];
        litlen_lens[144..256].fill(9);
        litlen_lens[256..280].fill(7);
        let mut codes = Codes {
            litlen_lens,
            dist_lens: [5; 32],
            header: Vec::new(),
            header_lens: [0; 19],
            litlen_count: 0,
            dist_count: 0,
            header_count: 0,
            bits: 0,
        };
        codes.bits = 3 + codes.body_bits(hist);
        codes
    }

    fn dynamic(hist: &Histogram) -> Self {
        let mut litlen_lens = [0u8; 288];
        let mut dist_lens = [0u8; 32];
        code_lengths(&hist.litlen, 15, &mut litlen_lens[..286]);
        code_lengths(&hist.dist, 15, &mut dist_lens[..30]);
        let mut codes = Self::with_lengths(litlen_lens, dist_lens);
        codes.bits += codes.body_bits(hist);
        codes
    }

    fn with_lengths(mut litlen_lens: [u8; 288], mut dist_lens: [u8; 32]) -> Self {
        // Some decoders reject codes with a single symbol, so complete them.
        for lens in [&mut litlen_lens[..], &mut dist_lens[..]] {
            let used = lens.iter().filter(|&&l| l > 0).count();
            if used < 2 {
                let first = lens.iter().position(|&l| l > 0).unwrap_or(0);
                lens[first] = 1;
                lens[if first == 0 { 1 } else { 0 }] = 1;
            }
        }
        let used = |lens: &[u8]| lens.iter().rposition(|&l| l > 0).map_or(0, |i| i + 1);
        let litlen_count = used(&litlen_lens).max(257);
        let dist_count = used(&dist_lens).max(1);

        let mut all = [0u8; 288 + 32];
        all[..litlen_count].copy_from_slice(&litlen_lens[..litlen_count]);
        all[litlen_count..litlen_count + dist_count].copy_from_slice(&dist_lens[..dist_count]);
        let header = run_lengths(&all[..litlen_count + dist_count]);

        let mut freqs = [0u32; 19];
        for &(sym, _) in &header {
            freqs[sym as usize] += 1;
        }
        let mut header_lens = [0u8; 19];
        code_lengths(&freqs, 7, &mut header_lens);
        // This code must be complete.
        if header_lens.iter().filter(|&&l| l > 0).count() < 2 {
            let other = if header_lens[0] == 0 { 0 } else { 18 };
            header_lens[other] = 1;
        }
        let header_count = CODE_LENGTH_ORDER
            .iter()
            .rposition(|&i| header_lens[i] > 0)
            .map_or(4, |i| (i + 1).max(4));
        let mut bits = 3 + 14 + 3 * header_count as u64;
        for (sym, &f) in freqs.iter().enumerate() {
            bits += f as u64 * (header_lens[sym] as u64 + repeat_bits(sym as u8) as u64);
        }
        Codes {
            litlen_lens,
            dist_lens,
            header,
            header_lens,
            litlen_count,
            dist_count,
            header_count,
            bits,
        }
    }

    fn body_bits(&self, hist: &Histogram) -> u64 {
        let litlen = hist.litlen.iter().zip(&self.litlen_lens);
        let dist = hist.dist.iter().zip(&self.dist_lens);
        litlen.chain(dist).map(|(&n, &l)| n as u64 * l as u64).sum::<u64>() + hist.extra_bits()
    }

    fn write_header(&self, w: &mut BitWriter) {
        w.put(self.litlen_count as u32 - 257, 5);
        w.put(self.dist_count as u32 - 1, 5);
        w.put(self.header_count as u32 - 4, 4);
        for &i in &CODE_LENGTH_ORDER[..self.header_count] {
            w.put(self.header_lens[i] as u32, 3);
        }
        let mut header_codes = [0u16; 19];
        codes(&self.header_lens, &mut header_codes);
        for &(sym, extra) in &self.header {
            w.put(header_codes[sym as usize] as u32, self.header_lens[sym as usize] as u32);
            w.put(extra as u32, repeat_bits(sym) as u32);
        }
    }

    fn write_body(&self, w: &mut BitWriter, tokens: &[Token]) {
        let mut litlen_codes = [0u16; 288];
        let mut dist_codes = [0u16; 32];
        codes(&self.litlen_lens, &mut litlen_codes);
        codes(&self.dist_lens, &mut dist_codes);
        for &t in tokens {
            if t.is_match() {
                let (len, distance) = (t.len(), t.distance());
                let sym = length_symbol(len);
                let bits = self.litlen_lens[257 + sym] as u32;
                let extra = (len as u32) - LENGTHS[sym].0 as u32;
                w.put(litlen_codes[257 + sym] as u32 | extra << bits, bits + LENGTHS[sym].1 as u32);
                let sym = distance_symbol(distance);
                let bits = self.dist_lens[sym] as u32;
                let extra = distance as u32 - DISTANCES[sym].0 as u32;
                w.put(dist_codes[sym] as u32 | extra << bits, bits + DISTANCES[sym].1 as u32);
            } else {
                let sym = t.0 as usize & 0xFF;
                w.put(litlen_codes[sym] as u32, self.litlen_lens[sym] as u32);
            }
        }
        w.put(litlen_codes[END_OF_BLOCK] as u32, self.litlen_lens[END_OF_BLOCK] as u32);
    }
}

/// Extra bits after a code length symbol.
fn repeat_bits(sym: u8) -> u8 {
    match sym {
        16 => 2,
        17 => 3,
        18 => 7,
        _ => 0,
    }
}

/// Run-length codes a list of code lengths. RFC 1951, 3.2.7.
fn run_lengths(lens: &[u8]) -> Vec<(u8, u8)> {
    let mut out = Vec::with_capacity(lens.len());
    for run in lens.chunk_by(|a, b| a == b) {
        let value = run[0];
        let mut left = run.len();
        if value == 0 {
            while left >= 11 {
                let n = left.min(138);
                out.push((18, (n - 11) as u8));
                left -= n;
            }
            if left >= 3 {
                out.push((17, (left - 3) as u8));
                left = 0;
            }
        } else {
            out.push((value, 0));
            left -= 1;
            while left >= 3 {
                // Do not leave a rest of one or two that a repeat cannot cover.
                let n = if left == 7 || left == 8 { left - 3 } else { left.min(6) };
                out.push((16, (n - 3) as u8));
                left -= n;
            }
        }
        out.extend(std::iter::repeat_n((value, 0), left));
    }
    out
}

/// Evens out counts so that neighbouring symbols get equal code lengths, which
/// the header stores as runs. Costs some body bits; the caller compares.
fn smoothed(freqs: &[u32]) -> Vec<u32> {
    let mut out = freqs.to_vec();
    let mut start = 0;
    let mut sum = 0u64;
    for i in 0..=freqs.len() {
        let len = i - start;
        let fits = i < freqs.len()
            && freqs[i] > 0
            && (len == 0 || {
                let mean = sum as f32 / len as f32;
                let f = freqs[i] as f32;
                f <= mean * 1.3 + 2.0 && f + 2.0 >= mean / 1.3
            });
        if !fits {
            if len >= 4 {
                out[start..i].fill(((sum + len as u64 / 2) / len as u64).max(1) as u32);
            }
            start = i;
            sum = 0;
        }
        if i < freqs.len() {
            if freqs[i] == 0 {
                start = i + 1;
            } else {
                sum += freqs[i] as u64;
            }
        }
    }
    out
}

/// The cheapest codes for a block. `thorough` also tries smoothed counts.
fn best_codes(hist: &Histogram, thorough: bool) -> (Codes, bool) {
    let mut best = Codes::dynamic(hist);
    if thorough {
        let mut other = Histogram::new();
        other.litlen.copy_from_slice(&smoothed(&hist.litlen));
        other.dist.copy_from_slice(&smoothed(&hist.dist));
        for h in [
            other.clone(),
            Histogram { litlen: other.litlen, dist: hist.dist },
            Histogram { litlen: hist.litlen, dist: other.dist },
        ] {
            let mut lens = Codes::dynamic(&h);
            lens.bits = lens.bits - lens.body_bits(&h) + lens.body_bits(hist);
            if lens.bits < best.bits {
                best = lens;
            }
        }
    }
    let fixed = Codes::fixed(hist);
    if fixed.bits <= best.bits {
        return (fixed, true);
    }
    (best, false)
}

/// Exact size in bits of a block with these counts, stored blocks aside.
pub(super) fn block_bits(hist: &Histogram) -> u64 {
    best_codes(hist, true).0.bits
}

/// Exact size in bits of a block with a code of its own.
pub(super) fn dynamic_bits(hist: &Histogram) -> u64 {
    Codes::dynamic(hist).bits
}

/// Writes a block of `tokens`, which stand for `input`, in its cheapest form.
pub(super) fn write_block(
    w: &mut BitWriter,
    tokens: &[Token],
    hist: &Histogram,
    input: &[u8],
    thorough: bool,
    last: bool,
) {
    let (codes, fixed) = best_codes(hist, thorough);
    let stored_blocks = input.len().div_ceil(0xFFFF) as u64;
    let stored_bits =
        3 + w.padding_after(3) as u64 + 32 + (stored_blocks - 1) * 40 + 8 * input.len() as u64;
    if stored_bits <= codes.bits {
        return write_stored(w, input, last);
    }
    w.put(last as u32 | if fixed { 1 } else { 2 } << 1, 3);
    if !fixed {
        codes.write_header(w);
    }
    codes.write_body(w, tokens);
}

fn write_fixed(w: &mut BitWriter, tokens: &[Token], last: bool) {
    w.put(last as u32 | 1 << 1, 3);
    Codes::fixed(&Histogram::of(tokens)).write_body(w, tokens);
}

fn write_stored(w: &mut BitWriter, input: &[u8], last: bool) {
    let mut chunks = input.chunks(0xFFFF).peekable();
    while let Some(chunk) = chunks.next() {
        w.put((last && chunks.peek().is_none()) as u32, 3);
        w.align();
        w.out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        w.out.extend_from_slice(&(!chunk.len() as u16).to_le_bytes());
        w.out.extend_from_slice(chunk);
    }
}

/// Collects tokens and starts a new block where the statistics change.
struct Blocks<'w, 'o, 'd> {
    w: &'w mut BitWriter<'o>,
    data: &'d [u8],
    tokens: Vec<Token>,
    /// Costs going by the last segment.
    costs: Costs,
    /// Counts of the finished segments of the current block.
    block: Histogram,
    block_cost: f32,
    /// First token of the segment being filled.
    segment_start: usize,
    /// First input byte of the current block.
    input_start: usize,
}

impl<'w, 'o, 'd> Blocks<'w, 'o, 'd> {
    const SEGMENT: usize = 8192;
    const MAX_TOKENS: usize = Self::SEGMENT * 32;

    fn new(w: &'w mut BitWriter<'o>, data: &'d [u8]) -> Self {
        Blocks {
            w,
            data,
            tokens: Vec::with_capacity(Self::MAX_TOKENS.min(data.len() + 1)),
            costs: Costs::guess(&data[..data.len().min(Self::SEGMENT)], 4),
            block: Histogram::new(),
            block_cost: 0.0,
            segment_start: 0,
            input_start: 0,
        }
    }

    #[inline(always)]
    fn push(&mut self, token: Token) {
        self.tokens.push(token);
        if self.tokens.len() - self.segment_start >= Self::SEGMENT {
            self.end_segment();
        }
    }

    #[cold]
    fn end_segment(&mut self) {
        let segment = Histogram::of(&self.tokens[self.segment_start..]);
        self.costs = Costs::smoothed(&segment);
        if self.segment_start == 0 {
            self.block_cost = segment.estimate();
            self.block = segment;
        } else {
            let mut merged = self.block.clone();
            merged.add(&segment);
            let (apart, together) = (segment.estimate(), merged.estimate());
            if self.tokens.len() > Self::MAX_TOKENS || self.block_cost + apart < together {
                self.write_until(self.segment_start, false);
                self.block = segment;
                self.block_cost = apart;
            } else {
                self.block = merged;
                self.block_cost = together;
            }
        }
        self.segment_start = self.tokens.len();
    }

    /// Writes the first `n` tokens as a block and drops them.
    fn write_until(&mut self, n: usize, last: bool) {
        let span: usize = self.tokens[..n].iter().map(|t| t.span()).sum();
        let input = &self.data[self.input_start..self.input_start + span];
        write_block(self.w, &self.tokens[..n], &self.block, input, false, last);
        self.input_start += span;
        self.tokens.drain(..n);
    }

    fn finish(mut self) {
        if self.tokens.len() > self.segment_start {
            self.end_segment();
        }
        self.write_until(self.tokens.len(), true);
    }
}

// ---------------------------------------------------------------------------
// Match finding

/// Number of equal bytes at `a` and `b` (`a < b`), at most `max`.
#[inline(always)]
pub(super) fn match_length(data: &[u8], a: usize, b: usize, from: usize, max: usize) -> usize {
    let (x, y) = (&data[a..a + max], &data[b..b + max]);
    let mut n = from;
    while let (Some(p), Some(q)) = (
        x.get(n..).and_then(|s| s.first_chunk::<8>()),
        y.get(n..).and_then(|s| s.first_chunk::<8>()),
    ) {
        let diff = u64::from_le_bytes(*p) ^ u64::from_le_bytes(*q);
        if diff != 0 {
            return n + (diff.trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    while n < max && x[n] == y[n] {
        n += 1;
    }
    n
}

/// Hash of the four bytes at `i`, which must exist.
#[inline(always)]
pub(super) fn hash4(data: &[u8], i: usize, bits: u32) -> usize {
    let v = u32::from_le_bytes(*data[i..].first_chunk().expect("in range"));
    (v.wrapping_mul(0x9E37_79B1) >> (32 - bits)) as usize
}

#[inline(always)]
pub(super) fn hash3(data: &[u8], i: usize, bits: u32) -> usize {
    let [a, b, c] = *data[i..].first_chunk().expect("in range");
    let v = u32::from_le_bytes([0, a, b, c]);
    (v.wrapping_mul(0x9E37_79B1) >> (32 - bits)) as usize
}

/// Positions are kept as wrapping u32. This is one that is out of the window
/// for a long time; a match is verified against the data anyway.
pub(super) const NOWHERE: u32 = 0u32.wrapping_sub(4 * WINDOW as u32);

/// Distance back from `pos` to a stored position, if within `max`.
#[inline(always)]
pub(super) fn distance_to(pos: usize, stored: u32, max: usize) -> Option<usize> {
    let d = (pos as u32).wrapping_sub(stored) as usize;
    (d != 0 && d <= max && d <= pos).then_some(d)
}

/// Greedy matching against the latest position with the same hash.
fn fast(data: &[u8], w: &mut BitWriter) {
    const BITS: u32 = 15;
    let mut blocks = Blocks::new(w, data);
    let mut table = vec![NOWHERE; 1 << BITS];
    let mut i = 0;
    while i + 4 <= data.len() {
        let slot = &mut table[hash4(data, i, BITS)];
        let candidate = std::mem::replace(slot, i as u32);
        if let Some(d) = distance_to(i, candidate, WINDOW) {
            let len = match_length(data, i - d, i, 0, MAX_MATCH.min(data.len() - i));
            let worth_it = len >= 16
                || len >= 4 && {
                    let literals = blocks.costs.literals(&data[i..i + len]);
                    blocks.costs.saving(literals, len, d) > 0
                };
            if worth_it {
                blocks.push(Token::matched(len, d));
                // Index a few of the skipped positions.
                for j in [i + 1, i + len / 2, i + len - 1] {
                    if j + 4 <= data.len() {
                        table[hash4(data, j, BITS)] = j as u32;
                    }
                }
                i += len;
                continue;
            }
        }
        blocks.push(Token::literal(data[i]));
        i += 1;
    }
    for &b in &data[i..] {
        blocks.push(Token::literal(b));
    }
    blocks.finish();
}

/// Hash chains of four-byte matches, plus the latest three-byte match.
struct Chains {
    head: Vec<u32>,
    prev: Vec<u32>,
    head3: Vec<u32>,
}

impl Chains {
    const BITS: u32 = 16;
    const BITS3: u32 = 13;

    fn new() -> Self {
        Chains {
            head: vec![NOWHERE; 1 << Self::BITS],
            prev: vec![NOWHERE; WINDOW],
            head3: vec![NOWHERE; 1 << Self::BITS3],
        }
    }

    /// Indexes position `i` and returns the chain it joins and the last 3-byte match.
    #[inline(always)]
    fn insert(&mut self, data: &[u8], i: usize) -> (u32, u32) {
        if i + 4 > data.len() {
            return (NOWHERE, NOWHERE);
        }
        let first = std::mem::replace(&mut self.head[hash4(data, i, Self::BITS)], i as u32);
        self.prev[i % WINDOW] = first;
        let short = std::mem::replace(&mut self.head3[hash3(data, i, Self::BITS3)], i as u32);
        (first, short)
    }

    /// Indexes `i` and finds the match there that saves most over literals,
    /// if that is more than `saving`.
    #[inline(always)]
    fn find(
        &mut self,
        data: &[u8],
        costs: &Costs,
        i: usize,
        saving: i32,
        depth: u32,
        nice: usize,
    ) -> Option<Match> {
        let (mut candidate, short) = self.insert(data, i);
        let max = MAX_MATCH.min(data.len() - i);
        if max < 4 {
            return None;
        }
        let mut best = Match { len: 0, distance: 0, saving };
        // Longest match so far and what its bytes cost as literals.
        let mut longest = 2;
        let mut literals = costs.literals(&data[i..i + 2]);
        if let Some(distance) = distance_to(i, short, WINDOW) {
            if data[i - distance..i - distance + 3] == data[i..i + 3] {
                longest = 3;
                literals += costs.literal[data[i + 2] as usize];
                let saving = costs.saving(literals, 3, distance);
                if saving > best.saving {
                    best = Match { len: 3, distance, saving };
                }
            }
        }
        let mut last = 0;
        for _ in 0..depth {
            let Some(distance) = distance_to(i, candidate, WINDOW) else { break };
            // Overwritten links lead to later positions.
            if distance <= last || longest >= max {
                break;
            }
            last = distance;
            if data[i - distance + longest] == data[i + longest] {
                let len = match_length(data, i - distance, i, 0, max);
                if len > longest {
                    literals += costs.literals(&data[i + longest..i + len]);
                    longest = len;
                    let saving = costs.saving(literals, len, distance);
                    if saving > best.saving {
                        best = Match { len, distance, saving };
                    }
                    if len >= nice {
                        break;
                    }
                }
            }
            candidate = self.prev[(i - distance) % WINDOW];
        }
        (best.len > 0).then_some(best)
    }
}

#[derive(Clone, Copy)]
struct Match {
    len: usize,
    distance: usize,
    /// Estimated gain over literals.
    saving: i32,
}

/// Lazy matching: a match is dropped when the next position has a better one.
fn lazy(data: &[u8], w: &mut BitWriter) {
    const DEPTH: u32 = 48;
    const NICE: usize = 130;
    let mut blocks = Blocks::new(w, data);
    let mut chains = Chains::new();
    let mut i = 0;
    while i < data.len() {
        let Some(mut found) = chains.find(data, &blocks.costs, i, 0, DEPTH, NICE) else {
            blocks.push(Token::literal(data[i]));
            i += 1;
            continue;
        };
        // `i + 1` is indexed by looking there, whether or not it wins.
        let mut indexed = i + 1;
        while found.len < NICE && i + 1 < data.len() {
            indexed = i + 2;
            let depth = if found.len >= 16 { DEPTH / 4 } else { DEPTH };
            let next = chains.find(data, &blocks.costs, i + 1, found.saving, depth, NICE);
            let Some(next) = next else { break };
            blocks.push(Token::literal(data[i]));
            i += 1;
            found = next;
            indexed = i + 1;
        }
        blocks.push(Token::matched(found.len, found.distance));
        for j in indexed..i + found.len {
            chains.insert(data, j);
        }
        i += found.len;
    }
    blocks.finish();
}

//! The DEFLATE decoder.
//!
//! Codes are looked up through tables indexed by the next bits of input. A
//! table entry already holds everything known about its symbol, and an entry
//! of the literal table can hold two literals at once, which filtered image
//! data rewards.

#[cfg(doc)]
use super::WINDOW;
use super::{InflateError, CODE_LENGTH_ORDER, DISTANCES, LENGTHS, MAX_MATCH};

/// What came out of a stream, including one that failed part-way.
pub(crate) struct Inflated {
    /// Valid bytes at the start of the output.
    pub written: usize,
    /// Input bytes used, rounded up to a whole byte.
    pub consumed: usize,
    pub error: Option<InflateError>,
}

/// Works on the output while it is being made and still in the processor's cache.
pub(crate) trait Consumer {
    /// The first `written` bytes of `out` are complete. The consumer may change
    /// them, except for the last [`WINDOW`], which later matches copy from.
    fn progress(&mut self, out: &mut [u8], written: usize);
}

impl Consumer for () {
    fn progress(&mut self, _: &mut [u8], _: usize) {}
}

/// Output between two calls of the consumer.
const STRIDE: usize = 64 << 10;

/// Bits of the first-level tables.
const LITLEN_BITS: u32 = 12;
const DIST_BITS: u32 = 9;

// Table entries. The low byte is the number of bits to consume. Then:
//   literals:  LITERAL set, value in bits 8..16; with PAIR set, a second in bits 16..24
//   lengths and distances:  extra bit count in bits 8..13, base in bits 13..28
//   sub-table: SUBTABLE set, index bits in bits 8..13, offset in bits 13..28
const LITERAL: u32 = 1 << 31;
const PAIR: u32 = 1 << 30;
const SUBTABLE: u32 = 1 << 29;
const SPECIAL: u32 = 1 << 28;
const END: u32 = SPECIAL | 1 << 8;
/// No code maps here.
const INVALID: u32 = SPECIAL;

#[derive(Clone, Copy)]
struct Bits<'a> {
    input: &'a [u8],
    pos: usize,
    buf: u64,
    count: u32,
}

impl Bits<'_> {
    /// Tops the buffer up to at least 56 bits, or to whatever input is left.
    #[inline(always)]
    fn refill(&mut self) {
        if let Some(Some(bytes)) = self.input.get(self.pos..).map(|s| s.first_chunk::<8>()) {
            // Bits above `count` may be set already; they are the same input bits.
            self.buf |= u64::from_le_bytes(*bytes) << self.count;
            self.pos += ((63 - self.count) >> 3) as usize;
            self.count |= 56;
        } else {
            self.refill_tail();
        }
    }

    #[cold]
    fn refill_tail(&mut self) {
        while self.count < 56 && self.pos < self.input.len() {
            self.buf |= (self.input[self.pos] as u64) << self.count;
            self.pos += 1;
            self.count += 8;
        }
    }

    #[inline(always)]
    fn consume(&mut self, n: u32) -> Result<(), InflateError> {
        if n > self.count {
            return Err(InflateError::Truncated);
        }
        self.buf >>= n;
        self.count -= n;
        Ok(())
    }

    /// Reads up to 16 bits.
    fn take(&mut self, n: u32) -> Result<u32, InflateError> {
        self.refill();
        let v = (self.buf & ((1 << n) - 1)) as u32;
        self.consume(n)?;
        Ok(v)
    }

    /// Input bytes used so far; a partly used byte counts.
    fn consumed(&self) -> usize {
        self.pos - (self.count / 8) as usize
    }
}

/// Fills `table` for the code with the given lengths. `entry` gives the entry
/// of a symbol without its bit count.
fn build_table(
    lens: &[u8],
    bits: u32,
    table: &mut Vec<u32>,
    allow_incomplete: bool,
    entry: impl Fn(usize) -> u32,
) -> Result<(), InflateError> {
    let mut counts = [0u16; 16];
    for &l in lens {
        counts[l as usize] += 1;
    }
    counts[0] = 0;
    let size = 1usize << bits;
    table.clear();
    table.resize(size, INVALID);

    let mut left = 1i32;
    let mut next = [0u16; 16];
    let mut code = 0u16;
    for len in 1..16 {
        left = left * 2 - counts[len] as i32;
        if left < 0 {
            return Err(InflateError::Corrupt("over-subscribed code"));
        }
        code = (code + counts[len - 1]) << 1;
        next[len] = code;
    }
    // A code with a single one-bit symbol, or none, is legal though incomplete.
    if left > 0 && !(allow_incomplete && counts[2..].iter().all(|&c| c == 0)) {
        return Err(InflateError::Corrupt("incomplete code"));
    }

    // Sub-tables are as deep as the longest code that shares their prefix.
    // Canonical codes grow with length, so walking lengths downwards means the
    // first code to reach a prefix is the longest.
    let mut long = [(0u16, 0u8, 0u16); 288];
    let mut long_count = 0;
    for (sym, &len) in lens.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let len = len as u32;
        let code = next[len as usize];
        next[len as usize] += 1;
        let rev = (code.reverse_bits() >> (16 - len)) as usize;
        if len <= bits {
            let e = entry(sym) | len;
            for slot in table[rev..].iter_mut().step_by(1 << len) {
                *slot = e;
            }
        } else {
            long[long_count] = (rev as u16, len as u8, sym as u16);
            long_count += 1;
        }
    }
    let long = &mut long[..long_count];
    long.sort_unstable_by_key(|&(_, len, _)| std::cmp::Reverse(len));
    for &(rev, len, sym) in long.iter() {
        let (rev, len) = (rev as usize, len as u32);
        let prefix = rev & (size - 1);
        if table[prefix] & SUBTABLE == 0 {
            let sub_bits = len - bits;
            table[prefix] = SUBTABLE | (table.len() as u32) << 13 | sub_bits << 8 | bits;
            table.resize(table.len() + (1 << sub_bits), INVALID);
        }
        let link = table[prefix];
        let sub_size = 1usize << (link >> 8 & 31);
        let start = (link >> 13 & 0x7FFF) as usize;
        let e = entry(sym as usize) | (len - bits);
        for slot in
            table[start..start + sub_size][rev >> bits..].iter_mut().step_by(1 << (len - bits))
        {
            *slot = e;
        }
    }
    Ok(())
}

fn litlen_entry(sym: usize) -> u32 {
    match sym {
        0..=255 => LITERAL | (sym as u32) << 8,
        256 => END,
        257..=285 => {
            let (base, extra) = LENGTHS[sym - 257];
            (base as u32) << 13 | (extra as u32) << 8
        }
        _ => INVALID,
    }
}

fn dist_entry(sym: usize) -> u32 {
    match DISTANCES.get(sym) {
        Some(&(base, extra)) => (base as u32) << 13 | (extra as u32) << 8,
        None => INVALID,
    }
}

/// Merges a literal with the literal after it where both codes fit the index.
fn pair_literals(table: &mut [u32]) {
    // Downwards, because entry `i` reads entry `i >> len`, which must not be paired yet.
    for i in (0..1usize << LITLEN_BITS).rev() {
        let first = table[i];
        if first & LITERAL == 0 {
            continue;
        }
        let len = first & 0xFF;
        let second = table[i >> len];
        let total = len + (second & 0xFF);
        if second & LITERAL != 0 && total <= LITLEN_BITS {
            table[i] = LITERAL | PAIR | (second & 0xFF00) << 8 | first & 0xFF00 | total;
        }
    }
}

struct Inflater<'a, 'o, C> {
    bits: Bits<'a>,
    out: &'o mut Vec<u8>,
    pos: usize,
    max: usize,
    litlen: Vec<u32>,
    dist: Vec<u32>,
    consumer: &'o mut C,
    /// Position from which the consumer wants to be called again.
    next_progress: usize,
}

/// Decompresses into `out`, which may be larger than needed and is grown up to
/// `max` bytes. When the output is full the rest of the stream is not read and
/// the error is `TooLarge`.
///
/// The consumer is called now and then, but not at the end.
pub(crate) fn inflate_to<C: Consumer>(
    input: &[u8],
    out: &mut Vec<u8>,
    max: usize,
    consumer: &mut C,
) -> Inflated {
    let mut s = Inflater {
        bits: Bits { input, pos: 0, buf: 0, count: 0 },
        out,
        pos: 0,
        max,
        litlen: Vec::new(),
        dist: Vec::new(),
        consumer,
        next_progress: STRIDE,
    };
    let error = s.run().err();
    Inflated { written: s.pos, consumed: s.bits.consumed(), error }
}

impl<C: Consumer> Inflater<'_, '_, C> {
    fn run(&mut self) -> Result<(), InflateError> {
        loop {
            let last = self.bits.take(1)? == 1;
            match self.bits.take(2)? {
                0 => self.stored()?,
                1 => {
                    let mut lens = [8u8; 288];
                    lens[144..256].fill(9);
                    lens[256..280].fill(7);
                    self.set_codes(&lens, &[5; 32])?;
                    self.compressed()?;
                }
                2 => {
                    self.read_codes()?;
                    self.compressed()?;
                }
                _ => return Err(InflateError::Corrupt("unknown block type")),
            }
            if last {
                return Ok(());
            }
        }
    }

    /// Makes room for `n` more bytes.
    #[cold]
    fn grow(&mut self, n: usize) -> Result<(), InflateError> {
        let need = self.pos.checked_add(n).ok_or(InflateError::TooLarge)?;
        if need > self.max {
            return Err(InflateError::TooLarge);
        }
        if need > self.out.len() {
            let len = need.max(self.out.len().saturating_mul(2)).max(4096).min(self.max);
            self.out.resize(len, 0);
        }
        Ok(())
    }

    fn stored(&mut self) -> Result<(), InflateError> {
        let partial = self.bits.count % 8;
        self.bits.consume(partial)?;
        let len = self.bits.take(16)?;
        let check = self.bits.take(16)?;
        if len != !check & 0xFFFF {
            return Err(InflateError::Corrupt("bad stored block length"));
        }
        // Hand the buffered whole bytes back and copy from the input directly.
        let start = self.bits.consumed();
        self.bits.buf = 0;
        self.bits.count = 0;
        self.bits.pos = start;
        let len = len as usize;
        let available = len.min(self.bits.input.len() - start);
        let fits = available.min(self.max - self.pos);
        self.grow(fits)?;
        self.out[self.pos..self.pos + fits].copy_from_slice(&self.bits.input[start..start + fits]);
        self.pos += fits;
        self.bits.pos += fits;
        if fits < available {
            Err(InflateError::TooLarge)
        } else if available < len {
            Err(InflateError::Truncated)
        } else {
            Ok(())
        }
    }

    fn set_codes(&mut self, litlen: &[u8], dist: &[u8]) -> Result<(), InflateError> {
        build_table(litlen, LITLEN_BITS, &mut self.litlen, true, litlen_entry)?;
        pair_literals(&mut self.litlen);
        build_table(dist, DIST_BITS, &mut self.dist, true, dist_entry)
    }

    /// Reads the code description of a dynamic block.
    fn read_codes(&mut self) -> Result<(), InflateError> {
        let litlen_count = self.bits.take(5)? as usize + 257;
        let dist_count = self.bits.take(5)? as usize + 1;
        let code_count = self.bits.take(4)? as usize + 4;
        if litlen_count > 286 || dist_count > 30 {
            return Err(InflateError::Corrupt("too many symbols"));
        }
        let mut code_lens = [0u8; 19];
        for &i in &CODE_LENGTH_ORDER[..code_count] {
            code_lens[i] = self.bits.take(3)? as u8;
        }
        let mut table = Vec::new();
        build_table(&code_lens, 7, &mut table, false, |sym| (sym as u32) << 13)?;

        let mut lens = [0u8; 286 + 30];
        let total = litlen_count + dist_count;
        let mut i = 0;
        while i < total {
            self.bits.refill();
            let e = table[(self.bits.buf & 127) as usize];
            self.bits.consume(e & 0xFF)?;
            let sym = e >> 13;
            let (value, repeat) = match sym {
                0..=15 => (sym as u8, 1),
                16 => {
                    if i == 0 {
                        return Err(InflateError::Corrupt("length repeat without a length"));
                    }
                    (lens[i - 1], 3 + self.bits.take(2)? as usize)
                }
                17 => (0, 3 + self.bits.take(3)? as usize),
                _ => (0, 11 + self.bits.take(7)? as usize),
            };
            let Some(run) = lens[..total].get_mut(i..i + repeat) else {
                return Err(InflateError::Corrupt("code lengths overrun"));
            };
            run.fill(value);
            i += repeat;
        }
        if lens[256] == 0 {
            return Err(InflateError::Corrupt("no end-of-block code"));
        }
        self.set_codes(&lens[..litlen_count], &lens[litlen_count..total])
    }

    /// Decodes the symbols of a block up to its end-of-block code.
    fn compressed(&mut self) -> Result<(), InflateError> {
        // Moved out so that the borrow checker sees fixed-size tables apart from `self`.
        let litlen = std::mem::take(&mut self.litlen);
        let dist = std::mem::take(&mut self.dist);
        let result = self.symbols(&litlen, &dist);
        self.litlen = litlen;
        self.dist = dist;
        result
    }

    fn symbols(&mut self, litlen: &[u32], dist: &[u32]) -> Result<(), InflateError> {
        const LIT_SIZE: usize = 1 << LITLEN_BITS;
        const DIST_SIZE: usize = 1 << DIST_BITS;
        let lit_first = litlen.first_chunk::<LIT_SIZE>().expect("table size");
        let dist_first = dist.first_chunk::<DIST_SIZE>().expect("table size");
        loop {
            // Most symbols go through the fast loop. One is then decoded with
            // care, which copes with both ends and always makes progress.
            self.symbols_fast(litlen, lit_first, dist, dist_first);
            if self.pos >= self.next_progress {
                self.consumer.progress(self.out, self.pos);
                self.next_progress = self.pos + STRIDE;
            }
            self.bits.refill();
            let mut e = lit_first[self.bits.buf as usize % LIT_SIZE];
            // Up to three table hits of literals fit the 56 bits along with
            // nothing else; a match needs 48 bits, so it refills first.
            if e & LITERAL != 0 {
                self.literals(e)?;
                e = lit_first[self.bits.buf as usize % LIT_SIZE];
                if e & LITERAL != 0 {
                    self.literals(e)?;
                    e = lit_first[self.bits.buf as usize % LIT_SIZE];
                    if e & LITERAL != 0 {
                        self.literals(e)?;
                        continue;
                    }
                }
                self.bits.refill();
            }
            if e & (SUBTABLE | SPECIAL) != 0 {
                if e & SUBTABLE != 0 {
                    self.bits.consume(LITLEN_BITS)?;
                    let index = self.bits.buf as usize & ((1 << (e >> 8 & 31)) - 1);
                    e = litlen[(e >> 13 & 0x7FFF) as usize + index];
                    if e & LITERAL != 0 {
                        self.literals(e)?;
                        continue;
                    }
                }
                if e & SPECIAL != 0 {
                    if e & !0xFF == END {
                        return self.bits.consume(e & 0xFF);
                    }
                    return Err(self.invalid("invalid length code"));
                }
            }
            self.bits.consume(e & 0xFF)?;
            let extra = e >> 8 & 31;
            let len = (e >> 13 & 0x7FFF) as usize + (self.bits.buf as usize & ((1 << extra) - 1));
            self.bits.consume(extra)?;

            let mut d = dist_first[self.bits.buf as usize % DIST_SIZE];
            if d & (SUBTABLE | SPECIAL) != 0 {
                if d & SUBTABLE != 0 {
                    self.bits.consume(DIST_BITS)?;
                    let index = self.bits.buf as usize & ((1 << (d >> 8 & 31)) - 1);
                    d = dist[(d >> 13 & 0x7FFF) as usize + index];
                }
                if d & SPECIAL != 0 {
                    return Err(self.invalid("invalid distance code"));
                }
            }
            self.bits.consume(d & 0xFF)?;
            let extra = d >> 8 & 31;
            let distance =
                (d >> 13 & 0x7FFF) as usize + (self.bits.buf as usize & ((1 << extra) - 1));
            self.bits.consume(extra)?;
            self.copy_match(distance, len)?;
        }
    }

    /// Decodes symbols while there is plenty of input and room, up to anything
    /// out of the ordinary. Works on local copies, which the compiler keeps in
    /// registers.
    fn symbols_fast(
        &mut self,
        litlen: &[u32],
        lit_first: &[u32; 1 << LITLEN_BITS],
        dist: &[u32],
        dist_first: &[u32; 1 << DIST_BITS],
    ) {
        let input = self.bits.input;
        let (mut buf, mut count, mut from) = (self.bits.buf, self.bits.count, self.bits.pos);
        let mut pos = self.pos;
        // Room for the literals and the match of one round.
        let end = self.out.len().saturating_sub(MAX_MATCH + SLACK + 8).min(self.next_progress);
        let out = &mut self.out[..];

        macro_rules! refill {
            () => {
                let Some(bytes) = input.get(from..).and_then(|s| s.first_chunk::<8>()) else {
                    break;
                };
                buf |= u64::from_le_bytes(*bytes) << count;
                from += ((63 - count) >> 3) as usize;
                count |= 56;
            };
        }
        macro_rules! consume {
            ($n:expr) => {
                let n = $n;
                buf >>= n;
                count -= n;
            };
        }
        macro_rules! literals {
            ($e:expr) => {
                consume!($e & 0xFF);
                out[pos..pos + 2].copy_from_slice(&(($e >> 8) as u16).to_le_bytes());
                pos += 1 + ($e >> 30 & 1) as usize;
            };
        }

        while pos < end {
            refill!();
            let mut e = lit_first[buf as usize % (1 << LITLEN_BITS)];
            // Four entries take 48 bits at most. A match can take that much
            // on its own, so it refills first.
            if e & LITERAL != 0 {
                literals!(e);
                e = lit_first[buf as usize % (1 << LITLEN_BITS)];
                if e & LITERAL != 0 {
                    literals!(e);
                    e = lit_first[buf as usize % (1 << LITLEN_BITS)];
                    if e & LITERAL != 0 {
                        literals!(e);
                        e = lit_first[buf as usize % (1 << LITLEN_BITS)];
                        if e & LITERAL != 0 {
                            literals!(e);
                            continue;
                        }
                    }
                }
                refill!();
            }
            // Nothing of the match is consumed until all of it is known to be good.
            let saved = (buf, count);
            if e & (SUBTABLE | SPECIAL) != 0 {
                if e & SPECIAL != 0 {
                    break;
                }
                consume!(LITLEN_BITS);
                let index = buf as usize & ((1 << (e >> 8 & 31)) - 1);
                e = litlen[(e >> 13 & 0x7FFF) as usize + index];
                if e & LITERAL != 0 {
                    literals!(e);
                    continue;
                }
                if e & SPECIAL != 0 {
                    (buf, count) = saved;
                    break;
                }
            }
            consume!(e & 0xFF);
            let extra = e >> 8 & 31;
            let len = (e >> 13 & 0x7FFF) as usize + (buf as usize & ((1 << extra) - 1));
            consume!(extra);

            let mut d = dist_first[buf as usize % (1 << DIST_BITS)];
            if d & (SUBTABLE | SPECIAL) != 0 {
                if d & SUBTABLE != 0 {
                    consume!(DIST_BITS);
                    let index = buf as usize & ((1 << (d >> 8 & 31)) - 1);
                    d = dist[(d >> 13 & 0x7FFF) as usize + index];
                }
                if d & SPECIAL != 0 {
                    (buf, count) = saved;
                    break;
                }
            }
            consume!(d & 0xFF);
            let extra = d >> 8 & 31;
            let distance = (d >> 13 & 0x7FFF) as usize + (buf as usize & ((1 << extra) - 1));
            consume!(extra);
            if distance > pos {
                (buf, count) = saved;
                break;
            }
            copy_within_slack(out, pos, distance, len);
            pos += len;
        }
        self.bits = Bits { input, pos: from, buf, count };
        self.pos = pos;
    }

    /// An unassigned code is an error, unless the zero bits past the end of the
    /// input made it up.
    #[cold]
    fn invalid(&self, what: &'static str) -> InflateError {
        if self.bits.count < 15 && self.bits.pos == self.bits.input.len() {
            InflateError::Truncated
        } else {
            InflateError::Corrupt(what)
        }
    }

    /// Writes the one or two literals of a table entry.
    #[inline(always)]
    fn literals(&mut self, e: u32) -> Result<(), InflateError> {
        self.bits.consume(e & 0xFF)?;
        let count = 1 + (e >> 30 & 1) as usize;
        if let Some(slot) = self.out.get_mut(self.pos..self.pos + 2) {
            slot.copy_from_slice(&((e >> 8) as u16).to_le_bytes());
            self.pos += count;
            return Ok(());
        }
        self.literals_tail(e, count)
    }

    #[cold]
    fn literals_tail(&mut self, e: u32, count: usize) -> Result<(), InflateError> {
        for i in 0..count {
            self.grow(1)?;
            self.out[self.pos] = (e >> (8 + 8 * i)) as u8;
            self.pos += 1;
        }
        Ok(())
    }

    fn copy_match(&mut self, distance: usize, len: usize) -> Result<(), InflateError> {
        if distance > self.pos {
            return Err(InflateError::Corrupt("distance too far back"));
        }
        if self.pos + len + SLACK > self.out.len() {
            return self.copy_match_tail(distance, len);
        }
        copy_within_slack(self.out, self.pos, distance, len);
        self.pos += len;
        Ok(())
    }

    /// The same near the end of the output buffer.
    #[cold]
    fn copy_match_tail(&mut self, distance: usize, len: usize) -> Result<(), InflateError> {
        let fits = len.min(self.max - self.pos);
        self.grow(fits)?;
        for i in self.pos..self.pos + fits {
            self.out[i] = self.out[i - distance];
        }
        self.pos += fits;
        if fits < len {
            return Err(InflateError::TooLarge);
        }
        Ok(())
    }
}

/// Copies may write this far past the end of a match.
const SLACK: usize = 16;

/// Copies a match to `pos` from `distance` before it.
#[inline(always)]
fn copy_within_slack(out: &mut [u8], pos: usize, distance: usize, len: usize) {
    let end = pos + len;
    let out = &mut out[..end + SLACK];
    if distance >= 16 {
        let mut to = pos;
        while to < end {
            let block: [u8; 16] = *out[to - distance..].first_chunk().expect("in range");
            out[to..to + 16].copy_from_slice(&block);
            to += 16;
        }
    } else {
        // The match repeats its own output. Spread one period over 16 bytes
        // and advance by a whole number of periods.
        let block: [u8; 16] = *out[pos - distance..].first_chunk().expect("in range");
        let mut pattern = u128::from_le_bytes(block);
        let mut period = 8 * distance as u32;
        pattern &= (1 << period) - 1;
        while period < 128 {
            pattern |= pattern << period;
            period *= 2;
        }
        let pattern = pattern.to_le_bytes();
        let step = 16 - 16 % distance;
        let mut to = pos;
        while to < end {
            out[to..to + 16].copy_from_slice(&pattern);
            to += step;
        }
    }
}

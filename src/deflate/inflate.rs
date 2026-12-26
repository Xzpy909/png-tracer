//! The DEFLATE decoder.
//!
//! Codes are looked up through tables indexed by the next bits of input. A
//! table entry already holds everything known about its symbol, and an entry
//! of the literal table can hold two literals at once, which filtered image
//! data rewards.

use super::{InflateError, CODE_LENGTH_ORDER, DISTANCES, LENGTHS, MAX_MATCH};

/// Where decompressed data goes. The inflater writes into a buffer and asks
/// for room when that is full.
pub(crate) trait Output {
    /// Makes room for at least [`ROOM`] bytes from `pos` on, by growing the
    /// buffer or by dropping data from its start and lowering `pos`. The last
    /// [`WINDOW`](super::WINDOW) bytes before `pos` must stay, as later matches
    /// copy from them.
    ///
    /// Also called once at the end, when room is no longer needed.
    fn make_room(&mut self, buf: &mut Vec<u8>, pos: &mut usize) -> Result<(), InflateError>;
}

/// Free space the inflater needs to go on: what one round of its loop writes,
/// and what copies may write past their end.
pub(crate) const ROOM: usize = MAX_MATCH + SLACK + 8;

/// Copies may write this far past the end of a match.
const SLACK: usize = 32;

/// Collects all output, up to a limit.
struct Collect {
    max: usize,
}

impl Output for Collect {
    fn make_room(&mut self, buf: &mut Vec<u8>, pos: &mut usize) -> Result<(), InflateError> {
        if *pos > self.max {
            return Err(InflateError::TooLarge);
        }
        if buf.len() - *pos < ROOM {
            let len = (buf.len() * 2).clamp(4096, self.max.max(4096));
            buf.resize(len.max(*pos).saturating_add(ROOM), 0);
        }
        Ok(())
    }
}

/// Decompresses into memory, up to `max` bytes.
pub(crate) fn inflate_all(bits: &mut Bits, max: usize) -> Result<Vec<u8>, InflateError> {
    let mut out = Vec::new();
    let len = inflate_to(bits, &mut out, &mut Collect { max })?;
    out.truncate(len);
    Ok(out)
}

/// Bits of the first-level tables.
const LITLEN_BITS: u32 = 12;
const DIST_BITS: u32 = 9;
const CODE_LENGTH_BITS: u32 = 7;

// Table entries. The low byte is the number of bits to consume. Then:
//   literals:  LITERAL set, value in bits 8..16; with PAIR set, a second in bits 16..24
//   lengths and distances:  the low byte counts the extra bits too, bits 8..12
//     are the length of the code alone, and the base is in bits 16..31
//   sub-table: SUBTABLE set, index bits in bits 8..12, offset in bits 16..31
const LITERAL: u32 = 1 << 31;
const PAIR: u32 = 1 << 30;
const SUBTABLE: u32 = 1 << 13;
const SPECIAL: u32 = 1 << 14;
const END: u32 = SPECIAL | 1 << 15;
/// No code maps here.
const INVALID: u32 = SPECIAL;

/// Input as a stream of bits. The input may be in several pieces.
pub(crate) struct Bits<'a> {
    input: &'a [u8],
    pos: usize,
    /// The pieces after `input`.
    later: &'a [&'a [u8]],
    /// Size of the pieces before `input`.
    before: usize,
    /// The next `count` bits. Bits above those may be set already, to what
    /// they will be when they count.
    buf: u64,
    count: u32,
}

impl<'a> Bits<'a> {
    /// Reads `first` and then the pieces in `later`.
    pub fn new(later: &'a [&'a [u8]], first: &'a [u8]) -> Self {
        Bits { input: first, pos: 0, later, before: 0, buf: 0, count: 0 }
    }

    /// Tops the buffer up to at least 56 bits, or to whatever input is left.
    fn refill(&mut self) {
        if let Some(Some(bytes)) = self.input.get(self.pos..).map(|s| s.first_chunk::<8>()) {
            self.buf |= u64::from_le_bytes(*bytes) << self.count;
            self.pos += ((63 - self.count) >> 3) as usize;
            self.count |= 56;
            return;
        }
        while self.count < 56 {
            if let Some(&byte) = self.input.get(self.pos) {
                self.buf |= (byte as u64) << self.count;
                self.pos += 1;
                self.count += 8;
            } else if !self.next_piece() {
                return;
            }
        }
    }

    /// Goes on to the next piece of input, if there is one.
    fn next_piece(&mut self) -> bool {
        let Some((next, later)) = self.later.split_first() else { return false };
        self.before += self.input.len();
        (self.input, self.later, self.pos) = (next, later, 0);
        true
    }

    fn consume(&mut self, n: u32) -> Result<(), InflateError> {
        if n > self.count {
            return Err(InflateError::Truncated);
        }
        self.buf >>= n;
        self.count -= n;
        Ok(())
    }

    /// Reads up to 32 bits.
    pub fn take(&mut self, n: u32) -> Result<u32, InflateError> {
        self.refill();
        let v = (self.buf & ((1 << n) - 1)) as u32;
        self.consume(n)?;
        Ok(v)
    }

    /// Skips to the next byte boundary.
    pub fn align(&mut self) {
        let partial = self.count % 8;
        self.buf >>= partial;
        self.count -= partial;
    }

    /// Input bytes used so far; a partly used byte counts.
    pub fn consumed(&self) -> usize {
        self.before + self.pos - (self.count / 8) as usize
    }

    /// Reads and checks the header of a zlib stream.
    pub fn zlib_header(&mut self) -> Result<(), InflateError> {
        let cmf = self.take(8)?;
        let flags = self.take(8)?;
        if cmf & 0x0F != 8 || cmf >> 4 > 7 {
            return Err(InflateError::Corrupt("unknown compression method"));
        }
        if !(cmf * 256 + flags).is_multiple_of(31) {
            return Err(InflateError::Corrupt("bad zlib header check"));
        }
        if flags & 0x20 != 0 {
            return Err(InflateError::Corrupt("preset dictionary"));
        }
        Ok(())
    }

    /// Reads the Adler-32 at the end of a zlib stream and compares it with the actual one.
    pub fn check_adler(&mut self, actual: u32) -> Result<(), InflateError> {
        self.align();
        if self.take(32)?.swap_bytes() != actual {
            return Err(InflateError::Checksum);
        }
        Ok(())
    }

    /// Whether the buffer holds all the input that is left.
    fn at_end(&self) -> bool {
        self.pos == self.input.len() && self.later.iter().all(|piece| piece.is_empty())
    }
}

/// Fills `table` for the code with the given lengths. `entry` gives the entry
/// of a symbol from the symbol and its code's length in this table. With
/// `pairs`, an entry holds two literals where both fit.
fn build_table(
    lens: &[u8],
    bits: u32,
    table: &mut Vec<u32>,
    allow_incomplete: bool,
    pairs: bool,
    entry: impl Fn(usize, u32) -> u32,
) -> Result<(), InflateError> {
    let mut counts = [0usize; 16];
    for &l in lens {
        counts[l as usize] += 1;
    }
    counts[0] = 0;
    let mut left = 1i32;
    for &count in &counts[1..] {
        left = left * 2 - count as i32;
        if left < 0 {
            return Err(InflateError::Corrupt("over-subscribed code"));
        }
    }
    // A code with a single one-bit symbol, or none, is legal though incomplete.
    if left > 0 && !(allow_incomplete && counts[2..].iter().all(|&c| c == 0)) {
        return Err(InflateError::Corrupt("incomplete code"));
    }

    // Symbols by length of their code. Those of one length are at
    // `starts[len]..starts[len + 1]`, and the literals among them come first.
    let mut starts = [0usize; 17];
    for len in 1..16 {
        starts[len + 1] = starts[len] + counts[len];
    }
    let mut next = starts;
    let mut literals = [0usize; 16];
    let mut sorted = [(0u16, 0u16); 288];
    for (sym, &len) in lens.iter().enumerate() {
        if len != 0 {
            sorted[next[len as usize]].1 = sym as u16;
            next[len as usize] += 1;
            literals[len as usize] += (sym < 256) as usize;
        }
    }
    // The codes themselves, first bit lowest as in the input.
    let mut code = 0u16;
    for len in 1..16 {
        for (rev, _) in &mut sorted[starts[len]..starts[len + 1]] {
            *rev = code.reverse_bits() >> (16 - len);
            code += 1;
        }
        code <<= 1;
    }

    // The table for codes of up to `len` bits is that for shorter codes, twice,
    // with the codes of `len` bits put in.
    let size = 1usize << bits;
    table.clear();
    table.resize(size, INVALID);
    let mut filled = 1;
    for len in 1..=bits as usize {
        table.copy_within(..filled, filled);
        filled *= 2;
        let part = &mut table[..filled];
        for &(rev, sym) in &sorted[starts[len]..starts[len + 1]] {
            part[rev as usize] = entry(sym as usize, len as u32) + len as u32;
        }
        if !pairs {
            continue;
        }
        for first_len in 1..len {
            let second_len = len - first_len;
            let seconds = &sorted[starts[second_len]..][..literals[second_len]];
            if seconds.is_empty() {
                continue;
            }
            for &(rev, sym) in &sorted[starts[first_len]..][..literals[first_len]] {
                let first = LITERAL | PAIR | (sym as u32) << 8 | len as u32;
                for &(rev2, sym2) in seconds {
                    part[rev as usize | (rev2 as usize) << first_len] = first | (sym2 as u32) << 16;
                }
            }
        }
    }

    // Sub-tables are as deep as the longest code that shares their prefix, so
    // the longest codes go first.
    for len in (bits as usize + 1..16).rev() {
        for &(rev, sym) in &sorted[starts[len]..starts[len + 1]] {
            let prefix = rev as usize & (size - 1);
            let rest = len as u32 - bits;
            if table[prefix] & SUBTABLE == 0 {
                table[prefix] = SUBTABLE | (table.len() as u32) << 16 | rest << 8 | bits;
                table.resize(table.len() + (1 << rest), INVALID);
            }
            let link = table[prefix];
            let start = (link >> 16) as usize;
            let sub_table = &mut table[start..start + (1 << (link >> 8 & 15))];
            let e = entry(sym as usize, rest) + rest;
            for slot in sub_table[rev as usize >> bits..].iter_mut().step_by(1 << rest) {
                *slot = e;
            }
        }
    }
    Ok(())
}

fn litlen_entry(sym: usize, len: u32) -> u32 {
    match sym {
        0..=255 => LITERAL | (sym as u32) << 8,
        256 => END,
        257..=285 => {
            let (base, extra) = LENGTHS[sym - 257];
            (base as u32) << 16 | len << 8 | extra as u32
        }
        _ => INVALID,
    }
}

fn dist_entry(sym: usize, len: u32) -> u32 {
    match DISTANCES.get(sym) {
        Some(&(base, extra)) => (base as u32) << 16 | len << 8 | extra as u32,
        None => INVALID,
    }
}

struct Inflater<'a, 'b> {
    bits: &'b mut Bits<'a>,
    buf: &'b mut Vec<u8>,
    pos: usize,
    litlen: Vec<u32>,
    dist: Vec<u32>,
}

/// Decompresses a stream into `buf`. Returns where in `buf` the output ends.
pub(crate) fn inflate_to(
    bits: &mut Bits,
    buf: &mut Vec<u8>,
    output: &mut impl Output,
) -> Result<usize, InflateError> {
    let mut s = Inflater { bits, buf, pos: 0, litlen: Vec::new(), dist: Vec::new() };
    let result = s.run(output);
    // What came before an error may be of use.
    let mut pos = s.pos;
    output.make_room(buf, &mut pos)?;
    result.map(|()| pos)
}

impl Inflater<'_, '_> {
    fn run(&mut self, output: &mut impl Output) -> Result<(), InflateError> {
        loop {
            let last = self.bits.take(1)? == 1;
            match self.bits.take(2)? {
                0 => self.stored(output)?,
                1 => {
                    let mut lens = [8u8; 288];
                    lens[144..256].fill(9);
                    lens[256..280].fill(7);
                    self.set_codes(&lens, &[5; 32])?;
                    self.compressed(output)?;
                }
                2 => {
                    self.read_codes()?;
                    self.compressed(output)?;
                }
                _ => return Err(InflateError::Corrupt("unknown block type")),
            }
            if last {
                return Ok(());
            }
        }
    }

    fn stored(&mut self, output: &mut impl Output) -> Result<(), InflateError> {
        self.bits.align();
        let mut len = self.bits.take(16)? as usize;
        let check = self.bits.take(16)? as usize;
        if len != !check & 0xFFFF {
            return Err(InflateError::Corrupt("bad stored block length"));
        }
        while len > 0 {
            output.make_room(self.buf, &mut self.pos)?;
            let room = &mut self.buf[self.pos..];
            // Whole bytes that are in the bit buffer come first.
            let n = if self.bits.count > 0 {
                room[0] = self.bits.buf as u8;
                self.bits.consume(8)?;
                1
            } else {
                self.bits.buf = 0;
                let input = &self.bits.input[self.bits.pos..];
                let n = len.min(room.len()).min(input.len());
                room[..n].copy_from_slice(&input[..n]);
                self.bits.pos += n;
                if n == 0 && !self.bits.next_piece() {
                    return Err(InflateError::Truncated);
                }
                n
            };
            self.pos += n;
            len -= n;
        }
        Ok(())
    }

    fn set_codes(&mut self, litlen: &[u8], dist: &[u8]) -> Result<(), InflateError> {
        build_table(litlen, LITLEN_BITS, &mut self.litlen, true, true, litlen_entry)?;
        build_table(dist, DIST_BITS, &mut self.dist, true, false, dist_entry)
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
        let table = &mut self.dist;
        build_table(&code_lens, CODE_LENGTH_BITS, table, false, false, |sym, _| {
            (sym as u32) << 16
        })?;

        let mut lens = [0u8; 286 + 30];
        let total = litlen_count + dist_count;
        let mut i = 0;
        while i < total {
            self.bits.refill();
            let e = table[(self.bits.buf & ((1 << CODE_LENGTH_BITS) - 1)) as usize];
            self.bits.consume(e & 0xFF)?;
            let sym = e >> 16;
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
    fn compressed(&mut self, output: &mut impl Output) -> Result<(), InflateError> {
        loop {
            // Most symbols go through the fast loop. One is then decoded with
            // care, which copes with the end of the input and of the block and
            // always makes progress.
            self.symbols_fast();
            if self.buf.len() - self.pos < ROOM {
                output.make_room(self.buf, &mut self.pos)?;
            } else if self.symbol()? {
                return Ok(());
            }
        }
    }

    /// Finds the entry for the next bits and consumes those.
    fn lookup(&mut self, distance: bool, what: &'static str) -> Result<u32, InflateError> {
        let (table, bits) =
            if distance { (&self.dist, DIST_BITS) } else { (&self.litlen, LITLEN_BITS) };
        let mut e = table[self.bits.buf as usize & ((1 << bits) - 1)];
        if e & LITERAL == 0 && e & SUBTABLE != 0 {
            self.bits.consume(bits)?;
            e = table[(e >> 16) as usize + (self.bits.buf as usize & ((1 << (e >> 8 & 15)) - 1))];
        }
        if e & LITERAL == 0 && e & !0xFF == INVALID {
            // Unless the zero bits past the end of the input made it up.
            let truncated = self.bits.count < 15 && self.bits.at_end();
            return Err(if truncated {
                InflateError::Truncated
            } else {
                InflateError::Corrupt(what)
            });
        }
        Ok(e)
    }

    /// Decodes one table entry, or a whole match. Returns whether the block ended.
    fn symbol(&mut self) -> Result<bool, InflateError> {
        self.bits.refill();
        let e = self.lookup(false, "invalid length code")?;
        if e & LITERAL != 0 {
            self.bits.consume(e & 0xFF)?;
            self.buf[self.pos..self.pos + 2].copy_from_slice(&((e >> 8) as u16).to_le_bytes());
            self.pos += 1 + (e >> 30 & 1) as usize;
            return Ok(false);
        }
        if e & SPECIAL != 0 {
            self.bits.consume(e & 0xFF)?;
            return Ok(true);
        }
        let len = value(e, self.bits.buf);
        self.bits.consume(e & 0xFF)?;
        let d = self.lookup(true, "invalid distance code")?;
        let distance = value(d, self.bits.buf);
        self.bits.consume(d & 0xFF)?;
        if distance > self.pos {
            return Err(InflateError::Corrupt("distance too far back"));
        }
        copy_match(self.buf, self.pos, distance, len);
        self.pos += len;
        Ok(false)
    }

    /// Decodes symbols while there is plenty of input and room, up to anything
    /// out of the ordinary.
    fn symbols_fast(&mut self) {
        #[cfg(target_arch = "x86_64")]
        if crate::x86::with_bmi2(self, |s| s.symbols_fast_inner()) {
            return;
        }
        self.symbols_fast_inner();
    }

    #[inline(always)]
    fn symbols_fast_inner(&mut self) {
        const LIT_SIZE: usize = 1 << LITLEN_BITS;
        const DIST_SIZE: usize = 1 << DIST_BITS;
        let (litlen, dist) = (&self.litlen[..], &self.dist[..]);
        let lit_first = litlen.first_chunk::<LIT_SIZE>().expect("table size");
        let dist_first = dist.first_chunk::<DIST_SIZE>().expect("table size");
        // Local copies, which the compiler keeps in registers.
        let input = self.bits.input;
        let (mut buf, mut count, mut from) = (self.bits.buf, self.bits.count, self.bits.pos);
        let mut pos = self.pos;
        let out = &mut self.buf[..];
        let end = (out.len() + 1).saturating_sub(ROOM);

        macro_rules! refill {
            ($bytes:expr) => {
                buf |= u64::from_le_bytes(*$bytes) << count;
                from += ((63 - count) >> 3) as usize;
                count |= 56;
            };
            () => {
                let Some(bytes) = input.get(from..).and_then(|s| s.first_chunk::<8>()) else {
                    break;
                };
                refill!(bytes);
            };
        }
        macro_rules! consume {
            ($e:expr) => {
                buf >>= $e & 63;
                count -= $e & 0xFF;
            };
        }
        macro_rules! literals {
            ($e:expr) => {
                consume!($e);
                out[pos..pos + 2].copy_from_slice(&(($e >> 8) as u16).to_le_bytes());
                pos += 1 + ($e >> 30 & 1) as usize;
            };
        }

        // At the top of the loop `e` is always the entry for the next bits, of
        // which there are at least 56. A lookup needs only a few. So it can begin
        // before the refill, and after a match before the bytes are copied.
        let Some(bytes) = input.get(from..).and_then(|s| s.first_chunk::<8>()) else { return };
        if pos >= end {
            return;
        }
        refill!(bytes);
        let mut e = lit_first[buf as usize % LIT_SIZE];
        loop {
            // Three entries take 36 bits at most, which leaves enough for a
            // lookup. A match can take 48 bits, so it refills first.
            if e & LITERAL != 0 {
                literals!(e);
                e = lit_first[buf as usize % LIT_SIZE];
                if e & LITERAL != 0 {
                    literals!(e);
                    e = lit_first[buf as usize % LIT_SIZE];
                    if e & LITERAL != 0 {
                        literals!(e);
                        e = lit_first[buf as usize % LIT_SIZE];
                        refill!();
                        if pos >= end {
                            break;
                        }
                        continue;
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
                e = litlen[(e >> 16) as usize + (buf as usize & ((1 << (e >> 8 & 15)) - 1))];
                if e & LITERAL != 0 {
                    literals!(e);
                    e = lit_first[buf as usize % LIT_SIZE];
                    refill!();
                    if pos >= end {
                        break;
                    }
                    continue;
                }
                if e & SPECIAL != 0 {
                    (buf, count) = saved;
                    break;
                }
            }
            let len = value(e, buf);
            consume!(e);
            let mut d = dist_first[buf as usize % DIST_SIZE];
            if d & (SUBTABLE | SPECIAL) != 0 {
                if d & SUBTABLE != 0 {
                    consume!(DIST_BITS);
                    d = dist[(d >> 16) as usize + (buf as usize & ((1 << (d >> 8 & 15)) - 1))];
                }
                if d & SPECIAL != 0 {
                    (buf, count) = saved;
                    break;
                }
            }
            let distance = value(d, buf);
            consume!(d);
            if distance > pos {
                (buf, count) = saved;
                break;
            }
            let start = pos;
            pos += len;
            // Of 56 bits at least 8 are left, which is too few.
            let more = input.get(from..).and_then(|s| s.first_chunk::<8>());
            if let Some(bytes) = more {
                refill!(bytes);
                e = lit_first[buf as usize % LIT_SIZE];
            }
            copy_match(out, start, distance, len);
            if more.is_none() || pos >= end {
                break;
            }
        }
        (self.bits.buf, self.bits.count, self.bits.pos) = (buf, count, from);
        self.pos = pos;
    }
}

/// The length or distance that an entry and its extra bits stand for. `buf`
/// starts with the code.
#[inline(always)]
fn value(e: u32, buf: u64) -> usize {
    let bits = buf & ((1u64 << (e & 63)) - 1);
    (e >> 16) as usize + (bits >> (e >> 8 & 15)) as usize
}

/// Copies a match to `pos` from `distance` before it.
#[inline(always)]
fn copy_match(out: &mut [u8], pos: usize, distance: usize, len: usize) {
    let end = pos + len;
    let out = &mut out[..end + SLACK];
    if distance >= 16 {
        let mut to = pos;
        loop {
            let block: [u8; 16] = *out[to - distance..].first_chunk().expect("in range");
            out[to..to + 16].copy_from_slice(&block);
            to += 16;
            if to >= end {
                return;
            }
        }
    } else {
        // The match repeats its own output. Spread its period over 8 bytes
        // and advance by a whole number of periods.
        const REPEAT: [u64; 9] = {
            let mut repeat = [1; 9];
            let mut distance = 1;
            while distance < 8 {
                let mut at = distance;
                while at < 8 {
                    repeat[distance] |= 1 << (8 * at);
                    at += distance;
                }
                distance += 1;
            }
            repeat
        };
        let mut to = pos;
        if distance >= 8 {
            while to < end {
                let block: [u8; 8] = *out[to - distance..].first_chunk().expect("in range");
                out[to..to + 8].copy_from_slice(&block);
                to += 8;
            }
            return;
        }
        let block: [u8; 8] = *out[pos - distance..].first_chunk().expect("in range");
        let period = u64::from_le_bytes(block) & ((1 << (8 * distance)) - 1);
        let pattern = period.wrapping_mul(REPEAT[distance]).to_le_bytes();
        let step = 8 - 8 % distance;
        while to < end {
            out[to..to + 8].copy_from_slice(&pattern);
            to += step;
        }
    }
}

//! Near-optimal parsing.
//!
//! All useful matches are found once. The cheapest way through them is then
//! computed for a guess of what each symbol costs, the guess is replaced by the
//! costs that result, and so on, separately for every block.

use super::compress::{
    block_bits, distance_symbol, distance_to, dynamic_bits, hash3, hash4, match_length,
    write_block, Histogram, Token, NOWHERE,
};
use super::costs::Costs;
use super::huffman::BitWriter;
use super::{MAX_MATCH, MIN_MATCH, WINDOW};
use crate::parallel::parallel;

/// Input bytes parsed at a time.
const REGION: usize = 1 << 20;
/// Smallest unit for choosing block boundaries, in tokens.
const SEGMENT: usize = 1024;
/// Positions to look at for matches.
const DEPTH: usize = 128;
const ESTIMATE_DEPTH: usize = 16;
const MAX_ROUNDS_PER_BLOCK: usize = 8;

pub(super) fn compress(data: &[u8], threads: usize, w: &mut BitWriter) {
    if data.is_empty() {
        let hist = Histogram::of(&[]);
        return write_block(w, &[], &hist, data, false, true);
    }
    let regions: Vec<usize> = (0..data.len()).step_by(REGION).collect();
    // In batches, so that finished regions do not pile up in memory.
    for batch in regions.chunks(threads.max(1)) {
        let results = parallel(threads, batch.len(), |i| {
            compress_region(data, batch[i], data.len().min(batch[i] + REGION))
        });
        let mut pos = batch[0];
        for block in results.iter().flatten() {
            let next = pos + block.span;
            let last = next == data.len();
            write_block(w, &block.tokens, &block.hist, &data[pos..next], true, last);
            pos = next;
        }
    }
}

fn compress_region(data: &[u8], start: usize, end: usize) -> Vec<Block> {
    let mut matches = Matches::default();
    matches.collect(&mut Tree::new(DEPTH), data, start, end);
    let mut parser = Parser::default();
    // Costs settle in different places depending on where they start.
    let mut tokens = Vec::new();
    let mut fewest = u64::MAX;
    for guess in [Costs::guess(&data[start..end], 1), Costs::guess(&data[start..end], 16)] {
        let mut candidate = Vec::new();
        parser.costs = guess;
        for _ in 0..3 {
            candidate.clear();
            parser.parse(data, &matches, start, end, &mut candidate);
            parser.costs = Costs::of(&Histogram::of(&candidate));
        }
        let bits = dynamic_bits(&Histogram::of(&candidate));
        if bits < fewest {
            fewest = bits;
            tokens = candidate;
        }
    }
    let mut blocks = split(&tokens);
    // Blocks shape the parse and the parse shapes the blocks.
    let mut total = u64::MAX;
    let mut result = Vec::new();
    for _ in 0..3 {
        let (candidate, bits) = parser.refine(data, &matches, start, &tokens, &blocks);
        if bits >= total {
            break;
        }
        total = bits;
        tokens.clear();
        for block in &candidate {
            tokens.extend_from_slice(&block.tokens);
        }
        blocks = split(&tokens);
        result = candidate;
    }
    result
}

/// Roughly the size that [`compress`] would reach, in a fraction of the time.
/// Of large data only samples are looked at.
pub(crate) fn estimate(data: &[u8]) -> usize {
    /// Pieces that stand in for blocks, and how many of them to look at.
    const PIECE: usize = 1 << 17;
    const PIECES: usize = 16;
    let count = data.len().div_ceil(PIECE).max(1);
    let step = count.div_ceil(PIECES);
    let mut matches = Matches::default();
    let mut parser = Parser::default();
    let mut tokens = Vec::new();
    let (mut bits, mut seen) = (0, 0);
    // Starts off the beginning, which often is a plain margin.
    for i in (step / 2..count).step_by(step) {
        let (start, end) = (i * PIECE, data.len().min((i + 1) * PIECE));
        matches.collect(&mut Tree::new(ESTIMATE_DEPTH), data, start, end);
        parser.costs = Costs::guess(&data[start..end], 1);
        for _ in 0..3 {
            tokens.clear();
            parser.parse(data, &matches, start, end, &mut tokens);
            parser.costs = Costs::of(&Histogram::of(&tokens));
        }
        bits += dynamic_bits(&Histogram::of(&tokens)) as u128;
        seen += end - start;
    }
    (bits / 8 * data.len() as u128 / seen.max(1) as u128) as usize
}

/// A block to be written.
struct Block {
    tokens: Vec<Token>,
    hist: Histogram,
    span: usize,
}

// ---------------------------------------------------------------------------
// Parsing

#[derive(Default)]
struct Parser {
    costs: Costs,
    /// Cost from each position to the end of the range being parsed.
    cost: Vec<u32>,
    choice: Vec<Token>,
}

impl Parser {
    /// Appends the cheapest tokens for `start..end` under the current costs.
    fn parse(
        &mut self,
        data: &[u8],
        matches: &Matches,
        start: usize,
        end: usize,
        tokens: &mut Vec<Token>,
    ) {
        let n = end - start;
        self.cost.clear();
        self.cost.resize(n + 1, 0);
        self.choice.clear();
        self.choice.resize(n, Token::literal(0));
        for i in (0..n).rev() {
            let byte = data[start + i];
            let mut best = self.costs.literal[byte as usize] + self.cost[i + 1];
            let mut choice = Token::literal(byte);
            let found = matches.at(start + i);
            let mut len = MIN_MATCH;
            // In long runs every length is on offer everywhere; the longest will do.
            if found.last().is_some_and(|m| m.0 as usize == MAX_MATCH) {
                len = MAX_MATCH.min(n - i).max(MIN_MATCH);
            }
            for &(max_len, distance) in found {
                let distance = distance as usize;
                let max_len = (max_len as usize).min(n - i);
                let base = self.costs.distance[distance_symbol(distance)];
                while len <= max_len {
                    let cost = base + self.costs.length[len] + self.cost[i + len];
                    if cost < best {
                        best = cost;
                        choice = Token::matched(len, distance);
                    }
                    len += 1;
                }
            }
            self.cost[i] = best;
            self.choice[i] = choice;
        }
        let mut i = 0;
        while i < n {
            let t = self.choice[i];
            tokens.push(t);
            i += t.span();
        }
    }

    /// Re-parses every block with costs of its own until that stops helping.
    fn refine(
        &mut self,
        data: &[u8],
        matches: &Matches,
        start: usize,
        tokens: &[Token],
        lengths: &[usize],
    ) -> (Vec<Block>, u64) {
        let mut blocks = Vec::with_capacity(lengths.len());
        let mut total = 0;
        let mut pos = start;
        let mut rest = tokens;
        for &count in lengths {
            let (these, others) = rest.split_at(count);
            rest = others;
            let span = these.iter().map(|t| t.span()).sum();
            let hist = Histogram::of(these);
            let mut bits = block_bits(&hist);
            let mut best = Block { tokens: these.to_vec(), hist, span };
            for _ in 0..MAX_ROUNDS_PER_BLOCK {
                self.costs = Costs::of(&best.hist);
                let mut tokens = Vec::with_capacity(best.tokens.len());
                self.parse(data, matches, pos, pos + span, &mut tokens);
                let hist = Histogram::of(&tokens);
                let new_bits = block_bits(&hist);
                if new_bits >= bits {
                    break;
                }
                let gain = bits - new_bits;
                bits = new_bits;
                best = Block { tokens, hist, span };
                if gain < bits / 4096 {
                    break;
                }
            }
            total += bits;
            pos += span;
            blocks.push(best);
        }
        (blocks, total)
    }
}

/// Chooses block boundaries: starts from many small blocks and keeps joining
/// the two neighbours that gain most. Returns token counts.
fn split(tokens: &[Token]) -> Vec<usize> {
    struct Part {
        count: usize,
        hist: Histogram,
        cost: u64,
        /// Bits saved by joining with the next part.
        gain: i64,
    }
    fn gain(a: &Part, b: &Part) -> i64 {
        let mut joined = a.hist.clone();
        joined.add(&b.hist);
        (a.cost + b.cost) as i64 - dynamic_bits(&joined) as i64
    }
    let mut parts: Vec<Part> = tokens
        .chunks(SEGMENT)
        .map(|t| {
            let hist = Histogram::of(t);
            let cost = dynamic_bits(&hist);
            Part { count: t.len(), hist, cost, gain: i64::MIN }
        })
        .collect();
    for i in 1..parts.len() {
        parts[i - 1].gain = gain(&parts[i - 1], &parts[i]);
    }
    loop {
        let best = (0..parts.len().saturating_sub(1)).max_by_key(|&i| parts[i].gain);
        let Some(i) = best.filter(|&i| parts[i].gain > 0) else { break };
        let next = parts.remove(i + 1);
        let part = &mut parts[i];
        part.count += next.count;
        part.hist.add(&next.hist);
        part.cost = dynamic_bits(&part.hist);
        part.gain = i64::MIN;
        if i + 1 < parts.len() {
            parts[i].gain = gain(&parts[i], &parts[i + 1]);
        }
        if i > 0 {
            parts[i - 1].gain = gain(&parts[i - 1], &parts[i]);
        }
    }
    parts.iter().map(|p| p.count).collect()
}

// ---------------------------------------------------------------------------
// Match finding

/// Matches of a region: for each position, pairs of growing length and distance,
/// where each distance is the nearest that reaches its length.
#[derive(Default)]
struct Matches {
    start: usize,
    /// End of each position's pairs, after a leading zero.
    ends: Vec<u32>,
    pairs: Vec<(u16, u16)>,
}

impl Matches {
    /// Finds all matches of `start..end` with an empty `finder`.
    fn collect(&mut self, finder: &mut Tree, data: &[u8], start: usize, end: usize) {
        // Matches may reach back before the start.
        for pos in start.saturating_sub(WINDOW)..start {
            self.pairs.clear();
            finder.find(data, pos, &mut self.pairs);
        }
        self.start = start;
        self.ends.clear();
        self.pairs.clear();
        self.ends.push(0);
        for pos in start..end {
            finder.find(data, pos, &mut self.pairs);
            self.ends.push(self.pairs.len() as u32);
        }
    }

    #[inline(always)]
    fn at(&self, pos: usize) -> &[(u16, u16)] {
        let i = pos - self.start;
        &self.pairs[self.ends[i] as usize..self.ends[i + 1] as usize]
    }
}

/// Binary search trees of the window's positions, ordered by the bytes that
/// follow, with the newest position at the root. One tree per four-byte hash.
struct Tree {
    /// Most positions to look at.
    depth: usize,
    roots: Vec<u32>,
    /// Smaller and larger child of each window position.
    children: Vec<u32>,
    /// Latest position per three-byte hash.
    short: Vec<u32>,
}

impl Tree {
    const BITS: u32 = 16;
    const BITS3: u32 = 14;
    /// One less than the window, so that a position never finds its own slot.
    const REACH: usize = WINDOW - 1;

    fn new(depth: usize) -> Self {
        Tree {
            depth,
            roots: vec![NOWHERE; 1 << Self::BITS],
            children: vec![NOWHERE; 2 * WINDOW],
            short: vec![NOWHERE; 1 << Self::BITS3],
        }
    }

    /// Adds `pos` and appends its matches to `pairs`.
    fn find(&mut self, data: &[u8], pos: usize, pairs: &mut Vec<(u16, u16)>) {
        let max = MAX_MATCH.min(data.len() - pos);
        if max < 4 {
            return;
        }
        let mut best = MIN_MATCH - 1;
        let stored = &mut self.short[hash3(data, pos, Self::BITS3)];
        if let Some(d) = distance_to(pos, std::mem::replace(stored, pos as u32), Self::REACH) {
            if data[pos - d..pos - d + 3] == data[pos..pos + 3] {
                best = match_length(data, pos - d, pos, 3, max);
                pairs.push((best as u16, d as u16));
            }
        }

        let root = &mut self.roots[hash4(data, pos, Self::BITS)];
        let mut candidate = std::mem::replace(root, pos as u32);
        // Where the next smaller and the next larger position get linked in,
        // and how much of the current string the ones found so far share.
        let mut smaller = 2 * (pos % WINDOW);
        let mut larger = smaller + 1;
        let (mut smaller_len, mut larger_len) = (0, 0);
        let mut reach = 0;
        for _ in 0..self.depth {
            let Some(d) = distance_to(pos, candidate, Self::REACH) else { break };
            // Distances grow on the way down, unless a stale slot was reused.
            if d <= reach {
                break;
            }
            reach = d;
            let from = pos - d;
            let slot = 2 * (from % WINDOW);
            let len = match_length(data, from, pos, smaller_len.min(larger_len), max);
            if len > best {
                best = len;
                pairs.push((len as u16, d as u16));
            }
            if len == max {
                // Equal as far as anyone will look: take its place.
                self.children[smaller] = self.children[slot];
                self.children[larger] = self.children[slot + 1];
                return;
            }
            if data[from + len] < data[pos + len] {
                self.children[smaller] = candidate;
                smaller = slot + 1;
                smaller_len = len;
                candidate = self.children[smaller];
            } else {
                self.children[larger] = candidate;
                larger = slot;
                larger_len = len;
                candidate = self.children[larger];
            }
        }
        self.children[smaller] = NOWHERE;
        self.children[larger] = NOWHERE;
    }
}

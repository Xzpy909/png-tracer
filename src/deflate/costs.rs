//! Estimated sizes of tokens, which decide between literals and matches.

use super::compress::{distance_symbol, length_symbol, Histogram};
use super::{DISTANCES, LENGTHS, MAX_MATCH, MIN_MATCH};

/// Symbol costs in 1/64 bit, extra bits included.
pub(super) struct Costs {
    pub literal: [u32; 256],
    /// By match length.
    pub length: [u32; MAX_MATCH + 1],
    /// By distance symbol.
    pub distance: [u32; 30],
}

impl Default for Costs {
    fn default() -> Self {
        Costs { literal: [0; 256], length: [0; MAX_MATCH + 1], distance: [0; 30] }
    }
}

const BIT: f32 = 64.0;

impl Costs {
    /// Costs under the best code for these counts.
    pub fn of(hist: &Histogram) -> Self {
        let mut costs = Self::default();
        let litlen = symbol_costs(&hist.litlen);
        let dist = symbol_costs(&hist.dist);
        costs.literal.copy_from_slice(&litlen[..256]);
        for (len, cost) in costs.length.iter_mut().enumerate().skip(MIN_MATCH) {
            let sym = length_symbol(len);
            *cost = litlen[257 + sym] + LENGTHS[sym].1 as u32 * BIT as u32;
        }
        for (sym, cost) in costs.distance.iter_mut().enumerate() {
            *cost = dist[sym] + DISTANCES[sym].1 as u32 * BIT as u32;
        }
        costs
    }

    /// The same, but leaning towards the unknown, so that what has not been
    /// used yet does not look too expensive to ever be.
    pub fn smoothed(hist: &Histogram) -> Self {
        let mut hist = hist.clone();
        let litlen: u32 = hist.litlen.iter().sum();
        let dist: u32 = hist.dist.iter().sum();
        for f in &mut hist.litlen[257..] {
            *f += litlen / 1024 + 1;
        }
        for f in &mut hist.dist {
            *f += dist / 64 + 1;
        }
        Self::of(&hist)
    }

    /// A start: literals by their frequency in the data, and one match for every
    /// `rarity` of them.
    pub fn guess(data: &[u8], rarity: u32) -> Self {
        let mut hist = Histogram::new();
        for &b in data {
            hist.litlen[b as usize] += 1;
        }
        // Short matches prevail. Starting with too many is better than with too
        // few: a match that looks expensive is never tried.
        let matches = data.len() as u32 / rarity;
        hist.litlen[256] = 1;
        for (sym, f) in hist.litlen[257..].iter_mut().enumerate() {
            *f = (matches >> (1 + sym / 2).min(12)).max(1);
        }
        hist.dist.fill((matches / 30).max(1));
        Self::of(&hist)
    }

    /// What a match costs less than `literals`.
    #[inline(always)]
    pub fn saving(&self, literals: u32, len: usize, distance: usize) -> i32 {
        let cost = self.length[len] + self.distance[distance_symbol(distance)];
        literals as i32 - cost as i32
    }

    /// Cost of literals for these bytes.
    #[inline(always)]
    pub fn literals(&self, bytes: &[u8]) -> u32 {
        bytes.iter().map(|&b| self.literal[b as usize]).sum()
    }
}

/// -log2(p) for every symbol; one that does not occur is priced as a rare one.
fn symbol_costs(freqs: &[u32]) -> Vec<u32> {
    let total: u32 = freqs.iter().sum();
    let log_total = (total.max(1) as f32).log2();
    freqs
        .iter()
        .map(|&f| {
            let bits = if f == 0 { log_total + 1.0 } else { log_total - (f as f32).log2() };
            (bits.clamp(1.0, 15.0) * BIT) as u32
        })
        .collect()
}

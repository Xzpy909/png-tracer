//! Building length-limited Huffman codes and writing them.

/// The least significant bit first bit stream of DEFLATE.
pub(super) struct BitWriter<'a> {
    pub out: &'a mut Vec<u8>,
    buf: u64,
    count: u32,
}

impl<'a> BitWriter<'a> {
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        BitWriter { out, buf: 0, count: 0 }
    }

    /// Writes up to 32 bits.
    #[inline(always)]
    pub fn put(&mut self, bits: u32, n: u32) {
        self.buf |= (bits as u64) << self.count;
        self.count += n;
        if self.count >= 32 {
            self.out.extend_from_slice(&(self.buf as u32).to_le_bytes());
            self.buf >>= 32;
            self.count -= 32;
        }
    }

    /// Fills up to a byte boundary with zeros and writes everything out.
    pub fn align(&mut self) {
        while self.count > 0 {
            self.out.push(self.buf as u8);
            self.buf >>= 8;
            self.count = self.count.saturating_sub(8);
        }
        self.buf = 0;
    }

    /// Bits needed to reach a byte boundary after `n` more bits.
    pub fn padding_after(&self, n: u32) -> u32 {
        (self.count + n).wrapping_neg() % 8
    }
}

/// Computes optimal code lengths of at most `limit` bits. Unused symbols get 0.
pub(super) fn code_lengths(freqs: &[u32], limit: u8, lens: &mut [u8]) {
    lens.fill(0);
    let mut leaves: Vec<(u64, u16)> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &f)| f > 0)
        .map(|(sym, &f)| (f as u64, sym as u16))
        .collect();
    if leaves.len() <= 1 {
        for &(_, sym) in &leaves {
            lens[sym as usize] = 1;
        }
        return;
    }
    leaves.sort_unstable();
    if !huffman(&leaves, limit, lens) {
        package_merge(&leaves, limit, lens);
    }
}

/// Plain Huffman with two queues. False if a code came out longer than `limit`.
fn huffman(leaves: &[(u64, u16)], limit: u8, lens: &mut [u8]) -> bool {
    let n = leaves.len();
    // Inner nodes are created in order of weight, so they form the second queue.
    let mut weight = vec![0u64; n - 1];
    let mut parent = vec![0u16; 2 * n - 1];
    let (mut leaf, mut inner) = (0, 0);
    for made in 0..n - 1 {
        for _ in 0..2 {
            let use_leaf = leaf < n && (inner >= made || leaves[leaf].0 <= weight[inner]);
            let node = if use_leaf {
                weight[made] += leaves[leaf].0;
                leaf += 1;
                leaf - 1
            } else {
                weight[made] += weight[inner];
                inner += 1;
                n + inner - 1
            };
            parent[node] = made as u16;
        }
    }
    let mut depth = vec![0u8; n - 1];
    for i in (0..n - 2).rev() {
        depth[i] = depth[parent[n + i] as usize].saturating_add(1);
    }
    for (i, &(_, sym)) in leaves.iter().enumerate() {
        let len = depth[parent[i] as usize].saturating_add(1);
        if len > limit {
            return false;
        }
        lens[sym as usize] = len;
    }
    true
}

/// The package-merge algorithm: optimal under a length limit.
fn package_merge(leaves: &[(u64, u16)], limit: u8, lens: &mut [u8]) {
    // Each level merges the leaves with pairs from the level below. Only
    // whether an item is a leaf needs remembering.
    let mut is_leaf: Vec<Vec<bool>> = Vec::with_capacity(limit as usize);
    let mut previous: Vec<u64> = Vec::new();
    for _ in 0..limit {
        let mut weights = Vec::with_capacity(leaves.len() * 2);
        let mut kinds = Vec::with_capacity(leaves.len() * 2);
        let mut pairs = previous.chunks_exact(2).map(|p| p[0] + p[1]).peekable();
        let mut singles = leaves.iter().map(|l| l.0).peekable();
        loop {
            let leaf = match (singles.peek(), pairs.peek()) {
                (Some(s), Some(p)) => s <= p,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            weights.extend(if leaf { singles.next() } else { pairs.next() });
            kinds.push(leaf);
        }
        is_leaf.push(kinds);
        previous = weights;
    }
    for &(_, sym) in leaves {
        lens[sym as usize] = 0;
    }
    // Take the cheapest 2n-2 items of the top level; every package taken takes
    // two items of the level below.
    let mut take = 2 * leaves.len() - 2;
    for kinds in is_leaf.iter().rev() {
        let taken_leaves = kinds[..take].iter().filter(|&&l| l).count();
        for &(_, sym) in &leaves[..taken_leaves] {
            lens[sym as usize] += 1;
        }
        take = 2 * (take - taken_leaves);
    }
}

/// Assigns canonical codes, already bit-reversed for writing.
pub(super) fn codes(lens: &[u8], out: &mut [u16]) {
    let mut counts = [0u16; 16];
    for &l in lens {
        counts[l as usize] += 1;
    }
    counts[0] = 0;
    let mut next = [0u16; 16];
    for len in 1..16 {
        next[len] = (next[len - 1] + counts[len - 1]) << 1;
    }
    for (&len, code) in lens.iter().zip(out) {
        if len > 0 {
            *code = next[len as usize].reverse_bits() >> (16 - len);
            next[len as usize] += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kraft(lens: &[u8]) -> f64 {
        lens.iter().filter(|&&l| l > 0).map(|&l| 0.5f64.powi(l as i32)).sum()
    }

    #[test]
    fn respects_the_limit() {
        // Fibonacci weights give the deepest possible Huffman tree.
        let mut freqs = vec![1u32, 1];
        while freqs.len() < 30 {
            freqs.push(freqs[freqs.len() - 1] + freqs[freqs.len() - 2]);
        }
        for limit in [5, 7, 15, 32] {
            let mut lens = vec![0; freqs.len()];
            code_lengths(&freqs, limit, &mut lens);
            assert!(lens.iter().all(|&l| l > 0 && l <= limit));
            assert_eq!(kraft(&lens), 1.0);
        }
    }

    #[test]
    fn package_merge_equals_huffman_without_a_limit() {
        let freqs: Vec<u32> = (0..200u32).map(|i| 1 + i * i % 977).collect();
        let leaves = {
            let mut l: Vec<_> =
                freqs.iter().enumerate().map(|(s, &f)| (f as u64, s as u16)).collect();
            l.sort_unstable();
            l
        };
        let cost = |lens: &[u8]| -> u64 {
            lens.iter().zip(&freqs).map(|(&l, &f)| l as u64 * f as u64).sum()
        };
        let (mut a, mut b) = (vec![0; 200], vec![0; 200]);
        assert!(huffman(&leaves, 15, &mut a));
        package_merge(&leaves, 15, &mut b);
        assert_eq!(cost(&a), cost(&b));
    }

    #[test]
    fn single_symbol() {
        let mut lens = [9; 4];
        code_lengths(&[0, 0, 5, 0], 15, &mut lens);
        assert_eq!(lens, [0, 0, 1, 0]);
    }
}

use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::{
    bit_io::BitWriter,
    fse::fse_encoder::{self, FSEEncoder},
};

pub(crate) struct HuffmanEncoder<'output, 'table, V: AsMut<Vec<u8>>> {
    table: &'table HuffmanTable,
    writer: &'output mut BitWriter<V>,
}

impl<V: AsMut<Vec<u8>>> HuffmanEncoder<'_, '_, V> {
    pub fn new<'o, 't>(
        table: &'t HuffmanTable,
        writer: &'o mut BitWriter<V>,
    ) -> HuffmanEncoder<'o, 't, V> {
        HuffmanEncoder { table, writer }
    }

    /// Encodes the data using the provided table
    /// Writes
    /// * Table description
    /// * Encoded data
    /// * Padding bits to fill up last byte
    pub fn encode(&mut self, data: &[u8], with_table: bool) {
        if with_table {
            self.write_table();
        }
        Self::encode_stream(self.table, self.writer, data);
    }

    /// Encodes the data using the provided table in 4 concatenated streams
    /// Writes
    /// * Table description
    /// * Jumptable
    /// * Encoded data in 4 streams, each padded to fill the last byte
    pub fn encode4x(&mut self, data: &[u8], with_table: bool) {
        assert!(data.len() >= 4);

        // Split data in 4 equally sized parts (the last one might be a bit smaller than the rest)
        let split_size = data.len().div_ceil(4);
        let src1 = &data[..split_size];
        let src2 = &data[split_size..split_size * 2];
        let src3 = &data[split_size * 2..split_size * 3];
        let src4 = &data[split_size * 3..];

        // Write table description
        if with_table {
            self.write_table();
        }

        // Reserve space for the jump table, will be changed later
        let size_idx = self.writer.index();
        self.writer.write_bits(0u16, 16);
        self.writer.write_bits(0u16, 16);
        self.writer.write_bits(0u16, 16);

        // Write the 4 streams, noting the sizes of the encoded streams
        let index_before = self.writer.index();
        Self::encode_stream(self.table, self.writer, src1);
        let size1 = (self.writer.index() - index_before) / 8;

        let index_before = self.writer.index();
        Self::encode_stream(self.table, self.writer, src2);
        let size2 = (self.writer.index() - index_before) / 8;

        let index_before = self.writer.index();
        Self::encode_stream(self.table, self.writer, src3);
        let size3 = (self.writer.index() - index_before) / 8;

        Self::encode_stream(self.table, self.writer, src4);

        // Sanity check, if this doesn't hold we produce a broken stream
        assert!(size1 <= u16::MAX as usize);
        assert!(size2 <= u16::MAX as usize);
        assert!(size3 <= u16::MAX as usize);

        // Update the jumptable with the real sizes
        self.writer.change_bits(size_idx, size1 as u16, 16);
        self.writer.change_bits(size_idx + 16, size2 as u16, 16);
        self.writer.change_bits(size_idx + 32, size3 as u16, 16);
    }

    /// Encode one stream and pad it to fill the last byte
    fn encode_stream<VV: AsMut<Vec<u8>>>(
        table: &HuffmanTable,
        writer: &mut BitWriter<VV>,
        data: &[u8],
    ) {
        // A full size table avoids bounds checks when looking up the codes
        let mut codes = [(0u32, 0u8); 256];
        codes[..table.codes.len()].copy_from_slice(&table.codes);
        debug_assert!(codes.iter().all(|&(_, num_bits)| num_bits <= 16));

        // Codes are at most 16 bits long, so 4 of them can be written at once.
        // The stream is written backwards, so the decoder reads the first symbol first.
        let mut chunks = data.rchunks_exact(4);
        for chunk in &mut chunks {
            let mut bits = 0u64;
            let mut num_bits = 0;
            for &symbol in chunk.iter().rev() {
                let (code, code_bits) = codes[symbol as usize];
                debug_assert!(code_bits > 0);
                bits |= (code as u64) << num_bits;
                num_bits += code_bits as usize;
            }
            writer.write_bits(bits, num_bits);
        }
        for &symbol in chunks.remainder().iter().rev() {
            let (code, num_bits) = codes[symbol as usize];
            debug_assert!(num_bits > 0);
            writer.write_bits(code, num_bits as usize);
        }

        let bits_to_fill = writer.misaligned();
        if bits_to_fill == 0 {
            writer.write_bits(1u32, 8);
        } else {
            writer.write_bits(1u32, bits_to_fill);
        }
    }

    pub(super) fn weights(&self) -> Vec<u8> {
        let max = self.table.codes.iter().map(|(_, nb)| nb).max().unwrap();
        let weights = self
            .table
            .codes
            .iter()
            .copied()
            .map(|(_, nb)| if nb == 0 { 0 } else { max - nb + 1 })
            .collect::<Vec<u8>>();

        weights
    }

    fn write_table(&mut self) {
        // TODO strategy for determining this?
        let weights = self.weights();
        let weights = &weights[..weights.len() - 1]; // dont encode last weight
        if weights.len() > 16 {
            let size_idx = self.writer.index();
            self.writer.write_bits(0u8, 8);
            let idx_before = self.writer.index();
            let mut encoder = FSEEncoder::new(
                fse_encoder::build_table_from_data(weights.iter().copied(), 6, true),
                self.writer,
            );
            encoder.encode_interleaved(weights);
            let encoded_len = (self.writer.index() - idx_before) / 8;
            assert!(encoded_len < 128);
            self.writer.change_bits(size_idx, encoded_len as u8, 8);
        } else {
            self.writer.write_bits(weights.len() as u8 + 127, 8);
            let pairs = weights.chunks_exact(2);
            let remainder = pairs.remainder();
            for pair in pairs.into_iter() {
                let weight1 = pair[0];
                let weight2 = pair[1];
                assert!(weight1 < 16);
                assert!(weight2 < 16);
                self.writer.write_bits(weight2, 4);
                self.writer.write_bits(weight1, 4);
            }
            if !remainder.is_empty() {
                let weight = remainder[0];
                assert!(weight < 16);
                self.writer.write_bits(weight << 4, 8);
            }
        }
    }
}

pub struct HuffmanTable {
    /// Index is the symbol, values are the bitstring in the lower bits of the u32 and the amount of bits in the u8
    codes: Vec<(u32, u8)>,
}

impl HuffmanTable {
    pub fn build_from_data(data: &[u8]) -> Self {
        let counts = count_symbols(data);
        let max = counts.iter().rposition(|&count| count > 0).unwrap_or(0);
        Self::build_from_counts(&counts[..=max])
    }

    /// Builds a table from how often each symbol occurs (indexed by symbol).
    /// At least two symbols need to occur.
    pub fn build_from_counts(counts: &[usize]) -> Self {
        assert!(counts.len() <= 256);
        let lengths = code_lengths(counts, MAX_CODE_LEN);
        let max_len = lengths.iter().copied().max().unwrap();
        // A code of length `len` corresponds to weight `max_len + 1 - len`, unused symbols have weight 0
        let weights: Vec<usize> = lengths
            .iter()
            .map(|&len| if len == 0 { 0 } else { max_len + 1 - len })
            .collect();
        Self::build_from_weights(&weights)
    }

    pub fn build_from_weights(weights: &[usize]) -> Self {
        let mut sorted = Vec::with_capacity(weights.len());
        struct SortEntry {
            symbol: u8,
            weight: usize,
        }

        // TODO this doesn't need to be a temporary Vec, it could be done in a [_; 264]
        // only non-zero weights are interesting here
        for (symbol, weight) in weights.iter().copied().enumerate() {
            if weight > 0 {
                sorted.push(SortEntry {
                    symbol: symbol as u8,
                    weight,
                });
            }
        }
        // We process symbols ordered by weight and then ordered by symbol
        sorted.sort_by(|left, right| match left.weight.cmp(&right.weight) {
            Ordering::Equal => left.symbol.cmp(&right.symbol),
            other => other,
        });

        // Prepare huffman table with placeholders
        let mut table = HuffmanTable {
            codes: Vec::with_capacity(weights.len()),
        };
        for _ in 0..weights.len() {
            table.codes.push((0, 0));
        }

        // Determine the number of bits needed for codes with the lowest weight
        let weight_sum = sorted.iter().map(|e| 1 << (e.weight - 1)).sum::<usize>();
        if !weight_sum.is_power_of_two() {
            panic!("This is an internal error");
        }
        let max_num_bits = highest_bit_set(weight_sum) - 1; // this is a log_2 of a clean power of two

        // Starting at the symbols with the lowest weight we update the placeholders in the table
        let mut current_code = 0;
        let mut current_weight = 0;
        let mut current_num_bits = 0;
        for entry in sorted.iter() {
            // If the entry isn't the same weight as the last one we need to change a few things
            if current_weight != entry.weight {
                // The code shifts by the difference of the weights to allow for enough unique values
                current_code >>= entry.weight - current_weight;
                // Encoding a symbol of this weight will take less bits than the previous weight
                current_num_bits = max_num_bits - entry.weight + 1;
                // Run the next update when the weight changes again
                current_weight = entry.weight;
            }
            table.codes[entry.symbol as usize] = (current_code as u32, current_num_bits as u8);
            current_code += 1;
        }

        table
    }

    pub fn can_encode(&self, other: &Self) -> Option<usize> {
        if other.codes.len() > self.codes.len() {
            return None;
        }
        let mut sum = 0;
        for ((_, other_num_bits), (_, self_num_bits)) in other.codes.iter().zip(self.codes.iter()) {
            if *other_num_bits != 0 && *self_num_bits == 0 {
                return None;
            }
            sum += other_num_bits.abs_diff(*self_num_bits) as usize;
        }
        Some(sum)
    }
}

/// Assert that the provided value is greater than zero, and returns index of the first set bit
fn highest_bit_set(x: usize) -> usize {
    assert!(x > 0);
    usize::BITS as usize - x.leading_zeros() as usize
}

#[test]
fn huffman() {
    let table = HuffmanTable::build_from_weights(&[2, 2, 2, 1, 1]);
    assert_eq!(table.codes[0], (1, 2));
    assert_eq!(table.codes[1], (2, 2));
    assert_eq!(table.codes[2], (3, 2));
    assert_eq!(table.codes[3], (0, 3));
    assert_eq!(table.codes[4], (1, 3));

    let table = HuffmanTable::build_from_weights(&[4, 3, 2, 0, 1, 1]);
    assert_eq!(table.codes[0], (1, 1));
    assert_eq!(table.codes[1], (1, 2));
    assert_eq!(table.codes[2], (1, 3));
    assert_eq!(table.codes[3], (0, 0));
    assert_eq!(table.codes[4], (0, 4));
    assert_eq!(table.codes[5], (1, 4));
}

/// Counts how often each byte occurs in `data`.
///
/// Four separate tables avoid that incrementing the same counter twice in a row has to wait for
/// the first increment, which is common in data with few distinct bytes.
fn count_symbols(data: &[u8]) -> [usize; 256] {
    let mut counts = [[0u32; 256]; 4];
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        counts[0][chunk[0] as usize] += 1;
        counts[1][chunk[1] as usize] += 1;
        counts[2][chunk[2] as usize] += 1;
        counts[3][chunk[3] as usize] += 1;
    }
    for &x in chunks.remainder() {
        counts[0][x as usize] += 1;
    }
    let mut total = [0usize; 256];
    for (symbol, total) in total.iter_mut().enumerate() {
        *total = counts.iter().map(|c| c[symbol] as usize).sum();
    }
    total
}

/// The longest code the format allows
const MAX_CODE_LEN: usize = 11;

/// Computes the lengths of the codes of a Huffman code for the symbols in `counts` (indexed by symbol),
/// where no code is longer than `max_len`. Symbols that don't occur get length 0.
///
/// The resulting code is complete (`sum(2^-len) == 1`), which the format requires.
fn code_lengths(counts: &[usize], max_len: usize) -> Vec<usize> {
    // Symbols that occur, the least frequent first. Ties are broken by symbol to keep this deterministic.
    let mut symbols: Vec<usize> = (0..counts.len()).filter(|&s| counts[s] > 0).collect();
    symbols.sort_by_key(|&s| (counts[s], s));
    let n = symbols.len();
    assert!(n >= 2, "a huffman code needs at least two symbols");
    assert!(n <= 1 << max_len);

    // Build the Huffman tree. Nodes 0..n are the leaves in the order of `symbols`, the inner nodes
    // are created in order of non-decreasing weight. So the lightest node not used yet is always
    // either the next leaf or the next inner node.
    let mut weight: Vec<usize> = symbols.iter().map(|&s| counts[s]).collect();
    let mut parent = alloc::vec![0; 2 * n - 1];
    let mut next_leaf = 0;
    let mut next_inner = n;
    for node in n..2 * n - 1 {
        let mut node_weight = 0;
        for _ in 0..2 {
            let take_leaf =
                next_leaf < n && (next_inner == node || weight[next_leaf] <= weight[next_inner]);
            let child = if take_leaf {
                next_leaf += 1;
                next_leaf - 1
            } else {
                next_inner += 1;
                next_inner - 1
            };
            parent[child] = node;
            node_weight += weight[child];
        }
        weight.push(node_weight);
    }

    // The root is the last node and parents come after their children,
    // so going backwards visits every parent before its children.
    let root = 2 * n - 2;
    let mut depth = alloc::vec![0; 2 * n - 1];
    for node in (0..root).rev() {
        depth[node] = depth[parent[node]] + 1;
    }

    // Codes that are too long are cut to max_len, which oversubscribes the code.
    // `kraft_sum` measures that: it is exactly `1 << max_len` for a complete code.
    let kraft = |len: usize| 1usize << (max_len - len);
    let target = 1usize << max_len;
    let mut lens: Vec<usize> = depth[..n].iter().map(|&d| d.min(max_len)).collect();
    let mut kraft_sum: usize = lens.iter().map(|&len| kraft(len)).sum();
    // Make the longest codes that can still grow one longer, they cost the least bits.
    // Among those the least frequent symbol is picked.
    while kraft_sum > target {
        let idx = (0..n)
            .filter(|&idx| lens[idx] < max_len)
            .max_by_key(|&idx| (lens[idx], core::cmp::Reverse(idx)))
            .unwrap();
        kraft_sum -= kraft(lens[idx]) / 2;
        lens[idx] += 1;
    }
    // This might have freed more room than needed, give it to the most frequent symbols that fit.
    // There always is one: kraft_sum and target are multiples of the kraft value of the longest code.
    while kraft_sum < target {
        let room = target - kraft_sum;
        let idx = (0..n)
            .rev()
            .find(|&idx| lens[idx] > 1 && kraft(lens[idx]) <= room)
            .unwrap();
        kraft_sum += kraft(lens[idx]);
        lens[idx] -= 1;
    }

    let mut lengths = alloc::vec![0; counts.len()];
    for (&symbol, &len) in symbols.iter().zip(&lens) {
        lengths[symbol] = len;
    }
    debug_assert_eq!(
        lengths
            .iter()
            .filter(|&&len| len > 0)
            .map(|&len| 1usize << (max_len - len))
            .sum::<usize>(),
        1 << max_len,
        "incomplete huffman code"
    );
    lengths
}

#[test]
fn code_lengths_are_limited_and_complete() {
    // Fibonacci counts produce the deepest possible tree
    let mut counts = alloc::vec![1usize, 1];
    while counts.len() < 40 {
        counts.push(counts[counts.len() - 1] + counts[counts.len() - 2]);
    }
    for max_len in 6..=MAX_CODE_LEN {
        for num_symbols in 2..counts.len() {
            let lengths = code_lengths(&counts[..num_symbols], max_len);
            assert!(lengths.iter().all(|&len| len >= 1 && len <= max_len));
            let kraft: usize = lengths.iter().map(|&len| 1 << (max_len - len)).sum();
            assert_eq!(kraft, 1 << max_len);
            // more frequent symbols never get longer codes
            assert!(lengths.windows(2).all(|w| w[0] >= w[1]));
        }
    }

    // Without the need to limit, the lengths are those of a regular Huffman code
    assert_eq!(code_lengths(&[1, 1, 2, 4], 11), alloc::vec![3, 3, 2, 1]);
    assert_eq!(code_lengths(&[5, 0, 5], 11), alloc::vec![1, 0, 1]);
}

#[test]
fn counts() {
    let counts = &[3, 0, 4, 1, 5];
    let table = HuffmanTable::build_from_counts(counts).codes;

    assert_eq!(table[1].1, 0);
    assert!(table[3].1 >= table[0].1);
    assert!(table[0].1 >= table[2].1);
    assert!(table[2].1 >= table[4].1);

    let counts = &[3, 0, 4, 0, 7, 2, 2, 2, 0, 2, 2, 1, 5];
    let table = HuffmanTable::build_from_counts(counts).codes;

    assert_eq!(table[1].1, 0);
    assert_eq!(table[3].1, 0);
    assert_eq!(table[8].1, 0);
    assert!(table[11].1 >= table[5].1);
    assert!(table[5].1 >= table[6].1);
    assert!(table[6].1 >= table[7].1);
    assert!(table[7].1 >= table[9].1);
    assert!(table[9].1 >= table[10].1);
    assert!(table[10].1 >= table[0].1);
    assert!(table[0].1 >= table[2].1);
    assert!(table[2].1 >= table[12].1);
    assert!(table[12].1 >= table[4].1);
}

#[test]
fn count_symbols_counts() {
    let data: Vec<u8> = (0..1003u32).map(|x| (x * x % 7) as u8).collect();
    let mut expected = [0usize; 256];
    for &x in &data {
        expected[x as usize] += 1;
    }
    assert_eq!(count_symbols(&data), expected);
}

#[test]
fn from_data() {
    let counts = &[3, 0, 4, 1, 5];
    let table = HuffmanTable::build_from_counts(counts).codes;

    let data = &[0, 2, 4, 4, 0, 3, 2, 2, 0, 2, 4, 4, 4];
    let table2 = HuffmanTable::build_from_data(data).codes;

    assert_eq!(table, table2);
}

// Parts of this file follow libzstd's lib/compress/fse_compress.c.
// libzstd: Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved. Used under its
// BSD license, in LICENSE-zstd (libzstd is also available under the GPLv2).

use crate::bit_io::BitWriter;
use alloc::vec::Vec;

pub(crate) struct FSEEncoder<'output, V: AsMut<Vec<u8>>> {
    pub(super) table: FSETable,
    writer: &'output mut BitWriter<V>,
}

impl<V: AsMut<Vec<u8>>> FSEEncoder<'_, V> {
    pub fn new(table: FSETable, writer: &mut BitWriter<V>) -> FSEEncoder<'_, V> {
        FSEEncoder { table, writer }
    }

    /// Encodes the data using the provided table
    /// Writes
    /// * Table description
    /// * Encoded data
    /// * Last state index
    /// * Padding bits to fill up last byte
    #[cfg(any(test, feature = "fuzz_exports"))]
    pub fn encode(&mut self, data: &[u8]) {
        self.write_table();

        let mut state = self.table.initial_state(data[data.len() - 1]);
        for x in data[0..data.len() - 1].iter().rev().copied() {
            self.table.encode_symbol(&mut state, x, self.writer);
        }
        self.table.flush_state(state, self.writer);

        let bits_to_fill = self.writer.misaligned();
        if bits_to_fill == 0 {
            self.writer.write_bits(1u32, 8);
        } else {
            self.writer.write_bits(1u32, bits_to_fill);
        }
    }

    /// Encodes the data using the provided table but with two interleaved streams
    /// Writes
    /// * Table description
    /// * Encoded data with two interleaved states
    /// * Both Last state indexes
    /// * Padding bits to fill up last byte
    pub fn encode_interleaved(&mut self, data: &[u8]) {
        self.write_table();

        let mut state_1 = self.table.initial_state(data[data.len() - 1]);
        let mut state_2 = self.table.initial_state(data[data.len() - 2]);

        // The first two symbols are represented by the start states
        // Then encode the state transitions for two symbols at a time
        let mut idx = data.len() - 4;
        loop {
            self.table
                .encode_symbol(&mut state_1, data[idx + 1], self.writer);
            self.table
                .encode_symbol(&mut state_2, data[idx], self.writer);

            if idx < 2 {
                break;
            }
            idx -= 2;
        }

        // Determine if we have an even or odd number of symbols to encode
        // If odd we need to encode the last states transition and encode the final states in the flipped order
        if idx == 1 {
            self.table.encode_symbol(&mut state_1, data[0], self.writer);
            self.table.flush_state(state_2, self.writer);
            self.table.flush_state(state_1, self.writer);
        } else {
            self.table.flush_state(state_1, self.writer);
            self.table.flush_state(state_2, self.writer);
        }

        let bits_to_fill = self.writer.misaligned();
        if bits_to_fill == 0 {
            self.writer.write_bits(1u32, 8);
        } else {
            self.writer.write_bits(1u32, bits_to_fill);
        }
    }

    fn write_table(&mut self) {
        self.table.write_table(self.writer);
    }

    #[cfg(any(test, feature = "fuzz_exports"))]
    pub(super) fn acc_log(&self) -> u8 {
        self.table.acc_log()
    }
}

/// A table for encoding with FSE, built like `FSE_buildCTable` of the reference implementation.
///
/// Tables can be rebuilt in place, so encoding many blocks doesn't allocate.
#[derive(Debug, Clone)]
pub struct FSETable {
    /// `1 << acc_log`
    pub(crate) table_size: usize,
    /// Normalized probabilities, indexed by symbol. `-1` stands for "less than one".
    probs: [i32; 256],
    /// The states of each symbol (as `table_size + index in the decoding table`),
    /// grouped by symbol and ordered by index within a group
    state_table: Vec<u32>,
    /// Indexed by symbol
    transforms: [SymbolTransform; 256],
}

/// How to find the bits to write and the next state for a symbol in constant time,
/// like `FSE_symbolCompressionTransform` of the reference implementation
#[derive(Debug, Clone, Copy, Default)]
struct SymbolTransform {
    /// `(state + delta_nb_bits) >> 16` is the number of bits to write for the state
    delta_nb_bits: u32,
    /// Offset of the symbol's states in `state_table`, minus its probability
    delta_find_state: i32,
}

impl FSETable {
    /// A table that can't encode anything yet, to be filled with one of the `rebuild` functions
    pub(crate) fn empty() -> Self {
        FSETable {
            table_size: 0,
            probs: [0; 256],
            state_table: Vec::new(),
            transforms: [SymbolTransform::default(); 256],
        }
    }

    /// `probs` are normalized probabilities indexed by symbol that sum up to `1 << acc_log`.
    pub(crate) fn from_probabilities(probs: &[i32], acc_log: u8) -> Self {
        let mut table = Self::empty();
        let mut all_probs = [0; 256];
        all_probs[..probs.len()].copy_from_slice(probs);
        table.rebuild(&all_probs, acc_log);
        table
    }

    /// Rebuilds the table for symbols that occur as often as in `counts` (indexed by symbol, may have trailing zeros)
    pub(crate) fn rebuild_from_counts(
        &mut self,
        counts: &[usize],
        max_log: u8,
        avoid_0_numbit: bool,
    ) {
        let max_symbol = counts.iter().rposition(|&count| count > 0).unwrap_or(0);
        let mut probs = [0; 256];
        let acc_log = normalize_counts(&counts[..=max_symbol], max_log, avoid_0_numbit, &mut probs);
        self.rebuild(&probs, acc_log);
    }

    /// Rebuilds this table as the table of the RLE compression mode of the sequence section:
    /// every value is `symbol`, so neither the initial state nor any state transition
    /// takes up bits in the bitstream.
    ///
    /// This table has no description that could be written with [`FSETable::write_table`];
    /// in RLE mode only the symbol itself is written.
    pub(crate) fn rebuild_rle(&mut self, symbol: u8) {
        let mut probs = [0; 256];
        probs[symbol as usize] = 1;
        self.rebuild(&probs, 0);
    }

    /// Builds the table from normalized probabilities (`FSE_buildCTable` in the reference implementation)
    fn rebuild(&mut self, probs: &[i32; 256], acc_log: u8) {
        let table_size = 1usize << acc_log;
        self.table_size = table_size;
        self.probs = *probs;

        // Spread the symbols over the decoding table exactly like the decoder does:
        // symbols with probability -1 at the end, the others with a fixed step.
        // `state_table` is used to hold the symbol at each position for now.
        self.state_table.clear();
        self.state_table.resize(table_size, 0);
        let mut negative_idx = table_size - 1;
        for (symbol, &prob) in probs.iter().enumerate() {
            if prob == -1 {
                self.state_table[negative_idx] = symbol as u32;
                negative_idx = negative_idx.wrapping_sub(1);
            }
        }
        let mut position = 0;
        for (symbol, &prob) in probs.iter().enumerate() {
            for _ in 0..prob.max(0) {
                self.state_table[position] = symbol as u32;
                position = next_position(position, table_size);
                while position > negative_idx {
                    position = next_position(position, table_size);
                }
            }
        }

        // Each symbol gets as many consecutive slots in the state table as it has states
        let acc_log = acc_log as u32;
        let mut next_slot = [0u32; 256];
        let mut total = 0i32;
        for (symbol, &prob) in probs.iter().enumerate() {
            let transform = &mut self.transforms[symbol];
            match prob {
                0 => {
                    // Never used, but must not overflow if it is
                    *transform = SymbolTransform {
                        delta_nb_bits: ((acc_log + 1) << 16).wrapping_sub(table_size as u32),
                        delta_find_state: 0,
                    };
                }
                -1 | 1 => {
                    *transform = SymbolTransform {
                        delta_nb_bits: (acc_log << 16).wrapping_sub(table_size as u32),
                        delta_find_state: total - 1,
                    };
                    next_slot[symbol] = total as u32;
                    total += 1;
                }
                prob => {
                    let prob = prob as u32;
                    let max_bits_out = acc_log - (prob - 1).ilog2();
                    let min_state_plus = prob << max_bits_out;
                    *transform = SymbolTransform {
                        delta_nb_bits: (max_bits_out << 16).wrapping_sub(min_state_plus),
                        delta_find_state: total - prob as i32,
                    };
                    next_slot[symbol] = total as u32;
                    total += prob as i32;
                }
            }
        }
        assert_eq!(total as usize, table_size, "probabilities don't add up");

        // Put the states into the slots of their symbols, in order of their position.
        // The symbols are copied out first since the slots overwrite them.
        let mut symbol_at = [0u8; 1 << 9];
        let symbols: &mut [u8] = if table_size <= symbol_at.len() {
            &mut symbol_at[..table_size]
        } else {
            // Only for unusually large tables (tests); the format allows at most 2^9 states
            return self.place_states_large(next_slot);
        };
        for (symbol, &slot) in symbols.iter_mut().zip(&self.state_table) {
            *symbol = slot as u8;
        }
        for (position, &symbol) in symbols.iter().enumerate() {
            let slot = &mut next_slot[symbol as usize];
            self.state_table[*slot as usize] = (table_size + position) as u32;
            *slot += 1;
        }
    }

    fn place_states_large(&mut self, mut next_slot: [u32; 256]) {
        let symbols: Vec<u32> = self.state_table.clone();
        for (position, &symbol) in symbols.iter().enumerate() {
            let slot = &mut next_slot[symbol as usize];
            self.state_table[*slot as usize] = (self.table_size + position) as u32;
            *slot += 1;
        }
    }

    /// The initial state for encoding (backwards) a stream that ends with `symbol`,
    /// in the representation [`FSETable::encode_symbol`] works with (`FSE_initCState2`)
    #[inline(always)]
    pub(crate) fn initial_state(&self, symbol: u8) -> u32 {
        debug_assert!(self.probs[symbol as usize] != 0);
        let transform = self.transforms[symbol as usize];
        let num_bits = transform.delta_nb_bits.wrapping_add(1 << 15) >> 16;
        let value = (num_bits << 16).wrapping_sub(transform.delta_nb_bits);
        let slot = (value >> num_bits) as i32 + transform.delta_find_state;
        self.state_table[slot as usize]
    }

    /// Writes the bits that lead from the state of `symbol` to the current `state`
    /// and moves `state` to that state
    #[inline(always)]
    pub(crate) fn encode_symbol<V: AsMut<Vec<u8>>>(
        &self,
        state: &mut u32,
        symbol: u8,
        writer: &mut BitWriter<V>,
    ) {
        let (bits, num_bits) = self.transition(state, symbol);
        writer.write_bits(bits, num_bits as usize);
    }

    /// Like [`FSETable::encode_symbol`] but returns the bits to write and how many there are
    /// (at most the accuracy log) instead of writing them
    #[inline(always)]
    pub(crate) fn transition(&self, state: &mut u32, symbol: u8) -> (u32, u32) {
        let transform = self.transforms[symbol as usize];
        let num_bits = state.wrapping_add(transform.delta_nb_bits) >> 16;
        let bits = *state & ((1 << num_bits) - 1);
        let slot = (*state >> num_bits) as i32 + transform.delta_find_state;
        *state = self.state_table[slot as usize];
        (bits, num_bits)
    }

    /// Writes the final state, which the decoder reads first
    #[inline(always)]
    pub(crate) fn flush_state<V: AsMut<Vec<u8>>>(&self, state: u32, writer: &mut BitWriter<V>) {
        writer.write_bits(state - self.table_size as u32, self.acc_log() as usize);
    }

    pub fn acc_log(&self) -> u8 {
        self.table_size.ilog2() as u8
    }

    /// The normalized probability of `symbol` in this table. `-1` stands for "less than one",
    /// `0` means the table cannot encode `symbol` at all.
    pub(crate) fn symbol_probability(&self, symbol: u8) -> i32 {
        self.probs[symbol as usize]
    }

    pub(crate) fn write_table<V: AsMut<Vec<u8>>>(&self, writer: &mut BitWriter<V>) {
        write_description(&self.probs, self.acc_log(), writer);
    }
}

/// Writes the description of a table with the probabilities `probs` (indexed by symbol)
fn write_description<V: AsMut<Vec<u8>>>(
    probs: &[i32; 256],
    acc_log: u8,
    writer: &mut BitWriter<V>,
) {
    writer.write_bits(acc_log - 5, 4);
    let mut probability_counter = 0usize;
    let probability_sum = 1 << acc_log;

    let mut prob_idx = 0;
    while probability_counter < probability_sum {
        let max_remaining_value = probability_sum - probability_counter + 1;
        let bits_to_write = max_remaining_value.ilog2() + 1;
        let low_threshold = ((1 << bits_to_write) - 1) - (max_remaining_value);
        let mask = (1 << (bits_to_write - 1)) - 1;

        let prob = probs[prob_idx];
        prob_idx += 1;
        let value = (prob + 1) as u32;
        if value < low_threshold as u32 {
            writer.write_bits(value, bits_to_write as usize - 1);
        } else if value > mask {
            writer.write_bits(value + low_threshold as u32, bits_to_write as usize);
        } else {
            writer.write_bits(value, bits_to_write as usize);
        }

        if prob == -1 {
            probability_counter += 1;
        } else if prob > 0 {
            probability_counter += prob as usize;
        } else {
            let mut zeros = 0u8;
            while probs[prob_idx] == 0 {
                zeros += 1;
                prob_idx += 1;
                if zeros == 3 {
                    writer.write_bits(3u8, 2);
                    zeros = 0;
                }
            }
            writer.write_bits(zeros, 2);
        }
    }
    writer.write_bits(0u8, writer.misaligned());
}

pub fn build_table_from_data(
    data: impl Iterator<Item = u8>,
    max_log: u8,
    avoid_0_numbit: bool,
) -> FSETable {
    let mut counts = [0; 256];
    for x in data {
        counts[x as usize] += 1;
    }
    build_table_from_symbol_counts(&counts, max_log, avoid_0_numbit)
}

/// Like [`build_table_from_data`], but takes how often each symbol occurs instead of the symbols themselves.
/// `counts` is indexed by symbol and may have trailing zeros.
pub(crate) fn build_table_from_symbol_counts(
    counts: &[usize],
    max_log: u8,
    avoid_0_numbit: bool,
) -> FSETable {
    let mut table = FSETable::empty();
    table.rebuild_from_counts(counts, max_log, avoid_0_numbit);
    table
}

/// Normalizes `counts` (indexed by symbol, no trailing zeros) into `probs` so they sum up to
/// `1 << acc_log` and returns `acc_log`
fn normalize_counts(
    counts: &[usize],
    max_log: u8,
    avoid_0_numbit: bool,
    probs: &mut [i32; 256],
) -> u8 {
    let total: usize = counts.iter().sum();
    assert!(total > 0);
    let acc_log = optimal_acc_log(total, counts.len() - 1, max_log);
    let table_size = 1i64 << acc_log;
    let used_symbols = counts.iter().filter(|&&count| count > 0).count();
    assert!(
        used_symbols as i64 <= table_size,
        "{} symbols don't fit into a table with accuracy log {}",
        used_symbols,
        acc_log
    );

    // Give each symbol its share of the table, rounded to the nearest state but at least one state
    *probs = [0; 256];
    // With only one symbol present a second one is needed to avoid states with 0 bits
    let probs = &mut probs[..counts.len().max(if avoid_0_numbit { 2 } else { 1 })];
    for (prob, &count) in probs.iter_mut().zip(counts) {
        if count > 0 {
            let share = (count as i64 * table_size + total as i64 / 2) / total as i64;
            *prob = share.max(1) as i32;
        }
    }

    // Rounding leaves a few states too many or too few, the most probable symbols are
    // affected the least (relative to their probability) by fixing that
    let mut diff = table_size - probs.iter().map(|&p| p as i64).sum::<i64>();
    while diff != 0 {
        let max = probs.iter_mut().max().unwrap();
        if diff > 0 {
            *max += diff as i32;
            diff = 0;
        } else {
            // max is at least 2 here: if all used symbols had probability 1 the sum could not be too big
            let decrease = i64::min(-diff, *max as i64 / 2);
            *max -= decrease as i32;
            diff += decrease;
        }
    }

    let max = probs.iter_mut().max().unwrap();
    if avoid_0_numbit && *max > 1 << (acc_log - 1) {
        let redistribute = *max - (1 << (acc_log - 1));
        *max -= redistribute;
        let max = *max;

        // find first occurence of the second_max to avoid lifting the last zero
        let second_max = *probs.iter_mut().filter(|x| **x != max).max().unwrap();
        let second_max = probs.iter_mut().find(|x| **x == second_max).unwrap();
        *second_max += redistribute;
        assert!(*second_max <= max);
    }

    acc_log
}

/// Chooses the accuracy log for a table encoding `total` symbols up to `max_symbol`,
/// like `FSE_optimalTableLog` of the reference implementation:
/// Small inputs get smaller tables since their description would cost more than the precision gains.
fn optimal_acc_log(total: usize, max_symbol: usize, max_log: u8) -> u8 {
    const MIN_ACC_LOG: u8 = 5;
    // For small inputs there is no need for more precision than this
    let max_bits_src = total.saturating_sub(1).max(1).ilog2().saturating_sub(2) as u8;
    // Enough states for all symbols present
    let min_bits = u8::min(total.ilog2() as u8 + 1, max_symbol.max(1).ilog2() as u8 + 2);
    let acc_log = max_log.min(max_bits_src).max(min_bits);
    acc_log.clamp(MIN_ACC_LOG, max_log)
}

/// Calculate the position of the next entry of the table given the current
/// position and size of the table.
fn next_position(mut p: usize, table_size: usize) -> usize {
    p += (table_size >> 1) + (table_size >> 3) + 3;
    p &= table_size - 1;
    p
}

const ML_DIST: &[i32] = &[
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];

const LL_DIST: &[i32] = &[
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];

const OF_DIST: &[i32] = &[
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

pub(crate) fn default_ml_table() -> FSETable {
    FSETable::from_probabilities(ML_DIST, 6)
}

pub(crate) fn default_ll_table() -> FSETable {
    FSETable::from_probabilities(LL_DIST, 6)
}

pub(crate) fn default_of_table() -> FSETable {
    FSETable::from_probabilities(OF_DIST, 5)
}

#[test]
fn tables_roundtrip_through_the_decoder() {
    use crate::bit_io::BitReaderReversed;
    use crate::fse::{FSEDecoder, FSETable as DecoderTable};

    // Encode random data with many tables and decode it with the decoder's table for the same probabilities
    let mut rng = 0x1234_5678u32;
    let mut random = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng
    };
    let mut probabilities: Vec<(Vec<i32>, u8)> = alloc::vec![
        (LL_DIST.to_vec(), 6),
        (ML_DIST.to_vec(), 6),
        (OF_DIST.to_vec(), 5),
        (alloc::vec![0, 0, -1, 3, 2, 2, (1 << 6) - 8], 6),
    ];
    for _ in 0..200 {
        let num_symbols = 2 + random() as usize % 40;
        let counts: Vec<usize> = (0..num_symbols)
            .map(|_| match random() % 4 {
                0 => 0,
                1 => 1,
                2 => random() as usize % 10,
                _ => random() as usize % 1000,
            })
            .collect();
        if counts.iter().filter(|&&c| c > 0).count() < 2 {
            continue;
        }
        let max_log = 6 + (random() % 4) as u8;
        let max_symbol = counts.iter().rposition(|&c| c > 0).unwrap();
        let mut probs = [0; 256];
        let acc_log = normalize_counts(&counts[..=max_symbol], max_log, true, &mut probs);
        probabilities.push((probs[..=max_symbol].to_vec(), acc_log));
    }

    for (probs, acc_log) in &probabilities {
        let table = FSETable::from_probabilities(probs, *acc_log);
        let symbols: Vec<u8> = (0..probs.len() as u8)
            .filter(|&s| table.symbol_probability(s) != 0)
            .collect();
        let data: Vec<u8> = (0..500)
            .map(|_| symbols[random() as usize % symbols.len()])
            .collect();

        let mut writer = BitWriter::new();
        let mut state = table.initial_state(data[data.len() - 1]);
        for &symbol in data[..data.len() - 1].iter().rev() {
            table.encode_symbol(&mut state, symbol, &mut writer);
        }
        table.flush_state(state, &mut writer);
        let padding = writer.misaligned();
        writer.write_bits(1u8, if padding == 0 { 8 } else { padding });
        let encoded = writer.dump();

        let mut decoder_table = DecoderTable::new(255);
        decoder_table
            .build_from_probabilities(*acc_log, probs)
            .unwrap();
        let mut decoder = FSEDecoder::new(&decoder_table);
        let mut reader = BitReaderReversed::new(&encoded);
        // skip the padding
        let mut skipped = 0;
        while reader.get_bits(1) == 0 {
            skipped += 1;
            assert!(skipped < 8);
        }
        decoder.init_state(&mut reader).unwrap();
        for (idx, &expected) in data.iter().enumerate() {
            assert_eq!(decoder.decode_symbol(), expected, "symbol {}", idx);
            if idx + 1 < data.len() {
                decoder.update_state(&mut reader);
            }
        }
        assert_eq!(reader.bits_remaining(), 0);
    }
}

#[test]
fn rebuilding_reuses_the_table() {
    let mut table = FSETable::empty();
    table.rebuild_from_counts(&[10, 20, 30, 5], 9, true);
    let capacity = table.state_table.capacity();
    table.rebuild_from_counts(&[1, 2, 3], 9, true);
    table.rebuild_rle(3);
    table.rebuild_from_counts(&[10, 20, 30, 5], 9, true);
    assert_eq!(table.state_table.capacity(), capacity);
}

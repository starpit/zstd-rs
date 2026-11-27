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

    #[cfg(any(test, feature = "fuzz_exports"))]
    pub fn into_table(self) -> FSETable {
        self.table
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

        let mut state = self.table.start_state(data[data.len() - 1]);
        for x in data[0..data.len() - 1].iter().rev().copied() {
            let next = self.table.next_state(x, state.index);
            let diff = state.index - next.baseline;
            self.writer.write_bits(diff as u64, next.num_bits as usize);
            state = next;
        }
        self.writer
            .write_bits(state.index as u64, self.acc_log() as usize);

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

        let mut state_1 = self.table.start_state(data[data.len() - 1]);
        let mut state_2 = self.table.start_state(data[data.len() - 2]);

        // The first two symbols are represented by the start states
        // Then encode the state transitions for two symbols at a time
        let mut idx = data.len() - 4;
        loop {
            {
                let state = state_1;
                let x = data[idx + 1];
                let next = self.table.next_state(x, state.index);
                let diff = state.index - next.baseline;
                self.writer.write_bits(diff as u64, next.num_bits as usize);
                state_1 = next;
            }
            {
                let state = state_2;
                let x = data[idx];
                let next = self.table.next_state(x, state.index);
                let diff = state.index - next.baseline;
                self.writer.write_bits(diff as u64, next.num_bits as usize);
                state_2 = next;
            }

            if idx < 2 {
                break;
            }
            idx -= 2;
        }

        // Determine if we have an even or odd number of symbols to encode
        // If odd we need to encode the last states transition and encode the final states in the flipped order
        if idx == 1 {
            let state = state_1;
            let x = data[0];
            let next = self.table.next_state(x, state.index);
            let diff = state.index - next.baseline;
            self.writer.write_bits(diff as u64, next.num_bits as usize);
            state_1 = next;

            self.writer
                .write_bits(state_2.index as u64, self.acc_log() as usize);
            self.writer
                .write_bits(state_1.index as u64, self.acc_log() as usize);
        } else {
            self.writer
                .write_bits(state_1.index as u64, self.acc_log() as usize);
            self.writer
                .write_bits(state_2.index as u64, self.acc_log() as usize);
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

    pub(super) fn acc_log(&self) -> u8 {
        self.table.acc_log()
    }
}

#[derive(Debug, Clone)]
pub struct FSETable {
    /// Indexed by symbol
    pub(super) states: [SymbolStates; 256],
    /// Sum of all states.states.len()
    pub(crate) table_size: usize,
    /// For [`FSETable::encode_symbol`]: the states of each symbol (as `table_size + index`),
    /// grouped by symbol and ordered by index within a group
    state_table: Vec<u16>,
    /// For [`FSETable::encode_symbol`], indexed by symbol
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
    fn new(states: [SymbolStates; 256], table_size: usize) -> Self {
        let mut table = FSETable {
            states,
            table_size,
            state_table: Vec::new(),
            transforms: [SymbolTransform::default(); 256],
        };
        table.build_transforms();
        table
    }

    /// Builds the tables for [`FSETable::encode_symbol`] (`FSE_buildCTable` in the reference implementation)
    fn build_transforms(&mut self) {
        let table_size = self.table_size as u32;
        let acc_log = self.acc_log() as u32;
        let mut symbol_at = alloc::vec![0u8; self.table_size];
        for (symbol, states) in self.states.iter().enumerate() {
            for state in &states.states {
                symbol_at[state.index] = symbol as u8;
            }
        }

        let mut next_slot = [0usize; 256];
        let mut total = 0i32;
        for (symbol, states) in self.states.iter().enumerate() {
            let transform = &mut self.transforms[symbol];
            match states.probability {
                0 => {
                    // Never used, but must not overflow if it is
                    transform.delta_nb_bits = ((acc_log + 1) << 16).wrapping_sub(table_size);
                }
                -1 | 1 => {
                    transform.delta_nb_bits = (acc_log << 16).wrapping_sub(table_size);
                    transform.delta_find_state = total - 1;
                    next_slot[symbol] = total as usize;
                    total += 1;
                }
                probability => {
                    let probability = probability as u32;
                    let max_bits_out = acc_log - (probability - 1).ilog2();
                    let min_state_plus = probability << max_bits_out;
                    transform.delta_nb_bits = (max_bits_out << 16).wrapping_sub(min_state_plus);
                    transform.delta_find_state = total - probability as i32;
                    next_slot[symbol] = total as usize;
                    total += probability as i32;
                }
            }
        }

        self.state_table = alloc::vec![0; self.table_size];
        for (index, symbol) in symbol_at.iter().copied().enumerate() {
            let slot = &mut next_slot[symbol as usize];
            self.state_table[*slot] = (self.table_size + index) as u16;
            *slot += 1;
        }
    }

    /// The initial state for encoding (backwards) a stream that ends with `symbol`,
    /// in the representation [`FSETable::encode_symbol`] works with
    #[inline(always)]
    pub(crate) fn initial_state(&self, symbol: u8) -> u32 {
        (self.table_size + self.start_state(symbol).index) as u32
    }

    /// Writes the bits that lead from the state of `symbol` to the current `state`
    /// and moves `state` to that state. Equivalent to [`FSETable::next_state`] but in constant time.
    #[inline(always)]
    pub(crate) fn encode_symbol<V: AsMut<Vec<u8>>>(
        &self,
        state: &mut u32,
        symbol: u8,
        writer: &mut BitWriter<V>,
    ) {
        let transform = self.transforms[symbol as usize];
        let num_bits = state.wrapping_add(transform.delta_nb_bits) >> 16;
        writer.write_bits(*state & ((1 << num_bits) - 1), num_bits as usize);
        let slot = (*state >> num_bits) as i32 + transform.delta_find_state;
        *state = self.state_table[slot as usize] as u32;
    }

    /// Writes the final state, which the decoder reads first
    #[inline(always)]
    pub(crate) fn flush_state<V: AsMut<Vec<u8>>>(&self, state: u32, writer: &mut BitWriter<V>) {
        writer.write_bits(state - self.table_size as u32, self.acc_log() as usize);
    }

    pub(crate) fn next_state(&self, symbol: u8, idx: usize) -> &State {
        let states = &self.states[symbol as usize];
        states.get(idx, self.table_size)
    }

    pub(crate) fn start_state(&self, symbol: u8) -> &State {
        let states = &self.states[symbol as usize];
        &states.states[0]
    }

    pub fn acc_log(&self) -> u8 {
        self.table_size.ilog2() as u8
    }

    /// The normalized probability of `symbol` in this table. `-1` stands for "less than one",
    /// `0` means the table cannot encode `symbol` at all.
    pub(crate) fn symbol_probability(&self, symbol: u8) -> i32 {
        self.states[symbol as usize].probability
    }

    /// The table that corresponds to the RLE compression mode of the sequence section:
    /// every value is `symbol`, so neither the initial state nor any state transition
    /// takes up bits in the bitstream.
    ///
    /// This table has no description that could be written with [`FSETable::write_table`];
    /// in RLE mode only the symbol itself is written.
    pub(crate) fn rle(symbol: u8) -> Self {
        let mut states = core::array::from_fn::<SymbolStates, 256, _>(|_| SymbolStates {
            states: Vec::new(),
            probability: 0,
        });
        states[symbol as usize] = SymbolStates {
            states: alloc::vec![State {
                num_bits: 0,
                baseline: 0,
                last_index: 0,
                index: 0,
            }],
            probability: 1,
        };
        FSETable::new(states, 1)
    }

    pub(crate) fn write_table<V: AsMut<Vec<u8>>>(&self, writer: &mut BitWriter<V>) {
        writer.write_bits(self.acc_log() - 5, 4);
        let mut probability_counter = 0usize;
        let probability_sum = 1 << self.acc_log();

        let mut prob_idx = 0;
        while probability_counter < probability_sum {
            let max_remaining_value = probability_sum - probability_counter + 1;
            let bits_to_write = max_remaining_value.ilog2() + 1;
            let low_threshold = ((1 << bits_to_write) - 1) - (max_remaining_value);
            let mask = (1 << (bits_to_write - 1)) - 1;

            let prob = self.states[prob_idx].probability;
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
                while self.states[prob_idx].probability == 0 {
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
}

#[derive(Debug, Clone)]
pub(super) struct SymbolStates {
    /// Sorted by baseline to allow easy lookup using an index
    pub(super) states: Vec<State>,
    pub(super) probability: i32,
}

impl SymbolStates {
    fn get(&self, idx: usize, max_idx: usize) -> &State {
        let start_search_at = (idx * self.states.len()) / max_idx;
        self.states[start_search_at..]
            .iter()
            .find(|state| state.contains(idx))
            .unwrap()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct State {
    /// How many bits the range of this state needs to be encoded as
    pub(crate) num_bits: u8,
    /// The first index targeted by this state
    pub(crate) baseline: usize,
    /// The last index targeted by this state (baseline + the maximum number with numbits bits allows)
    pub(crate) last_index: usize,
    /// Index of this state in the decoding table
    pub(crate) index: usize,
}

impl State {
    fn contains(&self, idx: usize) -> bool {
        self.baseline <= idx && self.last_index >= idx
    }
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
    let max_symbol = counts.iter().rposition(|&count| count > 0).unwrap_or(0);
    build_table_from_counts(&counts[..=max_symbol], max_log, avoid_0_numbit)
}

fn build_table_from_counts(counts: &[usize], max_log: u8, avoid_0_numbit: bool) -> FSETable {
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
    let mut probs = [0i32; 256];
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

    build_table_from_probabilities(probs, acc_log)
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

pub(super) fn build_table_from_probabilities(probs: &[i32], acc_log: u8) -> FSETable {
    let mut states = core::array::from_fn::<SymbolStates, 256, _>(|_| SymbolStates {
        states: Vec::new(),
        probability: 0,
    });

    // distribute -1 symbols
    let mut negative_idx = (1 << acc_log) - 1;
    for (symbol, _prob) in probs
        .iter()
        .copied()
        .enumerate()
        .filter(|prob| prob.1 == -1)
    {
        states[symbol].states.push(State {
            num_bits: acc_log,
            baseline: 0,
            last_index: (1 << acc_log) - 1,
            index: negative_idx,
        });
        states[symbol].probability = -1;
        negative_idx -= 1;
    }

    // distribute other symbols

    // Setup all needed states per symbol with their respective index
    let mut idx = 0;
    for (symbol, prob) in probs.iter().copied().enumerate() {
        if prob <= 0 {
            continue;
        }
        states[symbol].probability = prob;
        let states = &mut states[symbol].states;
        for _ in 0..prob {
            states.push(State {
                num_bits: 0,
                baseline: 0,
                last_index: 0,
                index: idx,
            });

            idx = next_position(idx, 1 << acc_log);
            while idx > negative_idx {
                idx = next_position(idx, 1 << acc_log);
            }
        }
        assert_eq!(states.len(), prob as usize);
    }

    // After all states know their index we can determine the numbits and baselines
    for (symbol, prob) in probs.iter().copied().enumerate() {
        if prob <= 0 {
            continue;
        }
        let prob = prob as u32;
        let state = &mut states[symbol];

        // We process the states in their order in the table
        state.states.sort_by_key(|l| l.index);

        let prob_log = if prob.is_power_of_two() {
            prob.ilog2()
        } else {
            prob.ilog2() + 1
        };
        let rounded_up = 1u32 << prob_log;

        // The lower states target double the amount of indexes -> numbits + 1
        let double_states = rounded_up - prob;
        let single_states = prob - double_states;
        let num_bits = acc_log - prob_log as u8;
        let mut baseline = (single_states as usize * (1 << (num_bits))) % (1 << acc_log);
        for (idx, state) in state.states.iter_mut().enumerate() {
            if (idx as u32) < double_states {
                let num_bits = num_bits + 1;
                state.baseline = baseline;
                state.num_bits = num_bits;
                state.last_index = baseline + ((1 << num_bits) - 1);

                baseline += 1 << num_bits;
                baseline %= 1 << acc_log;
            } else {
                state.baseline = baseline;
                state.num_bits = num_bits;
                state.last_index = baseline + ((1 << num_bits) - 1);
                baseline += 1 << num_bits;
            }
        }

        // For encoding we use the states ordered by the indexes they target
        state.states.sort_by_key(|l| l.baseline);
    }

    FSETable::new(states, 1 << acc_log)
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
    build_table_from_probabilities(ML_DIST, 6)
}

pub(crate) fn default_ll_table() -> FSETable {
    build_table_from_probabilities(LL_DIST, 6)
}

pub(crate) fn default_of_table() -> FSETable {
    build_table_from_probabilities(OF_DIST, 5)
}

#[test]
fn encode_symbol_matches_next_state() {
    // Compare the constant time encoding with the search over the states for many tables
    let mut rng = 0x1234_5678u32;
    let mut random = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng
    };
    let mut tables = alloc::vec![
        default_ll_table(),
        default_ml_table(),
        default_of_table(),
        FSETable::rle(7)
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
        tables.push(build_table_from_symbol_counts(
            &counts,
            6 + (random() % 4) as u8,
            true,
        ));
    }

    for table in &tables {
        let symbols: Vec<u8> = (0..=255u8)
            .filter(|&s| table.symbol_probability(s) != 0)
            .collect();
        let data: Vec<u8> = (0..500)
            .map(|_| symbols[random() as usize % symbols.len()])
            .collect();

        let mut slow = BitWriter::new();
        let mut state = table.start_state(data[0]);
        for &symbol in &data[1..] {
            let next = table.next_state(symbol, state.index);
            slow.write_bits((state.index - next.baseline) as u64, next.num_bits as usize);
            state = next;
        }
        slow.write_bits(state.index as u64, table.acc_log() as usize);

        let mut fast = BitWriter::new();
        let mut state = table.initial_state(data[0]);
        for &symbol in &data[1..] {
            table.encode_symbol(&mut state, symbol, &mut fast);
        }
        table.flush_state(state, &mut fast);

        for writer in [&mut slow, &mut fast] {
            let padding = writer.misaligned();
            writer.write_bits(0u8, padding);
        }
        assert_eq!(slow.dump(), fast.dump());
    }
}

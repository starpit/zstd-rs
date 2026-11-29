use alloc::vec::Vec;

use crate::{
    bit_io::BitWriter,
    blocks::sequence_section::{MAX_LITERAL_LENGTH_CODE, MAX_MATCH_LENGTH_CODE, MAX_OFFSET_CODE},
    encoding::frame_compressor::CompressState,
    encoding::{BlockSequences, Matcher},
    fse::fse_encoder::{default_ll_table, default_ml_table, default_of_table, FSETable},
    huff0::huff0_encoder,
};

/// Changes a compressed block makes to the state the decoder carries from block to block.
///
/// They must only be applied to the [`CompressState`] if the block is actually emitted as a
/// compressed block. If it ends up being stored raw instead, the decoder never sees them, and
/// later blocks that relied on them (treeless literals, repeat offsets, repeated FSE tables)
/// would not decode.
#[must_use]
pub(crate) struct BlockStateUpdate {
    huff_table: Option<huff0_encoder::HuffmanTable>,
    /// The table modes used for the sequence streams, if there are sequences
    table_modes: Option<[TableMode; 3]>,
    offset_hist: [u32; 3],
}

impl BlockStateUpdate {
    pub(crate) fn apply<M: Matcher>(self, state: &mut CompressState<M>) {
        if let Some(table) = self.huff_table {
            state.last_huff_table = Some(table);
        }
        if let Some([ll_mode, ml_mode, of_mode]) = self.table_modes {
            state.fse_tables.ll.commit(ll_mode);
            state.fse_tables.ml.commit(ml_mode);
            state.fse_tables.of.commit(of_mode);
        }
        state.offset_hist = self.offset_hist;
    }
}

/// Buffers [`compress_block`] needs for every block, kept to avoid allocating them again
pub(crate) struct BlockScratch {
    sequences: BlockSequences,
    codes: Vec<SequenceCodes>,
}

impl Default for BlockScratch {
    fn default() -> Self {
        Self {
            sequences: BlockSequences::new(),
            codes: Vec::new(),
        }
    }
}

/// A block of [`crate::common::BlockType::Compressed`]
///
/// Matches the data in the last space committed to the matcher, and appends the block body
/// (without the block header) to `output`.
pub fn compress_block<M: Matcher>(
    state: &mut CompressState<M>,
    output: &mut Vec<u8>,
) -> BlockStateUpdate {
    let CompressState {
        matcher,
        last_huff_table,
        fse_tables,
        offset_hist,
        scratch,
    } = state;
    let BlockScratch { sequences, codes } = scratch;
    sequences.clear();
    matcher.start_matching_into(sequences);
    let literals_vec = sequences.literals();

    let mut offset_hist = *offset_hist;
    codes.clear();
    codes.extend(sequences.sequences().iter().map(|sequence| {
        let ll = sequence.literal_len;
        SequenceCodes::new(&crate::blocks::sequence_section::Sequence {
            ll,
            ml: sequence.match_len,
            of: encode_offset_value(sequence.offset, ll, &mut offset_hist),
        })
    }));

    let mut update = BlockStateUpdate {
        huff_table: None,
        table_modes: None,
        offset_hist,
    };

    // literals section

    let mut writer = BitWriter::from(output);
    if literals_vec.len() > 1 && literals_vec.iter().all(|&x| x == literals_vec[0]) {
        // Huffman coding needs at least two different symbols
        rle_literals(literals_vec[0], literals_vec.len(), &mut writer);
    } else if literals_vec.len() > 1024 {
        update.huff_table = compress_literals(literals_vec, last_huff_table.as_ref(), &mut writer);
    } else {
        raw_literals(literals_vec, &mut writer);
    }

    // sequences section

    if codes.is_empty() {
        writer.write_bits(0u8, 8);
    } else {
        encode_seqnum(codes.len(), &mut writer);
        let mut ll_counts = [0usize; MAX_LITERAL_LENGTH_CODE as usize + 1];
        let mut ml_counts = [0usize; MAX_MATCH_LENGTH_CODE as usize + 1];
        let mut of_counts = [0usize; MAX_OFFSET_CODE as usize + 1];
        for seq in codes.iter() {
            ll_counts[seq.ll.code as usize] += 1;
            ml_counts[seq.ml.code as usize] += 1;
            of_counts[seq.of.code as usize] += 1;
        }

        let ll_mode = fse_tables.ll.choose(&ll_counts);
        let ml_mode = fse_tables.ml.choose(&ml_counts);
        let of_mode = fse_tables.of.choose(&of_counts);

        writer.write_bits(encode_fse_table_modes(ll_mode, ml_mode, of_mode), 8);

        encode_table(ll_mode, &fse_tables.ll, &mut writer);
        encode_table(of_mode, &fse_tables.of, &mut writer);
        encode_table(ml_mode, &fse_tables.ml, &mut writer);

        encode_sequences(
            codes,
            &mut writer,
            fse_tables.ll.table(ll_mode),
            fse_tables.ml.table(ml_mode),
            fse_tables.of.table(of_mode),
        );

        update.table_modes = Some([ll_mode, ml_mode, of_mode]);
    }
    writer.flush();
    update
}

/// Calls `code` with the codes of the literal length, the match length and the offset of each
/// sequence, as a block starting with `offset_hist` encodes them (for statistics like those of
/// the dictionary trainer)
#[cfg(feature = "dict_builder")]
pub(crate) fn for_each_code(
    sequences: &BlockSequences,
    mut offset_hist: [u32; 3],
    mut code: impl FnMut(u8, u8, u8),
) {
    for sequence in sequences.sequences() {
        let ll = sequence.literal_len;
        let codes = SequenceCodes::new(&crate::blocks::sequence_section::Sequence {
            ll,
            ml: sequence.match_len,
            of: encode_offset_value(sequence.offset, ll, &mut offset_hist),
        });
        code(codes.ll.code, codes.ml.code, codes.of.code);
    }
}

/// Max accuracy logs the format allows for the FSE tables of the sequence section
const LL_MAX_LOG: u8 = 9;
const ML_MAX_LOG: u8 = 9;
const OF_MAX_LOG: u8 = 8;

/// Find the offset value (one of the three repeat codes or `offset + 3`) that the decoder
/// resolves to `offset`, and update `offset_hist` exactly like the decoder will.
///
/// Whether an offset repeats depends on the data, so this is written with selects instead of
/// branches that would often be mispredicted.
#[inline(always)]
fn encode_offset_value(offset: u32, lit_len: u32, offset_hist: &mut [u32; 3]) -> u32 {
    let [first, second, third] = *offset_hist;
    let has_literals = lit_len > 0;
    // With zero literals the repeat codes are shifted by one, see RFC 8878 section 3.1.1.5
    let (candidate_1, candidate_2, candidate_3) = if has_literals {
        (first, second, third)
    } else {
        (second, third, first.wrapping_sub(1))
    };
    let repeat_code = if offset == candidate_1 {
        1
    } else if offset == candidate_2 {
        2
    } else if offset == candidate_3 {
        3
    } else {
        0
    };
    let offset_value = if repeat_code == 0 {
        offset + 3
    } else {
        repeat_code
    };

    // The offset always becomes the most recent one. The others move back, unless the offset
    // was already among them: then the ones before it move back.
    let unchanged = has_literals && repeat_code == 1;
    let keeps_third = (has_literals && repeat_code == 2) || (!has_literals && repeat_code == 1);
    let new_hist = [
        offset,
        if unchanged { second } else { first },
        if unchanged || keeps_third {
            third
        } else {
            second
        },
    ];
    #[cfg(debug_assertions)]
    {
        let mut decoder_hist = *offset_hist;
        let resolved = crate::decoding::sequence_execution::do_offset_history(
            offset_value,
            lit_len,
            &mut decoder_hist,
        );
        assert_eq!(resolved, offset);
        assert_eq!(decoder_hist, new_hist);
    }
    *offset_hist = new_hist;
    offset_value
}

/// How the table of a sequence stream is chosen (`Symbol_Compression_Mode`)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TableMode {
    Predefined,
    /// Every symbol is the same, the table is in [`StreamTables::scratch`]
    Rle(u8),
    /// A table built for this block, in [`StreamTables::scratch`]
    New,
    /// The table of the previous block
    Repeat,
}

/// Which table the repeat mode refers to
#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviousTable {
    /// No block with sequences yet in this frame
    None,
    Predefined,
    /// [`StreamTables::previous_table`]
    Custom,
}

/// The FSE tables of the three sequence streams
pub(crate) struct FseTables {
    pub(crate) ll: StreamTables,
    pub(crate) ml: StreamTables,
    pub(crate) of: StreamTables,
}

impl FseTables {
    pub(crate) fn new() -> Self {
        Self {
            ll: StreamTables::new(default_ll_table(), LL_MAX_LOG),
            ml: StreamTables::new(default_ml_table(), ML_MAX_LOG),
            of: StreamTables::new(default_of_table(), OF_MAX_LOG),
        }
    }

    /// Forget the tables of previous blocks, for a new frame
    pub(crate) fn reset(&mut self) {
        self.ll.previous = PreviousTable::None;
        self.ml.previous = PreviousTable::None;
        self.of.previous = PreviousTable::None;
    }
}

/// The tables of one sequence stream. New tables are built in place, so no allocations
/// are needed once the tables have reached their maximum size.
pub(crate) struct StreamTables {
    default: FSETable,
    previous: PreviousTable,
    previous_table: FSETable,
    /// Where new and RLE tables are built. Swapped with `previous_table` once a block using it is emitted.
    scratch: FSETable,
    /// For measuring the size of a table description
    description: Vec<u8>,
    max_log: u8,
}

impl StreamTables {
    fn new(default: FSETable, max_log: u8) -> Self {
        Self {
            default,
            previous: PreviousTable::None,
            previous_table: FSETable::empty(),
            scratch: FSETable::empty(),
            description: Vec::new(),
            max_log,
        }
    }

    fn previous(&self) -> Option<&FSETable> {
        match self.previous {
            PreviousTable::None => None,
            PreviousTable::Predefined => Some(&self.default),
            PreviousTable::Custom => Some(&self.previous_table),
        }
    }

    fn table(&self, mode: TableMode) -> &FSETable {
        match mode {
            TableMode::Predefined => &self.default,
            TableMode::Rle(_) | TableMode::New => &self.scratch,
            TableMode::Repeat => self.previous().unwrap(),
        }
    }

    /// A table later blocks can repeat, like a dictionary's
    pub(crate) fn set_previous(&mut self, table: FSETable) {
        self.previous_table = table;
        self.previous = PreviousTable::Custom;
    }

    /// The block that used `mode` is emitted, so later blocks can repeat its table
    fn commit(&mut self, mode: TableMode) {
        match mode {
            TableMode::Predefined => self.previous = PreviousTable::Predefined,
            TableMode::Rle(_) | TableMode::New => {
                core::mem::swap(&mut self.scratch, &mut self.previous_table);
                self.previous = PreviousTable::Custom;
            }
            TableMode::Repeat => {}
        }
    }

    /// Picks the cheapest way to encode the symbols in `counts` (indexed by symbol):
    /// RLE, the predefined table, the table of the previous block, or a new table built
    /// for this block (which costs the bits for its description on top).
    fn choose(&mut self, counts: &[usize]) -> TableMode {
        let mut used_symbols = counts
            .iter()
            .enumerate()
            .filter(|(_, count)| **count > 0)
            .map(|(symbol, _)| symbol as u8);
        let first_symbol = used_symbols.next().expect("at least one sequence");
        let single_symbol = used_symbols.next().is_none();

        let mut best = None;
        let mut consider = |mode: TableMode, cost: Option<usize>| {
            if let Some(cost) = cost {
                if best.is_none_or(|(_, best_cost)| cost < best_cost) {
                    best = Some((mode, cost));
                }
            }
        };

        if single_symbol {
            // The RLE byte is the only cost, encoding the symbols takes no bits at all
            consider(TableMode::Rle(first_symbol), Some(8 * COST_SCALE));
        } else {
            self.scratch.rebuild_from_counts(counts, self.max_log, true);
            self.description.clear();
            let mut description = BitWriter::from(&mut self.description);
            self.scratch.write_table(&mut description);
            let description_bits = description.index();
            let cost = estimate_cost(&self.scratch, counts)
                .map(|cost| cost + description_bits * COST_SCALE);
            consider(TableMode::New, cost);
        }
        consider(TableMode::Predefined, estimate_cost(&self.default, counts));
        if let Some(previous) = self.previous() {
            consider(TableMode::Repeat, estimate_cost(previous, counts));
        }

        let mode = best
            .expect("a new table or RLE can always encode the data")
            .0;
        if let TableMode::Rle(symbol) = mode {
            self.scratch.rebuild_rle(symbol);
        }
        mode
    }
}

/// Costs are estimated in fractions of a bit, this is how many make up a bit
const COST_SCALE: usize = 256;

/// Estimates how many bits (times [`COST_SCALE`]) `table` needs to encode the symbols in `counts`
/// (indexed by symbol), including the initial state. The extra bits of the codes are not included
/// since they do not depend on the table.
///
/// Returns `None` if `table` cannot encode one of the symbols.
fn estimate_cost(table: &FSETable, counts: &[usize]) -> Option<usize> {
    let acc_log = table.acc_log() as usize;
    let mut cost = acc_log * COST_SCALE;
    for (symbol, &count) in counts.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let probability = match table.symbol_probability(symbol as u8) {
            0 => return None,
            -1 => 1,
            probability => probability as u32,
        };
        // A symbol with probability p out of 2^acc_log takes about acc_log - log2(p) bits
        cost += count * (acc_log * COST_SCALE - log2_scaled(probability));
    }
    Some(cost)
}

/// Approximates `log2(x) * COST_SCALE` for `1 <= x < 2^23`, interpolating linearly between powers of two
fn log2_scaled(x: u32) -> usize {
    let int_part = x.ilog2();
    let frac_part = ((x << 8) >> int_part) - 256;
    int_part as usize * COST_SCALE + frac_part as usize * COST_SCALE / 256
}

fn encode_table(mode: TableMode, tables: &StreamTables, writer: &mut BitWriter<&mut Vec<u8>>) {
    match mode {
        TableMode::Predefined | TableMode::Repeat => {}
        TableMode::New => tables.scratch.write_table(writer),
        TableMode::Rle(symbol) => writer.write_bits(symbol, 8),
    }
}

fn encode_fse_table_modes(ll_mode: TableMode, ml_mode: TableMode, of_mode: TableMode) -> u8 {
    fn mode_to_bits(mode: TableMode) -> u8 {
        match mode {
            TableMode::Predefined => 0,
            TableMode::Rle(_) => 1,
            TableMode::New => 2,
            TableMode::Repeat => 3,
        }
    }
    mode_to_bits(ll_mode) << 6 | mode_to_bits(of_mode) << 4 | mode_to_bits(ml_mode) << 2
}

/// The code of a literal length, match length or offset value, and the extra bits that follow it
#[derive(Clone, Copy)]
struct Code {
    code: u8,
    num_extra_bits: u8,
    extra_bits: u32,
}

impl Code {
    #[inline(always)]
    fn new((code, extra_bits, num_extra_bits): (u8, u32, usize)) -> Self {
        Self {
            code,
            num_extra_bits: num_extra_bits as u8,
            extra_bits,
        }
    }
}

/// The codes of a sequence, computed once since they are needed for the statistics and the encoding
#[derive(Clone, Copy)]
struct SequenceCodes {
    ll: Code,
    ml: Code,
    of: Code,
}

impl SequenceCodes {
    #[inline(always)]
    fn new(sequence: &crate::blocks::sequence_section::Sequence) -> Self {
        Self {
            ll: Code::new(encode_literal_length(sequence.ll)),
            ml: Code::new(encode_match_len(sequence.ml)),
            of: Code::new(encode_offset(sequence.of)),
        }
    }

    /// Writes the extra bits. The writer may hold at most 33 bits before (at most 7 left over
    /// from the last flush and the state transitions), and holds at most 7 afterwards.
    #[inline(always)]
    fn write_extra_bits(&self, writer: &mut SliceBitWriter<'_>) {
        // The states take at most 26 bits and a literal length at most 16
        writer.add(self.ll.extra_bits as u64, self.ll.num_extra_bits as u32);
        writer.flush();
        // A match length takes at most 16, an offset at most 31
        writer.add(self.ml.extra_bits as u64, self.ml.num_extra_bits as u32);
        writer.add(self.of.extra_bits as u64, self.of.num_extra_bits as u32);
        writer.flush();
    }
}

fn encode_sequences(
    sequences: &[SequenceCodes],
    writer: &mut BitWriter<&mut Vec<u8>>,
    ll_table: &FSETable,
    ml_table: &FSETable,
    of_table: &FSETable,
) {
    writer.with_aligned_output(|output| {
        // A sequence takes at most 26 bits for the states and 63 extra bits, so 12 bytes are
        // enough for each, plus the final states, the end mark and the 8 bytes a flush writes
        let start = output.len();
        output.resize(start + sequences.len() * 12 + 32, 0);
        let mut writer = SliceBitWriter {
            buffer: &mut output[start..],
            pos: 0,
            container: 0,
            num_bits: 0,
        };

        // Encode backwards so the decoder reads the first sequence first.
        // The last sequence is represented by the initial states.
        let (last, rest) = sequences.split_last().unwrap();
        let mut ll_state = ll_table.initial_state(last.ll.code);
        let mut ml_state = ml_table.initial_state(last.ml.code);
        let mut of_state = of_table.initial_state(last.of.code);
        last.write_extra_bits(&mut writer);

        for sequence in rest.iter().rev() {
            let (of_bits, of_num_bits) = of_table.transition(&mut of_state, sequence.of.code);
            let (ml_bits, ml_num_bits) = ml_table.transition(&mut ml_state, sequence.ml.code);
            let (ll_bits, ll_num_bits) = ll_table.transition(&mut ll_state, sequence.ll.code);
            // At most 8 + 9 + 9 bits
            writer.add(of_bits as u64, of_num_bits);
            writer.add(ml_bits as u64, ml_num_bits);
            writer.add(ll_bits as u64, ll_num_bits);
            sequence.write_extra_bits(&mut writer);
        }

        // The final states and the end mark: at most 9 + 8 + 9 + 1 bits
        let final_state = |table: &FSETable, state: u32| {
            (
                (state - table.table_size as u32) as u64,
                table.acc_log() as u32,
            )
        };
        let (bits, num_bits) = final_state(ml_table, ml_state);
        writer.add(bits, num_bits);
        let (bits, num_bits) = final_state(of_table, of_state);
        writer.add(bits, num_bits);
        let (bits, num_bits) = final_state(ll_table, ll_state);
        writer.add(bits, num_bits);
        writer.add(1, 1);
        writer.flush();

        let len = writer.pos + (writer.num_bits > 0) as usize;
        output.truncate(start + len);
    });
}

/// Writes bits into a buffer without checking for room, which has to be there:
/// [`SliceBitWriter::flush`] always writes 8 bytes. At most 63 bits may be added between flushes.
struct SliceBitWriter<'a> {
    buffer: &'a mut [u8],
    /// Bytes written completely
    pos: usize,
    container: u64,
    num_bits: u32,
}

impl SliceBitWriter<'_> {
    /// `bits` must not have bits set above `num_bits`
    #[inline(always)]
    fn add(&mut self, bits: u64, num_bits: u32) {
        debug_assert!(self.num_bits + num_bits < 64);
        debug_assert!(num_bits == 64 || bits >> num_bits == 0);
        self.container |= bits << self.num_bits;
        self.num_bits += num_bits;
    }

    /// Writes all complete bytes, the remaining bits stay in the container
    #[inline(always)]
    fn flush(&mut self) {
        self.buffer[self.pos..self.pos + 8].copy_from_slice(&self.container.to_le_bytes());
        let bytes = self.num_bits / 8;
        self.pos += bytes as usize;
        // At most 7 bytes are complete since at most 63 bits are in the container
        self.container >>= bytes * 8;
        self.num_bits -= bytes * 8;
    }
}

fn encode_seqnum(seqnum: usize, writer: &mut BitWriter<impl AsMut<Vec<u8>>>) {
    const UPPER_LIMIT: usize = 0xFFFF + 0x7F00;
    match seqnum {
        1..=127 => writer.write_bits(seqnum as u32, 8),
        128..=0x7FFF => {
            let upper = ((seqnum >> 8) | 0x80) as u8;
            let lower = seqnum as u8;
            writer.write_bits(upper, 8);
            writer.write_bits(lower, 8);
        }
        0x8000..=UPPER_LIMIT => {
            let encode = seqnum - 0x7F00;
            let upper = (encode >> 8) as u8;
            let lower = encode as u8;
            writer.write_bits(255u8, 8);
            writer.write_bits(upper, 8);
            writer.write_bits(lower, 8);
        }
        _ => unreachable!(),
    }
}

/// Code, number of extra bits and extra bits of a literal length
#[inline(always)]
fn encode_literal_length(len: u32) -> (u8, u32, usize) {
    // Codes 0-24 cover up to 63, from there on every code covers a power of two
    if len < 64 {
        let (code, base, num_bits) = LL_SMALL_CODES[len as usize];
        (code, len - base, num_bits as usize)
    } else {
        debug_assert!(len < 131072);
        let num_bits = len.ilog2();
        (
            (num_bits + 19) as u8,
            len - (1 << num_bits),
            num_bits as usize,
        )
    }
}

/// `(code, base, num_bits)` of the literal lengths below 64
const LL_SMALL_CODES: [(u8, u32, u8); 64] = {
    let mut table = [(0, 0, 0); 64];
    let mut len = 0;
    while len < 64 {
        let (code, extra, num_bits) = encode_literal_length_reference(len as u32);
        table[len] = (code, len as u32 - extra, num_bits as u8);
        len += 1;
    }
    table
};

/// The literal length codes as listed by RFC 8878 section 3.1.1.3.2.1.1
const fn encode_literal_length_reference(len: u32) -> (u8, u32, usize) {
    match len {
        0..=15 => (len as u8, 0, 0),
        16..=17 => (16, len - 16, 1),
        18..=19 => (17, len - 18, 1),
        20..=21 => (18, len - 20, 1),
        22..=23 => (19, len - 22, 1),
        24..=27 => (20, len - 24, 2),
        28..=31 => (21, len - 28, 2),
        32..=39 => (22, len - 32, 3),
        40..=47 => (23, len - 40, 3),
        48..=63 => (24, len - 48, 4),
        64..=127 => (25, len - 64, 6),
        128..=255 => (26, len - 128, 7),
        256..=511 => (27, len - 256, 8),
        512..=1023 => (28, len - 512, 9),
        1024..=2047 => (29, len - 1024, 10),
        2048..=4095 => (30, len - 2048, 11),
        4096..=8191 => (31, len - 4096, 12),
        8192..=16383 => (32, len - 8192, 13),
        16384..=32767 => (33, len - 16384, 14),
        32768..=65535 => (34, len - 32768, 15),
        65536..=131071 => (35, len - 65536, 16),
        131072.. => unreachable!(),
    }
}

/// Code, number of extra bits and extra bits of a match length
#[inline(always)]
fn encode_match_len(len: u32) -> (u8, u32, usize) {
    debug_assert!(len >= 3);
    // Codes 0-42 cover up to 130, from there on every code covers a power of two
    let len_base = len - 3;
    if len_base < 128 {
        let (code, base, num_bits) = ML_SMALL_CODES[len_base as usize];
        (code, len - base, num_bits as usize)
    } else {
        debug_assert!(len < 131075);
        let num_bits = len_base.ilog2();
        (
            (num_bits + 36) as u8,
            len_base - (1 << num_bits),
            num_bits as usize,
        )
    }
}

/// `(code, base, num_bits)` of the match lengths 3 to 130
const ML_SMALL_CODES: [(u8, u32, u8); 128] = {
    let mut table = [(0, 0, 0); 128];
    let mut len_base = 0;
    while len_base < 128 {
        let len = len_base as u32 + 3;
        let (code, extra, num_bits) = encode_match_len_reference(len);
        table[len_base] = (code, len - extra, num_bits as u8);
        len_base += 1;
    }
    table
};

/// The match length codes as listed by RFC 8878 section 3.1.1.3.2.1.1
const fn encode_match_len_reference(len: u32) -> (u8, u32, usize) {
    match len {
        0..=2 => unreachable!(),
        3..=34 => (len as u8 - 3, 0, 0),
        35..=36 => (32, len - 35, 1),
        37..=38 => (33, len - 37, 1),
        39..=40 => (34, len - 39, 1),
        41..=42 => (35, len - 41, 1),
        43..=46 => (36, len - 43, 2),
        47..=50 => (37, len - 47, 2),
        51..=58 => (38, len - 51, 3),
        59..=66 => (39, len - 59, 3),
        67..=82 => (40, len - 67, 4),
        83..=98 => (41, len - 83, 4),
        99..=130 => (42, len - 99, 5),
        131..=258 => (43, len - 131, 7),
        259..=514 => (44, len - 259, 8),
        515..=1026 => (45, len - 515, 9),
        1027..=2050 => (46, len - 1027, 10),
        2051..=4098 => (47, len - 2051, 11),
        4099..=8194 => (48, len - 4099, 12),
        8195..=16386 => (49, len - 8195, 13),
        16387..=32770 => (50, len - 16387, 14),
        32771..=65538 => (51, len - 32771, 15),
        65539..=131074 => (52, len - 65539, 16),
        131075.. => unreachable!(),
    }
}

#[inline(always)]
fn encode_offset(len: u32) -> (u8, u32, usize) {
    let log = len.ilog2();
    let lower = len & ((1 << log) - 1);
    (log as u8, lower, log as usize)
}

fn rle_literals(literal: u8, num_literals: usize, writer: &mut BitWriter<&mut Vec<u8>>) {
    writer.write_bits(1u8, 2);
    writer.write_bits(0b11u8, 2);
    writer.write_bits(num_literals as u32, 20);
    writer.write_bits(literal, 8);
}

fn raw_literals(literals: &[u8], writer: &mut BitWriter<&mut Vec<u8>>) {
    writer.write_bits(0u8, 2);
    writer.write_bits(0b11u8, 2);
    writer.write_bits(literals.len() as u32, 20);
    writer.append_bytes(literals);
}

fn compress_literals(
    literals: &[u8],
    last_table: Option<&huff0_encoder::HuffmanTable>,
    writer: &mut BitWriter<&mut Vec<u8>>,
) -> Option<huff0_encoder::HuffmanTable> {
    let reset_idx = writer.index();

    let new_encoder_table = huff0_encoder::HuffmanTable::build_from_data(literals);

    let (encoder_table, new_table) = if let Some(_table) = last_table {
        if let Some(diff) = _table.can_encode(&new_encoder_table) {
            // TODO this is a very simple heuristic, maybe we should try to do better
            if diff > 5 {
                (&new_encoder_table, true)
            } else {
                (_table, false)
            }
        } else {
            (&new_encoder_table, true)
        }
    } else {
        (&new_encoder_table, true)
    };

    if new_table {
        writer.write_bits(2u8, 2); // compressed literals type
    } else {
        writer.write_bits(3u8, 2); // treeless compressed literals type
    }

    let (size_format, size_bits) = match literals.len() {
        0..6 => (0b00u8, 10),
        6..1024 => (0b01, 10),
        1024..16384 => (0b10, 14),
        16384..262144 => (0b11, 18),
        _ => unimplemented!("too many literals"),
    };

    writer.write_bits(size_format, 2);
    writer.write_bits(literals.len() as u32, size_bits);
    let size_index = writer.index();
    writer.write_bits(0u32, size_bits);
    let index_before = writer.index();
    let mut encoder = huff0_encoder::HuffmanEncoder::new(encoder_table, writer);
    if size_format == 0 {
        encoder.encode(literals, new_table)
    } else {
        encoder.encode4x(literals, new_table)
    };
    let encoded_len = (writer.index() - index_before) / 8;
    writer.change_bits(size_index, encoded_len as u64, size_bits);
    let total_len = (writer.index() - reset_idx) / 8;

    // If encoded len is bigger than the raw literals we are better off just writing the raw literals here
    if total_len >= literals.len() {
        writer.reset_to(reset_idx);
        raw_literals(literals, writer);
        None
    } else if new_table {
        Some(new_encoder_table)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoding::sequence_execution::do_offset_history;

    #[test]
    fn length_codes_match_the_reference() {
        for len in 0..131072 {
            assert_eq!(
                encode_literal_length(len),
                encode_literal_length_reference(len),
                "literal length {}",
                len
            );
        }
        for len in 3..131075 {
            assert_eq!(
                encode_match_len(len),
                encode_match_len_reference(len),
                "match length {}",
                len
            );
        }
    }

    #[test]
    fn offset_values_resolve_to_the_original_offsets() {
        // Few distinct offsets so all repeat codes, with and without literals, get used
        let mut encoder_hist = [1, 4, 8];
        let mut decoder_hist = [1, 4, 8];
        let mut used = [[false; 4]; 2];
        let mut state = 0x1234_5678u32;
        for _ in 0..1000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let offset = 1 + state % 6;
            let lit_len = (state >> 8) % 2;
            let value = encode_offset_value(offset, lit_len, &mut encoder_hist);
            used[lit_len as usize][value.min(4) as usize - 1] = true;
            assert_eq!(do_offset_history(value, lit_len, &mut decoder_hist), offset);
            assert_eq!(encoder_hist, decoder_hist);
        }
        assert_eq!(used, [[true; 4]; 2], "not all offset values were used");
    }

    #[test]
    fn single_symbol_streams_use_rle() {
        let mut tables = FseTables::new();
        let mut counts = [0usize; 36];
        counts[0] = 1000;
        assert_eq!(tables.ll.choose(&counts), TableMode::Rle(0));
    }

    #[test]
    fn few_sequences_use_the_predefined_table() {
        let mut tables = FseTables::new();
        let mut counts = [0usize; 36];
        counts[3] = 1;
        counts[7] = 2;
        assert_eq!(tables.ll.choose(&counts), TableMode::Predefined);
    }

    #[test]
    fn previous_table_is_repeated_if_it_fits() {
        let mut tables = FseTables::new();
        let mut counts = [0usize; 36];
        counts[0] = 500;
        counts[1] = 300;
        counts[20] = 200;
        assert_eq!(tables.ll.choose(&counts), TableMode::New);
        tables.ll.commit(TableMode::New);
        assert_eq!(tables.ll.choose(&counts), TableMode::Repeat);

        // A symbol the previous table can't encode rules it out
        counts[30] = 1;
        assert_ne!(tables.ll.choose(&counts), TableMode::Repeat);

        // Without committing, the previous table stays what it was
        counts[30] = 0;
        assert_eq!(tables.ll.choose(&counts), TableMode::Repeat);

        tables.reset();
        assert_ne!(tables.ll.choose(&counts), TableMode::Repeat);
    }
}

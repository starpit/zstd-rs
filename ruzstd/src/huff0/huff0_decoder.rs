// Parts of this file follow libzstd's lib/decompress/huf_decompress.c.
// libzstd: Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved. Used under its
// BSD license, in LICENSE-zstd (libzstd is also available under the GPLv2).

//! Utilities for decoding Huff0 encoded huffman data.

use crate::bit_io::BitReaderReversed;
use crate::decoding::errors::HuffmanTableError;
use crate::fse::{FSEDecoder, FSETable};
use alloc::vec::Vec;

/// The Zstandard specification limits the maximum length of a code to 11 bits.
pub(crate) const MAX_MAX_NUM_BITS: u8 = 11;

/// The tables are indexed by this many bits whatever the longest code, like libzstd's
/// (`HUF_DECODER_FAST_TABLELOG`): a code of `n` bits fills `1 << (TABLE_LOG - n)` entries. The
/// fast loops then index with a constant shift, which saves a register.
const TABLE_LOG: u8 = MAX_MAX_NUM_BITS;

/// Decodes one symbol at a time by keeping the next [`HuffmanTable::table_bits`] bits as state.
///
/// The decoder uses [`HuffmanTable::decode_stream`] and [`HuffmanTable::decode_4_streams`]
/// instead; this is kept as a simple reference to test them against.
#[cfg(any(test, feature = "fuzz_exports"))]
pub struct HuffmanDecoder<'table> {
    table: &'table HuffmanTable,
    /// State is used to index into the table.
    pub state: u64,
}

#[cfg(any(test, feature = "fuzz_exports"))]
impl<'t> HuffmanDecoder<'t> {
    /// Create a new decoder with the provided table
    pub fn new(table: &'t HuffmanTable) -> HuffmanDecoder<'t> {
        HuffmanDecoder { table, state: 0 }
    }

    /// Decode the symbol the internal state (cursor) is pointed at and return the
    /// decoded literal.
    pub fn decode_symbol(&mut self) -> u8 {
        self.table.decode[self.state as usize].symbol
    }

    /// Initialize internal state and prepare to decode data. Then, `decode_symbol` can be called
    /// to read the byte the internal cursor is pointing at, and `next_state` can be called to advance
    /// the cursor until the max number of bits has been read.
    pub fn init_state(&mut self, br: &mut BitReaderReversed<'_>) -> u8 {
        let num_bits = self.table.table_bits();
        let new_bits = br.get_bits(num_bits);
        self.state = new_bits;
        num_bits
    }

    /// Advance the internal cursor to the next symbol. After this, you can call `decode_symbol`
    /// to read from the new position.
    pub fn next_state(&mut self, br: &mut BitReaderReversed<'_>) -> u8 {
        // self.state stores a small section, or a window of the bit stream. The table can be indexed via this state,
        // telling you how many bits identify the current symbol.
        let num_bits = self.table.decode[self.state as usize].num_bits;
        // New bits are read from the stream
        let new_bits = br.get_bits(num_bits);
        // Shift and mask out the bits that identify the current symbol
        self.state <<= num_bits;
        self.state &= self.table.decode.len() as u64 - 1;
        // The new bits are appended at the end of the current state.
        self.state |= new_bits;
        num_bits
    }
}

/// A Huffman decoding table contains a list of Huffman prefix codes and their associated values
pub struct HuffmanTable {
    decode: Vec<Entry>,
    /// The same table with up to two symbols per entry (like `HUF_DEltX2` in libzstd), see
    /// [`HuffmanTable::build_double_table`]
    decode2: Vec<DoubleEntry>,
    /// Whether decoding with `decode2` is expected to be faster
    use_double: bool,
    /// Whether enough lookups would decode two symbols for `decode2` to be worth building, see
    /// [`HuffmanTable::prepare`]
    prefers_double: bool,
    /// The weight of a symbol is the number of occurences in a table.
    /// This value is used in constructing a binary tree referred to as
    /// a Huffman tree. Once this tree is constructed, it can be used to build the
    /// lookup table
    weights: Vec<u8>,
    /// The maximum size in bits a prefix code in the encoded data can be.
    /// This value is used so that the decoder knows how many bits
    /// to read from the bitstream before checking the table. This
    /// value must be 11 or lower.
    pub max_num_bits: u8,
    /// The number of symbols with a code of each length
    bit_ranks: [u32; MAX_MAX_NUM_BITS as usize + 1],
    /// In some cases, the list of weights is compressed using FSE compression.
    fse_table: FSETable,
}

impl HuffmanTable {
    /// Create a new, empty table.
    pub fn new() -> HuffmanTable {
        HuffmanTable {
            decode: Vec::new(),
            decode2: Vec::new(),
            use_double: false,
            prefers_double: false,

            weights: Vec::with_capacity(256),
            max_num_bits: 0,
            bit_ranks: [0; MAX_MAX_NUM_BITS as usize + 1],
            fse_table: FSETable::new(255),
        }
    }

    /// Completely empty the table then repopulate as a replica
    /// of `other`.
    pub fn reinit_from(&mut self, other: &Self) {
        self.reset();
        self.decode.extend_from_slice(&other.decode);
        self.decode2.extend_from_slice(&other.decode2);
        self.use_double = other.use_double;
        self.prefers_double = other.prefers_double;
        self.weights.extend_from_slice(&other.weights);
        self.max_num_bits = other.max_num_bits;
        self.bit_ranks = other.bit_ranks;
        self.fse_table.reinit_from(&other.fse_table);
    }

    /// How many bits index the table: TABLE_LOG, or 0 without a table
    #[cfg(any(test, feature = "fuzz_exports"))]
    pub(crate) fn table_bits(&self) -> u8 {
        if self.decode.is_empty() {
            0
        } else {
            TABLE_LOG
        }
    }

    /// Completely empty the table of all data.
    pub fn reset(&mut self) {
        self.decode.clear();
        self.decode2.clear();
        self.use_double = false;
        self.prefers_double = false;
        self.weights.clear();
        self.max_num_bits = 0;
        self.bit_ranks = [0; MAX_MAX_NUM_BITS as usize + 1];
        self.fse_table.reset();
    }

    /// Decode the symbol at the front of `br` and consume its bits.
    ///
    /// The next TABLE_LOG bits of the stream are exactly the state `HuffmanDecoder` keeps,
    /// so they can index the table directly. `br` must have TABLE_LOG bits available
    /// (see [`BitReaderReversed::ensure_bits`]).
    #[inline(always)]
    fn decode_symbol_from(&self, br: &mut BitReaderReversed<'_>) -> u8 {
        let entry = self.decode[br.peek_bits(TABLE_LOG) as usize];
        br.consume(entry.num_bits);
        entry.symbol
    }

    /// Decode exactly `out.len()` symbols from `br` into `out`, one symbol per lookup.
    fn decode_stream_single(&self, br: &mut BitReaderReversed<'_>, out: &mut [u8]) {
        for byte in out {
            br.ensure_bits(TABLE_LOG);
            *byte = self.decode_symbol_from(br);
        }
    }

    /// How many entries of the table with two symbols per entry would decode two symbols.
    ///
    /// Every index is equally likely to be looked up (for codes that fit the data), so this
    /// share of the entries is the share of lookups that would decode two symbols. A code of
    /// `n1` bits covers `1 << (max_bits - n1)` entries, in which the codes of at most
    /// `max_bits - n1` bits fit after it.
    fn double_share(&self) -> usize {
        let max_bits = TABLE_LOG as usize;
        let mut doubles = 0;
        for n1 in 1..=max_bits {
            let left = max_bits - n1;
            let fitting: usize = (1..=left)
                .map(|n2| self.bit_ranks[n2] as usize * (1 << (left - n2)))
                .sum();
            doubles += self.bit_ranks[n1] as usize * fitting;
        }
        doubles
    }

    /// Builds `decode2` from `decode`: an entry decodes the symbol of `decode` at its index and,
    /// if the next code fits in the bits that are left of the index, that symbol too. The bits
    /// consumed are the same as decoding the symbols one at a time.
    fn build_double_table(&mut self) {
        let max_bits = TABLE_LOG;
        let mask = self.decode.len() - 1;
        let decode = &self.decode;
        self.decode2.clear();
        self.decode2
            .extend(decode.iter().enumerate().map(|(idx, first)| {
                let second = decode[(idx << first.num_bits) & mask];
                if first.num_bits + second.num_bits <= max_bits {
                    DoubleEntry {
                        symbols: [first.symbol, second.symbol],
                        num_bits: first.num_bits + second.num_bits,
                        length: 2,
                    }
                } else {
                    DoubleEntry {
                        symbols: [first.symbol, 0],
                        num_bits: first.num_bits,
                        length: 1,
                    }
                }
            }));
        self.use_double = true;
    }

    /// Chooses the table with one or two symbols per entry, regardless of which is expected to
    /// be faster. Checks that the predicted share of entries with two symbols is right.
    #[cfg(any(test, feature = "fuzz_exports"))]
    pub fn force_double(&mut self, double: bool) {
        if self.decode2.is_empty() {
            self.build_double_table();
        }
        let doubles = self.decode2.iter().filter(|e| e.length == 2).count();
        assert_eq!(doubles, self.double_share());
        self.use_double = double;
    }

    /// Decode `out.len()` symbols from the four streams into the four segments of `out`, like the
    /// literals section splits it: `out.len().div_ceil(4)` bytes for each of the first three
    /// streams and the rest for the fourth, with whichever table is expected to be faster.
    ///
    /// Panics if the fourth segment would be negative (`out.len()` is 1, 2 or 5).
    pub(crate) fn decode_4_streams(&self, brs: &mut [BitReaderReversed<'_>; 4], out: &mut [u8]) {
        #[cfg(all(feature = "std", target_arch = "x86_64", not(target_feature = "bmi2")))]
        if crate::cpu::has_bmi2() {
            #[target_feature(enable = "bmi1,bmi2,lzcnt")]
            fn decode_4_streams_bmi2(
                table: &HuffmanTable,
                brs: &mut [BitReaderReversed<'_>; 4],
                out: &mut [u8],
            ) {
                table.decode_4_streams_inlined(brs, out);
            }
            // SAFETY: the CPU has the features the function is compiled for
            return unsafe { decode_4_streams_bmi2(self, brs, out) };
        }
        self.decode_4_streams_inlined(brs, out);
    }

    /// [`HuffmanTable::decode_4_streams`], inlined into the variants for different CPU features
    #[inline(always)]
    fn decode_4_streams_inlined(&self, brs: &mut [BitReaderReversed<'_>; 4], out: &mut [u8]) {
        let segment = out.len().div_ceil(4);
        assert!(3 * segment <= out.len());
        if self.use_double {
            let (out0, rest) = out.split_at_mut(segment);
            let (out1, rest) = rest.split_at_mut(segment);
            let (out2, out3) = rest.split_at_mut(segment);
            self.decode_4_streams_double(brs, [out0, out1, out2, out3]);
        } else {
            self.decode_4_streams_single(brs, out, segment);
        }
    }

    /// Chooses the table to decode `symbols` symbols with: the table with two symbols per entry
    /// if enough lookups would decode two symbols and there are enough symbols to pay for
    /// building it (like libzstd, which weighs the cost of building its tables by the size of
    /// the literals).
    pub(crate) fn prepare(&mut self, symbols: usize) {
        if self.prefers_double && !self.use_double && symbols >= MIN_SYMBOLS_FOR_DOUBLE_TABLE {
            self.build_double_table();
        }
    }

    /// Decode exactly `out.len()` symbols from `br` into `out`, with whichever table is expected
    /// to be faster.
    pub(crate) fn decode_stream(&self, br: &mut BitReaderReversed<'_>, out: &mut [u8]) {
        if self.use_double {
            self.decode_stream_double(br, out);
        } else {
            self.decode_stream_single(br, out);
        }
    }

    /// Like [`HuffmanTable::decode_stream_single`], with up to two symbols per lookup
    fn decode_stream_double(&self, br: &mut BitReaderReversed<'_>, out: &mut [u8]) {
        let table = self.decode2.as_slice();
        let mut pos = 0;
        // Each lookup writes two bytes, the second one is overwritten later if only one symbol
        // was decoded
        while out.len() - pos >= 2 {
            br.ensure_bits(TABLE_LOG);
            let entry = table[br.peek_bits(TABLE_LOG) as usize];
            br.consume(entry.num_bits);
            out[pos..pos + 2].copy_from_slice(&entry.symbols);
            pos += entry.length as usize;
        }
        if pos < out.len() {
            br.ensure_bits(TABLE_LOG);
            out[pos] = self.decode_symbol_from(br);
        }
    }

    /// [`HuffmanTable::decode_4_streams`] with up to two symbols per lookup (like
    /// `HUF_decompress4X2` in libzstd), into the four segments of the output. The streams advance at different speeds, so each
    /// stream's room is checked before a run of iterations; each stream finishes on its own.
    #[inline(always)]
    fn decode_4_streams_double(&self, brs: &mut [BitReaderReversed<'_>; 4], outs: [&mut [u8]; 4]) {
        const LOOKUPS_PER_REFILL: usize = 56 / MAX_MAX_NUM_BITS as usize;
        const MAX_BYTES_PER_REFILL: usize = 2 * LOOKUPS_PER_REFILL;
        let table = self.decode2.as_slice();
        // The symbols are looked up by TABLE_LOG bits, which can't index past the table
        assert_eq!(table.len(), 1 << TABLE_LOG);
        let words = DoubleEntry::as_u32s(table);
        const SHIFT: u32 = 64 - TABLE_LOG as u32;
        let [out0, out1, out2, out3] = outs;
        // How many bytes of each output are decoded
        let mut done = [0; 4];

        if let Some(mut fast) = FastStreams::new(brs) {
            let lens = [out0.len(), out1.len(), out2.len(), out3.len()];
            let mut ops = [
                out0.as_mut_ptr(),
                out1.as_mut_ptr(),
                out2.as_mut_ptr(),
                out3.as_mut_ptr(),
            ];
            loop {
                // An iteration advances each output by at most MAX_BYTES_PER_REFILL bytes, and
                // writes at most that far (two bytes at a time)
                let mut iterations = fast.refills_left();
                for stream in 0..4 {
                    iterations =
                        iterations.min((lens[stream] - done[stream]) / MAX_BYTES_PER_REFILL);
                }
                if iterations == 0 {
                    break;
                }
                // Locals, so that per stream only the source pointer, the bits and the output
                // pointer are live in the loop
                let [mut ip0, mut ip1, mut ip2, mut ip3] = fast.ip;
                let [mut bits0, mut bits1, mut bits2, mut bits3] = fast.bits;
                let [mut op0, mut op1, mut op2, mut op3] = ops;
                macro_rules! lookup {
                    ($bits:ident, $op:ident) => {
                        // SAFETY: shifting a u64 right by 64 - TABLE_LOG leaves a value below
                        // 1 << TABLE_LOG, the length of the table (asserted above)
                        let entry = u32::from_le(unsafe {
                            *words.get_unchecked(($bits >> SHIFT) as usize)
                        });
                        // SAFETY: before the iteration the output had room for
                        // MAX_BYTES_PER_REFILL bytes; LOOKUPS_PER_REFILL lookups advance by at
                        // most 2 each and write 2 bytes, so they stay within it
                        unsafe {
                            core::ptr::write_unaligned(
                                $op.cast::<[u8; 2]>(),
                                (entry as u16).to_le_bytes(),
                            );
                        }
                        // The number of bits, and the number of symbols times 256: a shift
                        // only uses the low 6 bits, so one value serves both
                        let rest = entry >> 16;
                        $bits = $bits.wrapping_shl(rest);
                        // SAFETY: see above
                        $op = unsafe { $op.add((rest >> 8) as usize) };
                    };
                }
                while iterations > 0 {
                    for _ in 0..LOOKUPS_PER_REFILL {
                        lookup!(bits0, op0);
                    }
                    for _ in 0..LOOKUPS_PER_REFILL {
                        lookup!(bits1, op1);
                    }
                    for _ in 0..LOOKUPS_PER_REFILL {
                        lookup!(bits2, op2);
                    }
                    for _ in 0..LOOKUPS_PER_REFILL {
                        lookup!(bits3, op3);
                    }
                    // SAFETY: at most `refills_left` refills
                    unsafe {
                        refill(&mut ip0, &mut bits0);
                        refill(&mut ip1, &mut bits1);
                        refill(&mut ip2, &mut bits2);
                        refill(&mut ip3, &mut bits3);
                    }
                    iterations -= 1;
                }
                fast.ip = [ip0, ip1, ip2, ip3];
                fast.bits = [bits0, bits1, bits2, bits3];
                let new_ops = [op0, op1, op2, op3];
                for stream in 0..4 {
                    done[stream] += new_ops[stream] as usize - ops[stream] as usize;
                }
                ops = new_ops;
            }
            fast.finish(brs);
        }

        self.decode_stream_double(&mut brs[0], &mut out0[done[0]..]);
        self.decode_stream_double(&mut brs[1], &mut out1[done[1]..]);
        self.decode_stream_double(&mut brs[2], &mut out2[done[2]..]);
        self.decode_stream_double(&mut brs[3], &mut out3[done[3]..]);
    }

    /// [`HuffmanTable::decode_4_streams`] with one symbol per lookup (like `HUF_decompress4X1`
    /// in libzstd). `segment` is the size of the first three segments of `out`, at most a
    /// third of it.
    ///
    /// The four streams are independent, so decoding them in one loop lets the CPU overlap them.
    /// After a refill at least 56 bits are available, enough for 5 symbols of at most
    /// [`MAX_MAX_NUM_BITS`] bits per stream before the next refill (like libzstd).
    #[inline(always)]
    fn decode_4_streams_single(
        &self,
        brs: &mut [BitReaderReversed<'_>; 4],
        out: &mut [u8],
        segment: usize,
    ) {
        const SYMBOLS_PER_REFILL: usize = 56 / MAX_MAX_NUM_BITS as usize;
        const SHIFT: u32 = 64 - TABLE_LOG as u32;
        let table = self.decode.as_slice();
        // The symbols are looked up by TABLE_LOG bits, which can't index past the table
        assert_eq!(table.len(), 1 << TABLE_LOG);
        let words = Entry::as_u16s(table);
        assert!(3 * segment <= out.len());
        // The fourth segment is the shortest
        let common = out.len() - 3 * segment;

        // Between refills each stream's bits stay left aligned in a register: the next symbol
        // is indexed by the top TABLE_LOG bits and its code is shifted out. Like the fast loop
        // of the reference implementation this keeps the chain from one symbol to the next short.
        let base = out.as_mut_ptr();
        let mut i = 0;
        if let Some(mut fast) = FastStreams::new(brs) {
            loop {
                let iterations = fast.refills_left().min((common - i) / SYMBOLS_PER_REFILL);
                if iterations == 0 {
                    break;
                }
                // Locals, so that per stream only the source pointer and the bits are live in
                // the loop; the four outputs are written through one pointer
                let [mut ip0, mut ip1, mut ip2, mut ip3] = fast.ip;
                let [mut bits0, mut bits1, mut bits2, mut bits3] = fast.bits;
                // SAFETY: i is at most `common`, which is at most the length of `out`
                let mut op = unsafe { base.add(i) };
                // SAFETY: i + iterations * SYMBOLS_PER_REFILL is at most `common`
                let end = unsafe { op.add(iterations * SYMBOLS_PER_REFILL) };
                macro_rules! decode_symbol {
                    ($bits:ident, $offset:expr) => {
                        // SAFETY: shifting a u64 right by 64 - TABLE_LOG leaves a value below
                        // 1 << TABLE_LOG, the length of the table (asserted above)
                        let entry = unsafe { *words.get_unchecked(($bits >> SHIFT) as usize) };
                        let [num_bits, symbol] = entry.to_ne_bytes();
                        // At most 11, so wrapping is the same (and needs no masking)
                        $bits = $bits.wrapping_shl(u32::from(num_bits));
                        // SAFETY: stream s writes at s * segment + i + j with j below
                        // `iterations * SYMBOLS_PER_REFILL` and i + j below `common`, which is
                        // at most `segment` and `out.len() - 3 * segment`
                        unsafe { op.add($offset).write(symbol) };
                    };
                }
                while op != end {
                    for j in 0..SYMBOLS_PER_REFILL {
                        decode_symbol!(bits0, j);
                        decode_symbol!(bits1, segment + j);
                        decode_symbol!(bits2, 2 * segment + j);
                        decode_symbol!(bits3, 3 * segment + j);
                    }
                    // SAFETY: at most `refills_left` refills, and `op` stays at most `end`
                    unsafe {
                        refill(&mut ip0, &mut bits0);
                        refill(&mut ip1, &mut bits1);
                        refill(&mut ip2, &mut bits2);
                        refill(&mut ip3, &mut bits3);
                        op = op.add(SYMBOLS_PER_REFILL);
                    }
                }
                fast.ip = [ip0, ip1, ip2, ip3];
                fast.bits = [bits0, bits1, bits2, bits3];
                i += iterations * SYMBOLS_PER_REFILL;
            }
            fast.finish(brs);
        }

        let (out0, rest) = out.split_at_mut(segment);
        let (out1, rest) = rest.split_at_mut(segment);
        let (out2, out3) = rest.split_at_mut(segment);
        self.decode_stream_single(&mut brs[0], &mut out0[i..]);
        self.decode_stream_single(&mut brs[1], &mut out1[i..]);
        self.decode_stream_single(&mut brs[2], &mut out2[i..]);
        self.decode_stream_single(&mut brs[3], &mut out3[i..]);
    }

    /// Read from `source` and decode the input, populating the huffman decoding table.
    ///
    /// Returns the number of bytes read.
    ///
    /// If this fails the table is left empty (`max_num_bits == 0`), so a later treeless
    /// literals section can't use a half built table.
    pub fn build_decoder(&mut self, source: &[u8]) -> Result<u32, HuffmanTableError> {
        // `decode` is completely overwritten, keeping its length saves filling it twice
        self.decode2.clear();
        self.use_double = false;

        let result = self
            .read_weights(source)
            .and_then(|bytes_used| self.build_table_from_weights().map(|()| bytes_used));
        if result.is_err() {
            self.reset();
        }
        result
    }

    /// Read weights from the provided source.
    ///
    /// The huffman table is represented in the input data as a list of weights.
    /// After the header, weights are read, then a Huffman decoding table
    /// can be constructed using that list of weights.
    ///
    /// Returns the number of bytes read.
    fn read_weights(&mut self, source: &[u8]) -> Result<u32, HuffmanTableError> {
        use HuffmanTableError as err;

        if source.is_empty() {
            return Err(err::SourceIsEmpty);
        }
        let header = source[0];
        let mut bits_read = 8;

        match header {
            // If the header byte is less than 128, the series of weights
            // is compressed using two interleaved FSE streams that share
            // a distribution table.
            0..=127 => {
                let fse_stream = &source[1..];
                if header as usize > fse_stream.len() {
                    return Err(err::NotEnoughBytesForWeights {
                        got_bytes: fse_stream.len(),
                        expected_bytes: header,
                    });
                }
                //fse decompress weights
                let bytes_used_by_fse_header = self.fse_table.build_decoder(fse_stream, 6)?;

                if bytes_used_by_fse_header > header as usize {
                    return Err(err::FSETableUsedTooManyBytes {
                        used: bytes_used_by_fse_header,
                        available_bytes: header,
                    });
                }

                vprintln!(
                    "Building fse table for huffman weights used: {}",
                    bytes_used_by_fse_header
                );
                // Huffman headers are compressed using two interleaved
                // FSE bitstreams, where the first state (decoder) handles
                // even symbols, and the second handles odd symbols.
                let mut dec1 = FSEDecoder::new(&self.fse_table);
                let mut dec2 = FSEDecoder::new(&self.fse_table);

                let compressed_start = bytes_used_by_fse_header;
                let compressed_length = header as usize - bytes_used_by_fse_header;

                let compressed_weights = &fse_stream[compressed_start..];
                if compressed_weights.len() < compressed_length {
                    return Err(err::NotEnoughBytesToDecompressWeights {
                        have: compressed_weights.len(),
                        need: compressed_length,
                    });
                }
                let compressed_weights = &compressed_weights[..compressed_length];
                let mut br = BitReaderReversed::new(compressed_weights);

                bits_read += (bytes_used_by_fse_header + compressed_length) * 8;

                //skip the 0 padding at the end of the last byte of the bit stream and throw away the first 1 found
                let mut skipped_bits = 0;
                loop {
                    let val = br.get_bits(1);
                    skipped_bits += 1;
                    if val == 1 || skipped_bits > 8 {
                        break;
                    }
                }
                if skipped_bits > 8 {
                    //if more than 7 bits are 0, this is not the correct end of the bitstream. Either a bug or corrupted data
                    return Err(err::ExtraPadding { skipped_bits });
                }

                dec1.init_state(&mut br)?;
                dec2.init_state(&mut br)?;

                self.weights.clear();

                // The two decoders take turns decoding a single symbol and updating their state.
                loop {
                    let w = dec1.decode_symbol();
                    self.weights.push(w);
                    dec1.update_state(&mut br);

                    if br.bits_remaining() <= -1 {
                        //collect final states
                        self.weights.push(dec2.decode_symbol());
                        break;
                    }

                    let w = dec2.decode_symbol();
                    self.weights.push(w);
                    dec2.update_state(&mut br);

                    if br.bits_remaining() <= -1 {
                        //collect final states
                        self.weights.push(dec1.decode_symbol());
                        break;
                    }
                    //maximum number of weights is 255 because we use u8 symbols and the last weight is inferred from the sum of all others
                    if self.weights.len() > 255 {
                        return Err(err::TooManyWeights {
                            got: self.weights.len(),
                        });
                    }
                }
            }
            // If the header byte is greater than or equal to 128,
            // weights are directly represented, where each weight is
            // encoded directly as a 4 bit field. The weights will
            // always be encoded with full bytes, meaning if there's
            // an odd number of weights, the last weight will still
            // occupy a full byte.
            _ => {
                // weights are directly encoded
                let weights_raw = &source[1..];
                let num_weights = header - 127;
                self.weights.resize(num_weights as usize, 0);

                let bytes_needed = if num_weights.is_multiple_of(2) {
                    num_weights as usize / 2
                } else {
                    (num_weights as usize / 2) + 1
                };

                if weights_raw.len() < bytes_needed {
                    return Err(err::NotEnoughBytesInSource {
                        got: weights_raw.len(),
                        need: bytes_needed,
                    });
                }

                for idx in 0..num_weights {
                    if idx % 2 == 0 {
                        self.weights[idx as usize] = weights_raw[idx as usize / 2] >> 4;
                    } else {
                        self.weights[idx as usize] = weights_raw[idx as usize / 2] & 0xF;
                    }
                    bits_read += 4;
                }
            }
        }

        let bytes_read = if bits_read % 8 == 0 {
            bits_read / 8
        } else {
            (bits_read / 8) + 1
        };
        Ok(bytes_read as u32)
    }

    /// Once the weights have been read from the data, you can decode the weights
    /// into a table, and use that table to decode the actual compressed data.
    ///
    /// This function populates the rest of the table from the series of weights.
    /// The weight of every symbol of the table, including the last one (which a table description
    /// leaves out), or `None` without a table. For building the same table for the encoder.
    pub(crate) fn all_weights(&self) -> Option<Vec<usize>> {
        let sum: u32 = self.weights.iter().map(|&w| (1u32 << w) >> 1).sum();
        if sum == 0 || self.decode.is_empty() {
            return None;
        }
        let left_over = (1 << highest_bit_set(sum)) - sum;
        let mut weights: Vec<usize> = self.weights.iter().map(|&w| usize::from(w)).collect();
        weights.push(highest_bit_set(left_over) as usize);
        Some(weights)
    }

    fn build_table_from_weights(&mut self) -> Result<(), HuffmanTableError> {
        use HuffmanTableError as err;

        // The number of symbols of each weight
        let mut weight_ranks = [0u32; MAX_MAX_NUM_BITS as usize + 1];
        let mut weight_sum: u32 = 0;
        for &w in &self.weights {
            if w > MAX_MAX_NUM_BITS {
                return Err(err::WeightBiggerThanMaxNumBits { got: w });
            }
            weight_ranks[w as usize] += 1;
            weight_sum += (1 << w) >> 1;
        }

        if weight_sum == 0 {
            return Err(err::MissingWeights);
        }

        let max_bits = highest_bit_set(weight_sum) as u8;
        let left_over = (1 << max_bits) - weight_sum;

        //left_over must be power of two
        if !left_over.is_power_of_two() {
            return Err(err::LeftoverIsNotAPowerOf2 { got: left_over });
        }

        // The weight of the last symbol, which isn't stored. At most max_bits.
        let last_weight = highest_bit_set(left_over) as u8;

        if max_bits > MAX_MAX_NUM_BITS {
            return Err(err::MaxBitsTooHigh { got: max_bits });
        }
        self.max_num_bits = max_bits;
        weight_ranks[last_weight as usize] += 1;

        // A symbol of weight w > 0 has a code of max_bits + 1 - w bits, which covers
        // 2^(w - 1 + TABLE_LOG - max_bits) entries of the table
        self.bit_ranks = [0; MAX_MAX_NUM_BITS as usize + 1];
        self.bit_ranks[0] = weight_ranks[0];
        for bits in 1..=max_bits {
            self.bit_ranks[bits as usize] = weight_ranks[(max_bits + 1 - bits) as usize];
        }

        // Every entry is written below, the old ones can stay
        self.decode.resize(
            1 << TABLE_LOG,
            Entry {
                symbol: 0,
                num_bits: 0,
            },
        );

        // Where the codes of each length start, the longest first
        let mut rank_indexes = [0usize; MAX_MAX_NUM_BITS as usize + 1];
        for bits in (1..=max_bits as usize).rev() {
            rank_indexes[bits - 1] = rank_indexes[bits]
                + ((self.bit_ranks[bits] as usize) << (TABLE_LOG as usize - bits));
        }

        assert!(
            rank_indexes[0] == self.decode.len(),
            "rank_idx[0]: {} should be: {}",
            rank_indexes[0],
            self.decode.len()
        );

        // Written as u16s, with stores as wide as the range of a symbol (like libzstd)
        let decode = Entry::as_u16s_mut(&mut self.decode);
        let weights = self.weights.iter().chain(core::iter::once(&last_weight));
        for (symbol, &weight) in weights.enumerate() {
            if weight != 0 {
                let bits = max_bits + 1 - weight;
                let len = 1 << (TABLE_LOG - bits);
                let base_idx = rank_indexes[bits as usize];
                rank_indexes[bits as usize] += len;
                let entry = Entry {
                    num_bits: bits,
                    symbol: symbol as u8,
                };
                fill_entries(&mut decode[base_idx..base_idx + len], entry.to_u16());
            }
        }

        // Built by `prepare` once a literals section is large enough to pay for it
        self.prefers_double = self.double_share() * DOUBLE_TABLE_MIN_SHARE.1
            >= self.decode.len() * DOUBLE_TABLE_MIN_SHARE.0;
        Ok(())
    }
}

impl Default for HuffmanTable {
    fn default() -> Self {
        Self::new()
    }
}

/// A single entry in the table contains the decoded symbol/literal and the
/// size of the prefix code.
///
/// The fast loop reads an entry as one `u16` (see [`Entry::as_u16s`]).
#[derive(Copy, Clone, Debug)]
#[repr(C, align(2))]
pub struct Entry {
    /// The number of bits the prefix code occupies.
    num_bits: u8,
    /// The byte that the prefix code replaces during encoding.
    symbol: u8,
}

impl Entry {
    /// The entries as `u16`s, whose native endian bytes are `[num_bits, symbol]`
    fn as_u16s(entries: &[Entry]) -> &[u16] {
        // SAFETY: an Entry is two bytes without padding, aligned like a u16, and every value of
        // its bytes is a valid u16
        unsafe { core::slice::from_raw_parts(entries.as_ptr().cast::<u16>(), entries.len()) }
    }

    /// Like [`Entry::as_u16s`], to write entries as `u16`s
    fn as_u16s_mut(entries: &mut [Entry]) -> &mut [u16] {
        // SAFETY: as in as_u16s, and every u16 is a valid Entry
        unsafe {
            core::slice::from_raw_parts_mut(entries.as_mut_ptr().cast::<u16>(), entries.len())
        }
    }

    fn to_u16(self) -> u16 {
        u16::from_ne_bytes([self.num_bits, self.symbol])
    }
}

/// The state of the four streams in the fast loops: like libzstd, a pointer into the source and
/// the bits of the 8 bytes there, left aligned, with a 1 below them. The 1 moves up as bits are
/// consumed, so its position is the number of bits consumed from those 8 bytes.
///
/// The loops copy the pointers and bits into locals and run up to
/// [`FastStreams::refills_left`] iterations without checks, so per stream only the pointer, the
/// bits and the output are live: like libzstd's fast loops, which fit the 16 registers of x86-64.
struct FastStreams<'s> {
    sources: [&'s [u8]; 4],
    /// Points into `sources`, at the 8 bytes `bits` holds
    ip: [*const u8; 4],
    bits: [u64; 4],
}

impl<'s> FastStreams<'s> {
    /// Takes the position of the streams, if every reader holds 8 bytes of its source
    #[inline(always)]
    fn new(brs: &mut [BitReaderReversed<'s>; 4]) -> Option<Self> {
        let mut ip = [core::ptr::null(); 4];
        let mut bits = [0; 4];
        let mut sources: [&[u8]; 4] = [&[]; 4];
        for stream in 0..4 {
            let (index, consumed) = brs[stream].window()?;
            let source = brs[stream].source();
            let bytes: [u8; 8] =
                core::convert::TryInto::try_into(&source[index..index + 8]).unwrap();
            sources[stream] = source;
            // Derived from the whole source, which the pointer moves back in
            ip[stream] = source.as_ptr().wrapping_add(index);
            bits[stream] = (u64::from_le_bytes(bytes) | 1) << consumed;
        }
        Some(FastStreams { sources, ip, bits })
    }

    /// How many refills (each moving back by at most 7 bytes) stay within every source
    #[inline(always)]
    fn refills_left(&self) -> usize {
        let mut refills = usize::MAX;
        for stream in 0..4 {
            let index = self.ip[stream] as usize - self.sources[stream].as_ptr() as usize;
            refills = refills.min(index / 7);
        }
        refills
    }

    /// Hands the positions back to the readers
    #[inline(always)]
    fn finish(self, brs: &mut [BitReaderReversed<'s>; 4]) {
        for stream in 0..4 {
            let index = self.ip[stream] as usize - self.sources[stream].as_ptr() as usize;
            brs[stream].set_window(index, self.bits[stream].trailing_zeros() as u8);
        }
    }
}

/// Moves a stream of the fast loops back by the whole bytes consumed and reads the 8 bytes there.
/// At most 62 bits may be consumed (7 at most before the loop's symbols, which take at most 55),
/// so it moves back by at most 7 bytes; after it at least 57 bits are left.
///
/// # Safety
///
/// `ip` must point into a stream's source, at least 7 bytes after its start and with 8 bytes
/// of the source from there; it is called at most [`FastStreams::refills_left`] times in a row.
#[inline(always)]
unsafe fn refill(ip: &mut *const u8, bits: &mut u64) {
    let consumed = bits.trailing_zeros();
    // SAFETY: see the function's contract, it moves back by at most 7 bytes
    unsafe {
        *ip = ip.sub((consumed >> 3) as usize);
        *bits = (u64::from_le(ip.cast::<u64>().read_unaligned()) | 1) << (consumed & 7);
    }
}

/// An entry of the table with up to two symbols per entry
///
/// The fast loop reads an entry as one `u32` (see [`DoubleEntry::as_u32s`]).
#[derive(Copy, Clone, Debug)]
#[repr(C, align(4))]
struct DoubleEntry {
    /// The symbols decoded, the second one only counts if `length` is 2
    symbols: [u8; 2],
    /// The number of bits the prefix codes of the symbols occupy together
    num_bits: u8,
    /// How many symbols are decoded, 1 or 2
    length: u8,
}

impl DoubleEntry {
    /// The entries as `u32`s, whose native endian bytes are `[symbol, symbol, num_bits, length]`
    fn as_u32s(entries: &[DoubleEntry]) -> &[u32] {
        // SAFETY: a DoubleEntry is four bytes without padding, aligned like a u32, and every
        // value of its bytes is a valid u32
        unsafe { core::slice::from_raw_parts(entries.as_ptr().cast::<u32>(), entries.len()) }
    }
}

/// The table with two symbols per entry is used if at least this share of its entries
/// (numerator, denominator) decode two symbols. Measured on Silesia: with 25% it is about as
/// fast as one symbol per lookup (slightly slower on high entropy data), with 80% to 90% (text)
/// up to 17% faster.
const DOUBLE_TABLE_MIN_SHARE: (usize, usize) = (1, 2);

/// The table with two symbols per entry has 2048 entries of 4 bytes, each built from two
/// lookups in the other table; it is only built for literals sections with at least this many
/// symbols.
const MIN_SYMBOLS_FOR_DOUBLE_TABLE: usize = 16 * 1024;

/// Fills a range of the table, whose length is a power of two
#[inline(always)]
fn fill_entries(range: &mut [u16], entry: u16) {
    match range.len() {
        1 => range[0] = entry,
        2 => range.copy_from_slice(&[entry; 2]),
        4 => range.copy_from_slice(&[entry; 4]),
        _ => {
            for chunk in range.chunks_exact_mut(8) {
                chunk.copy_from_slice(&[entry; 8]);
            }
        }
    }
}

/// Assert that the provided value is greater than zero, and returns the
/// 32 - the number of leading zeros
fn highest_bit_set(x: u32) -> u32 {
    assert!(x > 0);
    u32::BITS - x.leading_zeros()
}

#[test]
fn failed_build_leaves_no_usable_table() {
    // A valid table from the encoder
    let data = b"aaaaaaaabbbbccd";
    let encoder_table = crate::huff0::huff0_encoder::HuffmanTable::build_from_data(data);
    let mut writer = crate::bit_io::BitWriter::new();
    let mut encoder = crate::huff0::huff0_encoder::HuffmanEncoder::new(&encoder_table, &mut writer);
    encoder.encode(data, true);
    let encoded = writer.dump();

    let mut table = HuffmanTable::new();
    table.build_decoder(&encoded).unwrap();
    assert!(table.max_num_bits > 0);

    // A direct representation of 128 weights that is missing its bytes
    assert!(table.build_decoder(&[255]).is_err());
    assert_eq!(table.max_num_bits, 0);
    assert!(table.decode.is_empty());
}

use super::super::blocks::sequence_section::ModeType;
use super::super::blocks::sequence_section::Sequence;
use super::super::blocks::sequence_section::SequencesHeader;
use super::scratch::FSEScratch;
use crate::bit_io::BitReaderReversed;
use crate::blocks::sequence_section::{
    MAX_LITERAL_LENGTH_CODE, MAX_MATCH_LENGTH_CODE, MAX_OFFSET_CODE,
};
use crate::decoding::errors::DecodeSequenceError;
use crate::decoding::errors::FSEDecoderError;
use crate::fse::{FSEDecoder, FSETable};
#[cfg(test)]
use alloc::vec::Vec;
use core::convert::TryInto;

/// Receives the sequences [`decode_sequences`] decodes.
///
/// A trait instead of a closure, so implementations can make sure the execution is inlined
/// into the decoding loop.
pub trait ExecuteSequence<E> {
    /// With `NEW_OFFSETS`, most sequences of the block have a new offset rather than a repeat
    /// offset (see [`FSEScratch::new_offsets`]).
    fn execute<const NEW_OFFSETS: bool>(&mut self, seq: Sequence) -> Result<(), E>;
}

impl<E, F: FnMut(Sequence) -> Result<(), E>> ExecuteSequence<E> for F {
    #[inline(always)]
    fn execute<const NEW_OFFSETS: bool>(&mut self, seq: Sequence) -> Result<(), E> {
        self(seq)
    }
}

/// Decode the provided source as a series of sequences, passing each one to `execute`
/// as soon as it is decoded.
pub fn decode_sequences<E: From<DecodeSequenceError>>(
    section: &SequencesHeader,
    source: &[u8],
    scratch: &mut FSEScratch,
    execute: impl ExecuteSequence<E>,
) -> Result<(), E> {
    #[cfg(all(feature = "std", target_arch = "x86_64", not(target_feature = "bmi2")))]
    if crate::cpu::has_bmi2() {
        #[target_feature(enable = "bmi1,bmi2,lzcnt")]
        fn decode_sequences_bmi2<E: From<DecodeSequenceError>>(
            section: &SequencesHeader,
            source: &[u8],
            scratch: &mut FSEScratch,
            execute: impl ExecuteSequence<E>,
        ) -> Result<(), E> {
            decode_sequences_inlined(section, source, scratch, execute)
        }
        // SAFETY: the CPU has the features the function is compiled for
        return unsafe { decode_sequences_bmi2(section, source, scratch, execute) };
    }
    decode_sequences_inlined(section, source, scratch, execute)
}

/// [`decode_sequences`], inlined into the variants for different CPU features
#[inline(always)]
fn decode_sequences_inlined<E: From<DecodeSequenceError>>(
    section: &SequencesHeader,
    source: &[u8],
    scratch: &mut FSEScratch,
    execute: impl ExecuteSequence<E>,
) -> Result<(), E> {
    let bytes_read = maybe_update_fse_tables(section, source, scratch)?;

    vprintln!("Updating tables used {} bytes", bytes_read);

    let bit_stream = &source[bytes_read..];

    let mut br = BitReaderReversed::new(bit_stream);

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
        return Err(DecodeSequenceError::ExtraPadding { skipped_bits }.into());
    }

    if scratch.ll_rle.is_some() || scratch.ml_rle.is_some() || scratch.of_rle.is_some() {
        decode_sequences_with_rle(section, &mut br, scratch, execute)
    } else {
        update_seq_tables(scratch);
        if scratch.new_offsets {
            decode_sequences_without_rle::<E, true>(section, br, scratch, execute)
        } else {
            decode_sequences_without_rle::<E, false>(section, br, scratch, execute)
        }
    }
}

#[inline(always)]
fn decode_sequences_with_rle<E: From<DecodeSequenceError>>(
    section: &SequencesHeader,
    br: &mut BitReaderReversed<'_>,
    scratch: &FSEScratch,
    mut execute: impl ExecuteSequence<E>,
) -> Result<(), E> {
    let mut ll_dec = FSEDecoder::new(&scratch.literal_lengths);
    let mut ml_dec = FSEDecoder::new(&scratch.match_lengths);
    let mut of_dec = FSEDecoder::new(&scratch.offsets);

    if scratch.ll_rle.is_none() {
        ll_dec.init_state(br).map_err(DecodeSequenceError::from)?;
    }
    if scratch.of_rle.is_none() {
        of_dec.init_state(br).map_err(DecodeSequenceError::from)?;
    }
    if scratch.ml_rle.is_none() {
        ml_dec.init_state(br).map_err(DecodeSequenceError::from)?;
    }

    for seq_idx in 0..section.num_sequences {
        //get the codes from either the RLE byte or from the decoder
        let ll_code = if let Some(ll_rle) = scratch.ll_rle {
            ll_rle
        } else {
            ll_dec.decode_symbol()
        };
        let ml_code = if let Some(ml_rle) = scratch.ml_rle {
            ml_rle
        } else {
            ml_dec.decode_symbol()
        };
        let of_code = if let Some(of_rle) = scratch.of_rle {
            of_rle
        } else {
            of_dec.decode_symbol()
        };

        let (ll_value, ll_num_bits) = lookup_ll_code(ll_code);
        let (ml_value, ml_num_bits) = lookup_ml_code(ml_code);

        //println!("Sequence: {}", i);
        //println!("of stat: {}", of_dec.state);
        //println!("of Code: {}", of_code);
        //println!("ll stat: {}", ll_dec.state);
        //println!("ll bits: {}", ll_num_bits);
        //println!("ll Code: {}", ll_value);
        //println!("ml stat: {}", ml_dec.state);
        //println!("ml bits: {}", ml_num_bits);
        //println!("ml Code: {}", ml_value);
        //println!("");

        if of_code > MAX_OFFSET_CODE {
            return Err(DecodeSequenceError::UnsupportedOffset {
                offset_code: of_code,
            }
            .into());
        }

        let (obits, ml_add, ll_add) = br.get_bits_triple(of_code, ml_num_bits, ll_num_bits);
        let offset = obits as u32 + (1u32 << of_code);

        if offset == 0 {
            return Err(DecodeSequenceError::ZeroOffset.into());
        }

        let seq = Sequence {
            ll: ll_value + ll_add as u32,
            ml: ml_value + ml_add as u32,
            of: offset,
        };

        if seq_idx + 1 < section.num_sequences {
            //println!(
            //    "Bits left: {} ({} bytes)",
            //    br.bits_remaining(),
            //    br.bits_remaining() / 8,
            //);
            if scratch.ll_rle.is_none() {
                ll_dec.update_state(br);
            }
            if scratch.ml_rle.is_none() {
                ml_dec.update_state(br);
            }
            if scratch.of_rle.is_none() {
                of_dec.update_state(br);
            }
        }

        if br.bits_remaining() < 0 {
            return Err(DecodeSequenceError::NotEnoughBytesForNumSequences.into());
        }

        execute.execute::<false>(seq)?;
    }

    if br.bits_remaining() > 0 {
        Err(DecodeSequenceError::ExtraBits {
            bits_remaining: br.bits_remaining(),
        }
        .into())
    } else {
        Ok(())
    }
}

/// A state of the FSE table for literal lengths, match lengths or offsets, together with the
/// value its code stands for. One lookup gives everything decoding a sequence needs (like
/// `ZSTD_seqSymbol` in libzstd).
#[derive(Clone, Copy, Default, Debug)]
pub struct SeqEntry {
    /// The value of the code, the extra bits are added to it
    base_value: u32,
    /// The next state is this plus the next `num_bits` bits
    next_state_base: u16,
    num_bits: u8,
    /// How many extra bits follow for the value
    extra_bits: u8,
}

/// Large enough for the largest accuracy log of the sequence tables (9), so states can be masked
/// into range instead of checked
pub const SEQ_TABLE_SIZE: usize = 1 << LL_MAX_LOG;
pub type SeqTable = [SeqEntry; SEQ_TABLE_SIZE];

/// The tables of literal lengths, match lengths and offsets, one after the other
pub type SeqTables = [SeqEntry; 3 * SEQ_TABLE_SIZE];

/// The three tables of `tables`
fn split_seq_tables(tables: &SeqTables) -> [&SeqTable; 3] {
    let (ll, rest) = tables.split_at(SEQ_TABLE_SIZE);
    let (ml, of) = rest.split_at(SEQ_TABLE_SIZE);
    [ll, ml, of].map(|table| table.try_into().unwrap())
}

/// Fills `table` from the FSE table `fse`, `value` gives the base value and number of extra bits of
/// a code
fn build_seq_table(fse: &FSETable, table: &mut SeqTable, value: impl Fn(u8) -> (u32, u8)) {
    for (entry, state) in table.iter_mut().zip(&fse.decode) {
        let (base_value, extra_bits) = value(state.symbol);
        *entry = SeqEntry {
            base_value,
            next_state_base: state.base_line as u16,
            num_bits: state.num_bits,
            extra_bits,
        };
    }
}

/// Up to which share of repeat offsets (numerator, denominator) a block is decoded with a branch
/// for new offsets, see [`crate::decoding::sequence_execution::offset_history`]. On a Xeon the
/// branch was 10-27% faster on text (0.3% repeat offsets) and 5-15% slower on Silesia's xml
/// (12%) and mozilla (29%).
const MAX_REPEAT_SHARE_FOR_BRANCH: (usize, usize) = (1, 16);

/// Brings the sequence tables up to date with the FSE tables they are built from
fn update_seq_tables(scratch: &mut FSEScratch) {
    let [ll, ml, of] = scratch.seq_tables_stale;
    let (ll_seq, rest) = scratch.seq_tables.split_at_mut(SEQ_TABLE_SIZE);
    let (ml_seq, of_seq) = rest.split_at_mut(SEQ_TABLE_SIZE);
    if ll {
        build_seq_table(
            &scratch.literal_lengths,
            ll_seq.try_into().unwrap(),
            lookup_ll_code,
        );
    }
    if ml {
        build_seq_table(
            &scratch.match_lengths,
            ml_seq.try_into().unwrap(),
            lookup_ml_code,
        );
    }
    if of {
        // Offset codes above MAX_OFFSET_CODE can't be in the table, see FSETable::new
        build_seq_table(&scratch.offsets, of_seq.try_into().unwrap(), |code| {
            (1u32 << code, code)
        });
        // The table has as many cells for a code as it is likely, codes 0 and 1 are the repeat
        // offsets
        let decode = &scratch.offsets.decode;
        let repeats = decode.iter().filter(|state| state.symbol <= 1).count();
        scratch.new_offsets =
            repeats * MAX_REPEAT_SHARE_FOR_BRANCH.1 <= decode.len() * MAX_REPEAT_SHARE_FOR_BRANCH.0;
    }
    scratch.seq_tables_stale = [false; 3];
}

/// Decodes the sequence at the current states and, if `UPDATE`, moves to the next states.
///
/// # Safety
///
/// With `UNCHECKED`, more bytes than the sequence reads must be left before the window of `br`
/// ([`BitReaderReversed::window`]): the refills are unchecked.
#[inline(always)]
unsafe fn next_sequence<const UNCHECKED: bool, const UPDATE: bool>(
    br: &mut BitReaderReversed<'_>,
    tables: [&SeqTable; 3],
    states: &mut [usize; 3],
) -> Sequence {
    let [ll_table, ml_table, of_table] = tables;
    if UNCHECKED {
        // SAFETY: bytes are left before the window (see the safety section)
        unsafe { br.refill_unchecked() };
    } else {
        br.refill();
    }
    let ll = ll_table[states[0] & (SEQ_TABLE_SIZE - 1)];
    let ml = ml_table[states[1] & (SEQ_TABLE_SIZE - 1)];
    let of = of_table[states[2] & (SEQ_TABLE_SIZE - 1)];

    // After a refill at least 56 bits are available. Long literal runs and matches far back
    // can need more extra bits than that (up to 16 + 16 + 31), those are read with refills
    // in between.
    let (of_add, ml_add, ll_add) = if of.extra_bits + ml.extra_bits + ll.extra_bits <= 56 {
        br.get_bits_triple_unchecked(of.extra_bits, ml.extra_bits, ll.extra_bits)
    } else if UNCHECKED {
        // At most 31 bits for the offset, then a refill for at most 16 + 16. No calls (to the
        // checked refill) in the unchecked loop, they would make it keep more on the stack.
        let (of_add, _, _) = br.get_bits_triple_unchecked(of.extra_bits, 0, 0);
        // SAFETY: as above
        unsafe { br.refill_unchecked() };
        let (_, ml_add, ll_add) = br.get_bits_triple_unchecked(0, ml.extra_bits, ll.extra_bits);
        (of_add, ml_add, ll_add)
    } else {
        br.get_bits_triple(of.extra_bits, ml.extra_bits, ll.extra_bits)
    };

    if UPDATE {
        // The states take at most 9 + 9 + 8 = 26 bits. After the refill above 56 bits were
        // available, so another refill is only needed after more than 30 extra bits (like
        // libzstd, which saves a load on the path from one state to the next).
        if of.extra_bits + ml.extra_bits + ll.extra_bits > 56 - 26 {
            if UNCHECKED {
                // SAFETY: as above
                unsafe { br.refill_unchecked() };
            } else {
                br.refill();
            }
        }
        let (ll_bits, ml_bits, of_bits) =
            br.get_bits_triple_unchecked(ll.num_bits, ml.num_bits, of.num_bits);
        states[0] = ll.next_state_base as usize + ll_bits as usize;
        states[1] = ml.next_state_base as usize + ml_bits as usize;
        states[2] = of.next_state_base as usize + of_bits as usize;
    }

    Sequence {
        ll: ll.base_value + ll_add as u32,
        ml: ml.base_value + ml_add as u32,
        // Can't be 0: the extra bits are fewer than the bits of the base value
        of: of.base_value + of_add as u32,
    }
}

/// The 8 bytes at `ip`, of which `consumed` bits are consumed, left aligned with a 1 below them
/// (like the fast Huffman loops): the position of the 1 says how many bits are consumed.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn marked_bits(ip: *const u8, consumed: u8) -> u64 {
    // SAFETY: `BitReaderReversed::window` gave a position with 8 bytes of the source
    let bytes = unsafe { ip.cast::<u64>().read_unaligned() };
    (u64::from_le(bytes) | 1) << consumed
}

/// Moves back by the whole bytes consumed and reads the 8 bytes there. After it at least 56 bits
/// are available.
///
/// # Safety
/// The pointer must stay within the source: there must be at least the whole bytes consumed
/// before it.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn refill_marked(ip: &mut *const u8, bits: &mut u64) {
    let consumed = bits.trailing_zeros();
    // SAFETY: see the function's contract
    unsafe {
        *ip = ip.sub((consumed >> 3) as usize);
        *bits = (u64::from_le(ip.cast::<u64>().read_unaligned()) | 1) << (consumed & 7);
    }
}

/// Takes `n1`, `n2` and `n3` bits (at most 56 together, all available) from the top of `bits`
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn take_bits(bits: &mut u64, n1: u8, n2: u8, n3: u8) -> (u64, u64, u64) {
    let sum = u32::from(n1 + n2 + n3);
    // The top `sum` bits, also for a sum of 0
    let all = (*bits >> 1) >> (63 - sum);
    *bits <<= sum;
    let mask = |n: u8| (1u64 << n) - 1;
    (all >> (n2 + n3), (all >> n3) & mask(n2), all & mask(n3))
}

/// [`next_sequence`] in the fast loop, which reads the source through `ip` and `bits` (see
/// [`marked_bits`]) and the tables through one pointer.
///
/// # Safety
/// There must be more bytes before `ip` than the sequence reads (at most 89 bits).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn fast_sequence(
    ip: &mut *const u8,
    bits: &mut u64,
    tables: &SeqTables,
    states: &mut [usize; 3],
) -> Sequence {
    const MASK: usize = SEQ_TABLE_SIZE - 1;
    // SAFETY: as the caller guarantees, here and for the refills below
    unsafe { refill_marked(ip, bits) };
    let ll = tables[states[0] & MASK];
    let ml = tables[SEQ_TABLE_SIZE + (states[1] & MASK)];
    let of = tables[2 * SEQ_TABLE_SIZE + (states[2] & MASK)];
    let extra = of.extra_bits + ml.extra_bits + ll.extra_bits;
    let (of_add, ml_add, ll_add) = if extra <= 56 {
        take_bits(bits, of.extra_bits, ml.extra_bits, ll.extra_bits)
    } else {
        // At most 31 bits for the offset, then a refill for at most 16 + 16
        let (of_add, _, _) = take_bits(bits, of.extra_bits, 0, 0);
        unsafe { refill_marked(ip, bits) };
        let (_, ml_add, ll_add) = take_bits(bits, 0, ml.extra_bits, ll.extra_bits);
        (of_add, ml_add, ll_add)
    };
    // The states take at most 26 bits, the 56 available after the refill are enough unless the
    // extra bits took more than 30
    if extra > 56 - 26 {
        unsafe { refill_marked(ip, bits) };
    }
    let (ll_bits, ml_bits, of_bits) = take_bits(bits, ll.num_bits, ml.num_bits, of.num_bits);
    states[0] = ll.next_state_base as usize + ll_bits as usize;
    states[1] = ml.next_state_base as usize + ml_bits as usize;
    states[2] = of.next_state_base as usize + of_bits as usize;
    Sequence {
        ll: ll.base_value + ll_add as u32,
        ml: ml.base_value + ml_add as u32,
        // Can't be 0: the extra bits are fewer than the bits of the base value
        of: of.base_value + of_add as u32,
    }
}

#[inline(always)]
fn decode_sequences_without_rle<E: From<DecodeSequenceError>, const NEW_OFFSETS: bool>(
    section: &SequencesHeader,
    // By value: a reader of its own, which nothing else borrows, can stay in registers
    mut br: BitReaderReversed<'_>,
    scratch: &FSEScratch,
    mut execute: impl ExecuteSequence<E>,
) -> Result<(), E> {
    let br = &mut br;
    let mut states = [0; 3];
    for (state, table) in [
        (0, &scratch.literal_lengths),
        (2, &scratch.offsets),
        (1, &scratch.match_lengths),
    ] {
        if table.accuracy_log == 0 {
            return Err(DecodeSequenceError::from(FSEDecoderError::TableIsUninitialized).into());
        }
        states[state] = br.get_bits(table.accuracy_log) as usize;
    }
    let tables = split_seq_tables(&scratch.seq_tables);

    let mut seq_idx = 0;
    // On x86-64 the fast loop below, while it can: the reader as a pointer into the source and
    // the bits there, like the fast Huffman loops, and the three tables through one pointer.
    // Fewer values stay live than with the reader and three tables, so they fit the 16
    // registers. Where there are more registers (aarch64 has 31) it takes more instructions
    // than the loop after it.
    #[cfg(target_arch = "x86_64")]
    if let Some((index, consumed)) = br.window() {
        const UNROLL: u32 = 4;
        let source = br.source();
        let start = source.as_ptr();
        let flat = &*scratch.seq_tables;
        // Derived from the whole source, which the pointer moves back in
        let mut ip = start.wrapping_add(index);
        let mut bits = marked_bits(ip, consumed);
        loop {
            // A sequence reads at most 16 + 16 + 31 extra bits and 9 + 9 + 8 bits for the
            // states, UNROLL sequences 356 bits. With fewer than 8 bits consumed at the start, k
            // runs move the pointer back by at most 1 + 44.5 * k bytes. The last sequence is
            // left for the loop after this one (it doesn't update the states).
            let by_bytes = (ip as usize - start as usize).saturating_sub(1) * 2 / 89;
            let by_sequences =
                ((section.num_sequences - seq_idx).saturating_sub(1) / UNROLL) as usize;
            let mut runs = by_bytes.min(by_sequences);
            if runs == 0 {
                break;
            }
            seq_idx += runs as u32 * UNROLL;
            while runs > 0 {
                for _ in 0..UNROLL {
                    // SAFETY: the pointer stays within the source for `runs` runs (see above)
                    let sequence = unsafe { fast_sequence(&mut ip, &mut bits, flat, &mut states) };
                    execute.execute::<NEW_OFFSETS>(sequence)?;
                }
                runs -= 1;
            }
        }
        br.set_window(ip as usize - start as usize, bits.trailing_zeros() as u8);
    }

    #[cfg(not(target_arch = "x86_64"))]
    {
        const UNROLL: u32 = 4;
        // A sequence reads at most 16 + 16 + 31 extra bits and 9 + 9 + 8 bits for the states.
        // Unchecked refills can't run out of input while four sequences read at most 4 * 89
        // bits, 45 bytes.
        const MAX_BYTES_READ_PER_LOOP: usize = 48;
        if section.num_sequences > UNROLL {
            while seq_idx < section.num_sequences - UNROLL
                && br.byte_idx() > MAX_BYTES_READ_PER_LOOP
            {
                for _ in 0..UNROLL {
                    // SAFETY: more than the bytes UNROLL sequences read are left
                    let sequence = unsafe { next_sequence::<true, true>(br, tables, &mut states) };
                    execute.execute::<NEW_OFFSETS>(sequence)?;
                }
                seq_idx += UNROLL;
            }
        }
    }

    while seq_idx < section.num_sequences {
        // SAFETY: the refills are checked
        let sequence = if seq_idx < section.num_sequences - 1 {
            unsafe { next_sequence::<false, true>(br, tables, &mut states) }
        } else {
            unsafe { next_sequence::<false, false>(br, tables, &mut states) }
        };

        execute.execute::<NEW_OFFSETS>(sequence)?;

        if br.bits_remaining() < 0 {
            return Err(DecodeSequenceError::NotEnoughBytesForNumSequences.into());
        }
        seq_idx += 1;
    }

    if br.bits_remaining() > 0 {
        Err(DecodeSequenceError::ExtraBits {
            bits_remaining: br.bits_remaining(),
        }
        .into())
    } else {
        Ok(())
    }
}

/// Look up the provided state value from a literal length table predefined
/// by the Zstandard reference document. Returns a tuple of (value, number of bits).
///
/// <https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#appendix-a---decoding-tables-for-predefined-codes>
#[inline(always)]
fn lookup_ll_code(code: u8) -> (u32, u8) {
    match code {
        0..=15 => (u32::from(code), 0),
        16 => (16, 1),
        17 => (18, 1),
        18 => (20, 1),
        19 => (22, 1),
        20 => (24, 2),
        21 => (28, 2),
        22 => (32, 3),
        23 => (40, 3),
        24 => (48, 4),
        25 => (64, 6),
        26 => (128, 7),
        27 => (256, 8),
        28 => (512, 9),
        29 => (1024, 10),
        30 => (2048, 11),
        31 => (4096, 12),
        32 => (8192, 13),
        33 => (16384, 14),
        34 => (32768, 15),
        35 => (65536, 16),
        _ => unreachable!("Illegal literal length code was: {}", code),
    }
}

/// Look up the provided state value from a match length table predefined
/// by the Zstandard reference document. Returns a tuple of (value, number of bits).
///
/// <https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#appendix-a---decoding-tables-for-predefined-codes>
#[inline(always)]
fn lookup_ml_code(code: u8) -> (u32, u8) {
    match code {
        0..=31 => (u32::from(code) + 3, 0),
        32 => (35, 1),
        33 => (37, 1),
        34 => (39, 1),
        35 => (41, 1),
        36 => (43, 2),
        37 => (47, 2),
        38 => (51, 3),
        39 => (59, 3),
        40 => (67, 4),
        41 => (83, 4),
        42 => (99, 5),
        43 => (131, 7),
        44 => (259, 8),
        45 => (515, 9),
        46 => (1027, 10),
        47 => (2051, 11),
        48 => (4099, 12),
        49 => (8195, 13),
        50 => (16387, 14),
        51 => (32771, 15),
        52 => (65539, 16),
        _ => unreachable!("Illegal match length code was: {}", code),
    }
}

// This info is buried in the symbol compression mode table
/// "The maximum allowed accuracy log for literals length and match length tables is 9"
pub const LL_MAX_LOG: u8 = 9;
/// "The maximum allowed accuracy log for literals length and match length tables is 9"
pub const ML_MAX_LOG: u8 = 9;
/// "The maximum accuracy log for the offset table is 8."
pub const OF_MAX_LOG: u8 = 8;

fn maybe_update_fse_tables(
    section: &SequencesHeader,
    source: &[u8],
    scratch: &mut FSEScratch,
) -> Result<usize, DecodeSequenceError> {
    let modes = section
        .modes
        .ok_or(DecodeSequenceError::MissingCompressionMode)?;

    let mut bytes_read = 0;

    match modes.ll_mode() {
        ModeType::FSECompressed => {
            let bytes = scratch.literal_lengths.build_decoder(source, LL_MAX_LOG)?;
            bytes_read += bytes;

            vprintln!("Updating ll table");
            vprintln!("Used bytes: {}", bytes);
            scratch.ll_rle = None;
            scratch.seq_tables_stale[0] = true;
        }
        ModeType::RLE => {
            vprintln!("Use RLE ll table");
            if source.is_empty() {
                return Err(DecodeSequenceError::MissingByteForRleLlTable);
            }
            bytes_read += 1;
            if source[0] > MAX_LITERAL_LENGTH_CODE {
                return Err(DecodeSequenceError::MissingByteForRleMlTable);
            }
            scratch.ll_rle = Some(source[0]);
        }
        ModeType::Predefined => {
            vprintln!("Use predefined ll table");
            scratch.literal_lengths.build_from_probabilities(
                LL_DEFAULT_ACC_LOG,
                &LITERALS_LENGTH_DEFAULT_DISTRIBUTION,
            )?;
            scratch.ll_rle = None;
            scratch.seq_tables_stale[0] = true;
        }
        ModeType::Repeat => {
            vprintln!("Repeat ll table");
            /* Nothing to do */
        }
    };

    let of_source = &source[bytes_read..];

    match modes.of_mode() {
        ModeType::FSECompressed => {
            let bytes = scratch.offsets.build_decoder(of_source, OF_MAX_LOG)?;
            vprintln!("Updating of table");
            vprintln!("Used bytes: {}", bytes);
            bytes_read += bytes;
            scratch.of_rle = None;
            scratch.seq_tables_stale[2] = true;
        }
        ModeType::RLE => {
            vprintln!("Use RLE of table");
            if of_source.is_empty() {
                return Err(DecodeSequenceError::MissingByteForRleOfTable);
            }
            bytes_read += 1;
            if of_source[0] > MAX_OFFSET_CODE {
                return Err(DecodeSequenceError::MissingByteForRleMlTable);
            }
            scratch.of_rle = Some(of_source[0]);
        }
        ModeType::Predefined => {
            vprintln!("Use predefined of table");
            scratch
                .offsets
                .build_from_probabilities(OF_DEFAULT_ACC_LOG, &OFFSET_DEFAULT_DISTRIBUTION)?;
            scratch.of_rle = None;
            scratch.seq_tables_stale[2] = true;
        }
        ModeType::Repeat => {
            vprintln!("Repeat of table");
            /* Nothing to do */
        }
    };

    let ml_source = &source[bytes_read..];

    match modes.ml_mode() {
        ModeType::FSECompressed => {
            let bytes = scratch.match_lengths.build_decoder(ml_source, ML_MAX_LOG)?;
            bytes_read += bytes;
            vprintln!("Updating ml table");
            vprintln!("Used bytes: {}", bytes);
            scratch.ml_rle = None;
            scratch.seq_tables_stale[1] = true;
        }
        ModeType::RLE => {
            vprintln!("Use RLE ml table");
            if ml_source.is_empty() {
                return Err(DecodeSequenceError::MissingByteForRleMlTable);
            }
            bytes_read += 1;
            if ml_source[0] > MAX_MATCH_LENGTH_CODE {
                return Err(DecodeSequenceError::MissingByteForRleMlTable);
            }
            scratch.ml_rle = Some(ml_source[0]);
        }
        ModeType::Predefined => {
            vprintln!("Use predefined ml table");
            scratch
                .match_lengths
                .build_from_probabilities(ML_DEFAULT_ACC_LOG, &MATCH_LENGTH_DEFAULT_DISTRIBUTION)?;
            scratch.ml_rle = None;
            scratch.seq_tables_stale[1] = true;
        }
        ModeType::Repeat => {
            vprintln!("Repeat ml table");
            /* Nothing to do */
        }
    };

    Ok(bytes_read)
}

// The default Literal Length decoding table uses an accuracy logarithm of 6 bits.
const LL_DEFAULT_ACC_LOG: u8 = 6;
/// If [ModeType::Predefined] is selected for a symbol type, its FSE decoding
/// table is generated using a predefined distribution table.
///
/// https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#literals-length
const LITERALS_LENGTH_DEFAULT_DISTRIBUTION: [i32; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];

// The default Match Length decoding table uses an accuracy logarithm of 6 bits.
const ML_DEFAULT_ACC_LOG: u8 = 6;
/// If [ModeType::Predefined] is selected for a symbol type, its FSE decoding
/// table is generated using a predefined distribution table.
///
/// https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#match-length
const MATCH_LENGTH_DEFAULT_DISTRIBUTION: [i32; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];

// The default Match Length decoding table uses an accuracy logarithm of 5 bits.
const OF_DEFAULT_ACC_LOG: u8 = 5;
/// If [ModeType::Predefined] is selected for a symbol type, its FSE decoding
/// table is generated using a predefined distribution table.
///
/// https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#match-length
const OFFSET_DEFAULT_DISTRIBUTION: [i32; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

#[test]
fn test_ll_default() {
    let mut table = crate::fse::FSETable::new(MAX_LITERAL_LENGTH_CODE);
    table
        .build_from_probabilities(LL_DEFAULT_ACC_LOG, &LITERALS_LENGTH_DEFAULT_DISTRIBUTION)
        .unwrap();

    #[cfg(feature = "std")]
    for idx in 0..table.decode.len() {
        std::println!(
            "{:3}: {:3} {:3} {:3}",
            idx,
            table.decode[idx].symbol,
            table.decode[idx].num_bits,
            table.decode[idx].base_line
        );
    }

    assert!(table.decode.len() == 64);

    //just test a few values. TODO test all values
    assert!(table.decode[0].symbol == 0);
    assert!(table.decode[0].num_bits == 4);
    assert!(table.decode[0].base_line == 0);

    assert!(table.decode[19].symbol == 27);
    assert!(table.decode[19].num_bits == 6);
    assert!(table.decode[19].base_line == 0);

    assert!(table.decode[39].symbol == 25);
    assert!(table.decode[39].num_bits == 4);
    assert!(table.decode[39].base_line == 16);

    assert!(table.decode[60].symbol == 35);
    assert!(table.decode[60].num_bits == 6);
    assert!(table.decode[60].base_line == 0);

    assert!(table.decode[59].symbol == 24);
    assert!(table.decode[59].num_bits == 5);
    assert!(table.decode[59].base_line == 32);
}

#[test]
fn sequences_with_more_extra_bits_than_one_refill_provides() {
    use crate::bit_io::BitWriter;
    use crate::fse::fse_encoder::{default_ll_table, default_ml_table, default_of_table};

    // Literal length code 35 (16 extra bits), match length code 52 (16 extra bits) and offset
    // code 28 (28 extra bits): 60 extra bits per sequence, more than the 57 bits that are
    // guaranteed to be available after a refill.
    let expected: Vec<Sequence> = (0..8u32)
        .map(|i| Sequence {
            ll: 65536 + 12345 + i,
            ml: 65539 + 54321 - i,
            of: (1 << 28) + (0xABCDEF * (i + 1)) % (1 << 28),
        })
        .collect();
    let (ll_code, ml_code, of_code) = (35u8, 52u8, 28u8);
    let extra = |seq: &Sequence| {
        (
            (seq.ll - 65536) as u64,
            (seq.ml - 65539) as u64,
            (seq.of - (1 << 28)) as u64,
        )
    };

    // Encode like the encoder does: the last sequence first, states in reverse
    let (ll_table, ml_table, of_table) =
        (default_ll_table(), default_ml_table(), default_of_table());
    let mut writer = BitWriter::new();
    let (ll_add, ml_add, of_add) = extra(&expected[expected.len() - 1]);
    let mut ll_state = ll_table.initial_state(ll_code);
    let mut ml_state = ml_table.initial_state(ml_code);
    let mut of_state = of_table.initial_state(of_code);
    writer.write_bits(ll_add, 16);
    writer.write_bits(ml_add, 16);
    writer.write_bits(of_add, 28);
    for seq in expected[..expected.len() - 1].iter().rev() {
        of_table.encode_symbol(&mut of_state, of_code, &mut writer);
        ml_table.encode_symbol(&mut ml_state, ml_code, &mut writer);
        ll_table.encode_symbol(&mut ll_state, ll_code, &mut writer);
        let (ll_add, ml_add, of_add) = extra(seq);
        writer.write_bits(ll_add, 16);
        writer.write_bits(ml_add, 16);
        writer.write_bits(of_add, 28);
    }
    ml_table.flush_state(ml_state, &mut writer);
    of_table.flush_state(of_state, &mut writer);
    ll_table.flush_state(ll_state, &mut writer);
    let padding = writer.misaligned();
    writer.write_bits(1u8, if padding == 0 { 8 } else { padding });

    // Sequence section header: number of sequences, then all tables predefined
    let mut section_bytes = alloc::vec![expected.len() as u8, 0];
    section_bytes.extend(writer.dump());
    let mut header = SequencesHeader::new();
    let header_len = header.parse_from_header(&section_bytes).unwrap() as usize;

    let mut scratch = FSEScratch::new();
    let mut decoded = Vec::new();
    decode_sequences(
        &header,
        &section_bytes[header_len..],
        &mut scratch,
        |seq| -> Result<(), DecodeSequenceError> {
            decoded.push(seq);
            Ok(())
        },
    )
    .unwrap();
    let as_tuples = |seqs: &[Sequence]| -> Vec<(u32, u32, u32)> {
        seqs.iter().map(|s| (s.ll, s.ml, s.of)).collect()
    };
    assert_eq!(as_tuples(&decoded), as_tuples(&expected));
}

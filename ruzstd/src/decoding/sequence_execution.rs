// Parts of this file follow libzstd's lib/decompress/zstd_decompress_block.c.
// libzstd: Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved. Used under its
// BSD license, in LICENSE-zstd (libzstd is also available under the GPLv2).

use super::decode_buffer::{copy_match_to, wildcopy, DecodeBuffer, WILDCOPY_OVERLENGTH};
use crate::blocks::sequence_section::Sequence;
use crate::decoding::errors::ExecuteSequencesError;

/// Executes sequences one at a time, as they are decoded, so they never have to be stored.
pub struct SequenceExecutor<'a> {
    buffer: &'a mut DecodeBuffer,
    literals: &'a [u8],
    offset_hist: &'a mut [u32; 3],
    literals_copy_counter: usize,
    old_buffer_size: usize,
    /// Bytes produced by this block so far
    seq_sum: usize,
    /// The block must not produce more than this many bytes
    max_block_decoded_len: usize,
}

impl<'a> SequenceExecutor<'a> {
    pub fn new(
        buffer: &'a mut DecodeBuffer,
        literals: &'a [u8],
        offset_hist: &'a mut [u32; 3],
        max_block_decoded_len: usize,
    ) -> Self {
        let old_buffer_size = buffer.len();
        SequenceExecutor {
            buffer,
            literals,
            offset_hist,
            literals_copy_counter: 0,
            old_buffer_size,
            seq_sum: 0,
            max_block_decoded_len,
        }
    }

    /// Checks that producing `amount` more bytes stays within the block limit.
    /// Done before writing anything, so a malformed block can't grow the buffer past the limit.
    #[inline(always)]
    fn reserve_output(&mut self, amount: usize) -> Result<(), ExecuteSequencesError> {
        let decoded = self.seq_sum + amount;
        if decoded > self.max_block_decoded_len {
            return Err(ExecuteSequencesError::TooManyBytesGenerated {
                max: self.max_block_decoded_len,
                decoded,
            });
        }
        self.seq_sum = decoded;
        Ok(())
    }

    /// Copy the literals of `seq` and then its match to the end of the buffer. With
    /// `NEW_OFFSETS`, most sequences are expected to have a new offset (see [`offset_history`]).
    #[inline(always)]
    pub fn execute<const NEW_OFFSETS: bool>(
        &mut self,
        seq: Sequence,
    ) -> Result<(), ExecuteSequencesError> {
        self.reserve_output(seq.ll as usize + seq.ml as usize)?;

        if seq.ll > 0 {
            let high = self.literals_copy_counter + seq.ll as usize;
            if high > self.literals.len() {
                return Err(ExecuteSequencesError::NotEnoughBytesForSequence {
                    wanted: high,
                    have: self.literals.len(),
                });
            }
            // Pass all remaining literals so the copy can overshoot instead of calling memcpy
            let literals = &self.literals[self.literals_copy_counter..];
            self.buffer.push_prefix(literals, seq.ll as usize);
            self.literals_copy_counter += seq.ll as usize;
        }

        let actual_offset = offset_history::<NEW_OFFSETS>(seq.of, seq.ll, self.offset_hist);
        if actual_offset == 0 {
            return Err(ExecuteSequencesError::ZeroOffset);
        }
        if seq.ml > 0 {
            self.buffer
                .repeat(actual_offset as usize, seq.ml as usize)?;
        }
        Ok(())
    }

    /// Copy the literals left over after the last sequence.
    pub fn finish(mut self) -> Result<(), ExecuteSequencesError> {
        if self.literals_copy_counter < self.literals.len() {
            let rest_literals = &self.literals[self.literals_copy_counter..];
            self.reserve_output(rest_literals.len())?;
            self.buffer.push(rest_literals);
        }

        let diff = self.buffer.len() - self.old_buffer_size;
        assert!(
            self.seq_sum == diff,
            "Seq_sum: {} is different from the difference in buffersize: {}",
            self.seq_sum,
            diff
        );
        Ok(())
    }
}

impl
    crate::decoding::sequence_section_decoder::ExecuteSequence<
        crate::decoding::errors::DecompressBlockError,
    > for &mut SequenceExecutor<'_>
{
    #[inline(always)]
    fn execute<const NEW_OFFSETS: bool>(
        &mut self,
        seq: Sequence,
    ) -> Result<(), crate::decoding::errors::DecompressBlockError> {
        SequenceExecutor::execute::<NEW_OFFSETS>(self, seq)
            .map_err(crate::decoding::errors::DecompressBlockError::ExecuteSequencesError)
    }
}

/// Executes sequences directly into the output while decoding in place (see
/// [`DecodeBuffer::start_in_place`]), when there is room for the whole block. Each sequence
/// is checked once and then copied in chunks that may run past its end, into the room that is
/// left after the block.
///
/// Like libzstd, the state used for every sequence is a few pointers: where the next byte goes,
/// the limits for the block and the window, and the literals left.
pub struct InPlaceSequenceExecutor<'a> {
    buffer: &'a mut DecodeBuffer,
    /// Where the next byte is written
    op: *mut u8,
    /// The block must not be decoded past this
    limit: *const u8,
    /// Offsets can't reach before this (except into a dictionary)
    window_start: *const u8,
    /// The next literal
    literals_ptr: *const u8,
    /// The end of the literals, followed by at least [`WILDCOPY_OVERLENGTH`] more bytes
    literals_end: *const u8,
    /// The most recent offsets, written back by `finish`
    rep: [u32; 3],
    offset_hist: &'a mut [u32; 3],
    // Only needed for errors and the end of the block
    out: *mut u8,
    block_start: usize,
    max_block_decoded_len: usize,
    literals: &'a [u8],
}

impl<'a> InPlaceSequenceExecutor<'a> {
    /// `literals[..literals_len]` are the literals of the block, the rest of `literals` must be at
    /// least [`WILDCOPY_OVERLENGTH`] bytes. Returns `None` if the buffer is not decoding in place
    /// or has no room for the whole block.
    #[inline(always)]
    pub fn new(
        buffer: &'a mut DecodeBuffer,
        literals: &'a [u8],
        literals_len: usize,
        offset_hist: &'a mut [u32; 3],
        max_block_decoded_len: usize,
    ) -> Option<Self> {
        assert!(literals_len + WILDCOPY_OVERLENGTH <= literals.len());
        let (out, end, window_start) = buffer.in_place_room(max_block_decoded_len)?;
        // SAFETY: the output has room for the block and WILDCOPY_OVERLENGTH more bytes after
        // `end`, the window starts before `end`, and the literals are within `literals`
        unsafe {
            Some(InPlaceSequenceExecutor {
                buffer,
                op: out.add(end),
                limit: out.add(end + max_block_decoded_len),
                window_start: out.add(window_start),
                literals_ptr: literals.as_ptr(),
                literals_end: literals.as_ptr().add(literals_len),
                rep: *offset_hist,
                offset_hist,
                out,
                block_start: end,
                max_block_decoded_len,
                literals: &literals[..literals_len],
            })
        }
    }

    /// Copy the literals of `seq` and then its match to the end of the output. With
    /// `NEW_OFFSETS`, most sequences are expected to have a new offset (see [`offset_history`]).
    #[inline(always)]
    pub fn execute<const NEW_OFFSETS: bool>(
        &mut self,
        seq: Sequence,
    ) -> Result<(), ExecuteSequencesError> {
        let ll = seq.ll as usize;
        let ml = seq.ml as usize;
        // Checked in the same order as SequenceExecutor, to fail with the same errors
        if ll + ml > self.limit as usize - self.op as usize {
            return Err(self.too_many_bytes(ll + ml));
        }
        if ll > self.literals_end as usize - self.literals_ptr as usize {
            return Err(self.not_enough_literals(ll));
        }
        // SAFETY: the literals are read within `literals`, which has WILDCOPY_OVERLENGTH bytes
        // after their end (checked in new), at most `ll` before it (checked above). They are
        // written within the room for the block and WILDCOPY_OVERLENGTH more bytes (new checked
        // there is room for that and the block doesn't grow past the limit, checked above).
        unsafe {
            wildcopy(self.op, self.literals_ptr, ll);
            self.op = self.op.add(ll);
            self.literals_ptr = self.literals_ptr.add(ll);
        }

        let offset = offset_history::<NEW_OFFSETS>(seq.of, seq.ll, &mut self.rep) as usize;
        if offset == 0 {
            return Err(ExecuteSequencesError::ZeroOffset);
        }
        if offset <= self.op as usize - self.window_start as usize {
            // SAFETY: the match is copied from within the window, everything up to `op` has been
            // written. The bytes written are within the room for the block and
            // WILDCOPY_OVERLENGTH more bytes (as for the literals).
            unsafe {
                copy_match_to(self.op, offset, ml);
                self.op = self.op.add(ml);
            }
            Ok(())
        } else {
            self.repeat_from_dict(offset, ml)
        }
    }

    /// How much of the output has been decoded
    fn end(&self) -> usize {
        self.op as usize - self.out as usize
    }

    #[cold]
    #[inline(never)]
    fn too_many_bytes(&self, amount: usize) -> ExecuteSequencesError {
        ExecuteSequencesError::TooManyBytesGenerated {
            max: self.max_block_decoded_len,
            decoded: self.end() - self.block_start + amount,
        }
    }

    #[cold]
    #[inline(never)]
    fn not_enough_literals(&self, amount: usize) -> ExecuteSequencesError {
        let copied = self.literals_ptr as usize - self.literals.as_ptr() as usize;
        ExecuteSequencesError::NotEnoughBytesForSequence {
            wanted: copied + amount,
            have: self.literals.len(),
        }
    }

    /// Matches that reach before the window go into the dictionary, or are an error
    #[cold]
    #[inline(never)]
    fn repeat_from_dict(&mut self, offset: usize, ml: usize) -> Result<(), ExecuteSequencesError> {
        // SAFETY: everything up to `end` has been written, within the room for the block
        unsafe { self.buffer.set_in_place_end(self.end()) };
        self.buffer.repeat(offset, ml)?;
        // The block stays within the room, so the output wasn't moved, but take the pointer anew
        let (out, end, window_start) = self
            .buffer
            .in_place_room(0)
            .expect("still decoding in place");
        // SAFETY: `end` is the length of the output and the window starts before it
        unsafe {
            self.out = out;
            self.op = out.add(end);
            self.window_start = out.add(window_start);
        }
        Ok(())
    }

    /// Copy the literals left over after the last sequence.
    pub fn finish(self) -> Result<(), ExecuteSequencesError> {
        // SAFETY: everything up to `end` has been written, within the room for the block
        unsafe { self.buffer.set_in_place_end(self.end()) };
        *self.offset_hist = self.rep;
        let copied = self.literals_ptr as usize - self.literals.as_ptr() as usize;
        let rest = &self.literals[copied..];
        let decoded = self.end() - self.block_start + rest.len();
        if decoded > self.max_block_decoded_len {
            return Err(ExecuteSequencesError::TooManyBytesGenerated {
                max: self.max_block_decoded_len,
                decoded,
            });
        }
        self.buffer.push(rest);
        Ok(())
    }
}

impl
    crate::decoding::sequence_section_decoder::ExecuteSequence<
        crate::decoding::errors::DecompressBlockError,
    > for &mut InPlaceSequenceExecutor<'_>
{
    #[inline(always)]
    fn execute<const NEW_OFFSETS: bool>(
        &mut self,
        seq: Sequence,
    ) -> Result<(), crate::decoding::errors::DecompressBlockError> {
        InPlaceSequenceExecutor::execute::<NEW_OFFSETS>(self, seq)
            .map_err(crate::decoding::errors::DecompressBlockError::ExecuteSequencesError)
    }
}

/// Update the most recently used offsets to reflect the provided offset value, and return the
/// "actual" offset needed because offsets are not stored in a raw way, some transformations are needed
/// before you get a functional number.
#[cfg(any(test, debug_assertions))]
#[inline(always)]
pub(crate) fn do_offset_history(offset_value: u32, lit_len: u32, scratch: &mut [u32; 3]) -> u32 {
    offset_history::<false>(offset_value, lit_len, scratch)
}

/// [`do_offset_history`], with `NEW_OFFSETS` for blocks where most sequences have a new offset.
///
/// For those (text, for example), like libzstd, a branch for new offsets: it is well predicted
/// and saves the selects of the repeat offsets, which on x86-64 cost about 20 instructions per
/// sequence. Where repeat offsets are frequent (in binaries about one sequence in three) the
/// branch is mispredicted so often that the selects are faster.
#[inline(always)]
pub(crate) fn offset_history<const NEW_OFFSETS: bool>(
    offset_value: u32,
    lit_len: u32,
    scratch: &mut [u32; 3],
) -> u32 {
    if NEW_OFFSETS && offset_value > 3 {
        let offset = offset_value - 3;
        *scratch = [offset, scratch[0], scratch[1]];
        return offset;
    }
    repeat_offset_history(offset_value, lit_len, scratch)
}

/// [`do_offset_history`] without branches, for repeat offsets and new ones
#[inline(always)]
fn repeat_offset_history(offset_value: u32, lit_len: u32, scratch: &mut [u32; 3]) -> u32 {
    // Without branches (which repeat offset is used is hard to predict), only selects. A repeat
    // offset is an index into the history, shifted by one without literals: 1 means the second
    // most recent offset, 2 the third and 3 the most recent minus one.
    let [r0, r1, r2] = *scratch;
    let is_new = offset_value > 3;
    let idx = offset_value.wrapping_sub(1) + u32::from(lit_len == 0);
    let repeat = if idx == 1 { r1 } else { r0 };
    let repeat = if idx == 2 { r2 } else { repeat };
    // A malformed dictionary can seed scratch[0] with 0; saturate so this
    // resolves to 0 (rejected upstream as ZeroOffset) instead of
    // underflowing. See #115.
    let repeat = if idx == 3 {
        r0.saturating_sub(1)
    } else {
        repeat
    };
    let actual_offset = if is_new { offset_value - 3 } else { repeat };
    // The offset used moves to the front, the ones before it move back by one (a new offset
    // moves all back, like the repeat offsets at index 2 and 3)
    let shift_from_1 = is_new || idx >= 2;
    let shift_from_0 = is_new || idx >= 1;
    *scratch = [
        actual_offset,
        if shift_from_0 { r0 } else { r1 },
        if shift_from_1 { r1 } else { r2 },
    ];
    actual_offset
}

#[cfg(test)]
mod tests {
    use super::do_offset_history;

    /// The rules of the format, written out case by case
    fn offset_history_reference(offset_value: u32, lit_len: u32, scratch: &mut [u32; 3]) -> u32 {
        let actual_offset = match (offset_value, lit_len > 0) {
            (1..=3, true) => scratch[offset_value as usize - 1],
            (1..=2, false) => scratch[offset_value as usize],
            (3, false) => scratch[0].saturating_sub(1),
            _ => offset_value - 3,
        };
        match (offset_value, lit_len > 0) {
            (1, true) => {}
            (1, false) | (2, true) => {
                scratch[1] = scratch[0];
                scratch[0] = actual_offset;
            }
            _ => {
                scratch[2] = scratch[1];
                scratch[1] = scratch[0];
                scratch[0] = actual_offset;
            }
        }
        actual_offset
    }

    #[test]
    fn offset_history_matches_reference() {
        for offset_value in 1..8 {
            for lit_len in 0..3 {
                for start in [[1, 2, 3], [7, 7, 9], [0, 4, 8], [5, 0, 0]] {
                    let mut a = start;
                    let mut b = start;
                    assert_eq!(
                        do_offset_history(offset_value, lit_len, &mut a),
                        offset_history_reference(offset_value, lit_len, &mut b),
                    );
                    assert_eq!(a, b, "{offset_value} {lit_len} {start:?}");
                }
            }
        }
    }

    #[test]
    fn repeat_offset_minus_one_with_zero_history_does_not_underflow() {
        // A malformed dictionary can seed offset history slot 0 with 0. With
        // literal length 0 and offset code 3 ("repeat the most recent offset,
        // minus one"), `scratch[0] - 1` must not underflow; it should resolve to
        // 0, which the caller rejects as ExecuteSequencesError::ZeroOffset rather
        // than panicking (debug) or wrapping to u32::MAX (release). See #115.
        let mut scratch = [0u32, 4, 8];
        assert_eq!(do_offset_history(3, 0, &mut scratch), 0);
    }
}

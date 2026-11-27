use super::decode_buffer::{copy_match, wildcopy, DecodeBuffer, WILDCOPY_OVERLENGTH};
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

    /// Copy the literals of `seq` and then its match to the end of the buffer.
    #[inline(always)]
    pub fn execute(&mut self, seq: Sequence) -> Result<(), ExecuteSequencesError> {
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

        let actual_offset = do_offset_history(seq.of, seq.ll, self.offset_hist);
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
    fn execute(
        &mut self,
        seq: Sequence,
    ) -> Result<(), crate::decoding::errors::DecompressBlockError> {
        SequenceExecutor::execute(self, seq)
            .map_err(crate::decoding::errors::DecompressBlockError::ExecuteSequencesError)
    }
}

/// Executes sequences directly into the output while decoding in place (see
/// [`DecodeBuffer::start_in_place`]), when there is room for the whole block. Each sequence
/// is checked once and then copied in chunks that may run past its end, into the room that is
/// left after the block.
pub struct InPlaceSequenceExecutor<'a> {
    buffer: &'a mut DecodeBuffer,
    out: *mut u8,
    /// End of the decoded data in `out`
    end: usize,
    /// Where the window starts in `out`, offsets can't reach before it (except into a dictionary)
    window_start: usize,
    /// Where the block started in `out`
    block_start: usize,
    max_block_decoded_len: usize,
    /// The literals of the block, followed by at least [`WILDCOPY_OVERLENGTH`] more bytes
    literals: &'a [u8],
    literals_len: usize,
    literals_copied: usize,
    offset_hist: &'a mut [u32; 3],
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
        Some(InPlaceSequenceExecutor {
            buffer,
            out,
            end,
            window_start,
            block_start: end,
            max_block_decoded_len,
            literals,
            literals_len,
            literals_copied: 0,
            offset_hist,
        })
    }

    /// Copy the literals of `seq` and then its match to the end of the output.
    #[inline(always)]
    pub fn execute(&mut self, seq: Sequence) -> Result<(), ExecuteSequencesError> {
        let ll = seq.ll as usize;
        let ml = seq.ml as usize;
        // Checked in the same order as SequenceExecutor, to fail with the same errors
        let decoded = self.end - self.block_start + ll + ml;
        if decoded > self.max_block_decoded_len {
            return Err(ExecuteSequencesError::TooManyBytesGenerated {
                max: self.max_block_decoded_len,
                decoded,
            });
        }
        let literals_end = self.literals_copied + ll;
        if literals_end > self.literals_len {
            return Err(ExecuteSequencesError::NotEnoughBytesForSequence {
                wanted: literals_end,
                have: self.literals_len,
            });
        }
        // SAFETY: the literals are read within `literals`, which has WILDCOPY_OVERLENGTH bytes
        // after the ones copied (checked above and in new). They are written within the room for
        // the block and WILDCOPY_OVERLENGTH more bytes (new checked there is room for that and
        // the block doesn't grow larger, checked above).
        unsafe {
            wildcopy(
                self.out.add(self.end),
                self.literals.as_ptr().add(self.literals_copied),
                ll,
            );
        }
        self.end += ll;
        self.literals_copied = literals_end;

        let offset = do_offset_history(seq.of, seq.ll, self.offset_hist) as usize;
        if offset == 0 {
            return Err(ExecuteSequencesError::ZeroOffset);
        }
        if offset <= self.end - self.window_start {
            // SAFETY: the match is copied from within the window, everything up to the end
            // of the output has been written. The bytes written are within the room for the block
            // and WILDCOPY_OVERLENGTH more bytes (as for the literals).
            unsafe { copy_match(self.out, self.end, offset, ml) };
            self.end += ml;
            Ok(())
        } else {
            self.repeat_from_dict(offset, ml)
        }
    }

    /// Matches that reach before the window go into the dictionary, or are an error
    #[cold]
    #[inline(never)]
    fn repeat_from_dict(&mut self, offset: usize, ml: usize) -> Result<(), ExecuteSequencesError> {
        self.sync();
        self.buffer.repeat(offset, ml)?;
        // The block stays within the room, so the output wasn't moved, but take the pointer anew
        let (out, end, _) = self
            .buffer
            .in_place_room(0)
            .expect("still decoding in place");
        self.out = out;
        self.end = end;
        Ok(())
    }

    /// Makes the output as long as what has been decoded
    #[inline(always)]
    fn sync(&mut self) {
        // SAFETY: everything up to `end` has been written, within the room for the block
        unsafe { self.buffer.set_in_place_end(self.end) };
    }

    /// Copy the literals left over after the last sequence.
    pub fn finish(mut self) -> Result<(), ExecuteSequencesError> {
        self.sync();
        let rest = &self.literals[self.literals_copied..self.literals_len];
        let decoded = self.end - self.block_start + rest.len();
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
    fn execute(
        &mut self,
        seq: Sequence,
    ) -> Result<(), crate::decoding::errors::DecompressBlockError> {
        InPlaceSequenceExecutor::execute(self, seq)
            .map_err(crate::decoding::errors::DecompressBlockError::ExecuteSequencesError)
    }
}

/// Update the most recently used offsets to reflect the provided offset value, and return the
/// "actual" offset needed because offsets are not stored in a raw way, some transformations are needed
/// before you get a functional number.
#[inline(always)]
pub(crate) fn do_offset_history(offset_value: u32, lit_len: u32, scratch: &mut [u32; 3]) -> u32 {
    if offset_value > 3 {
        // A new offset, the common case
        let actual_offset = offset_value - 3;
        scratch[2] = scratch[1];
        scratch[1] = scratch[0];
        scratch[0] = actual_offset;
        return actual_offset;
    }
    // A repeat offset. Without literals, the repeat offsets are shifted by one: 1 means the
    // second most recent offset, 2 the third and 3 the most recent minus one.
    let idx = (offset_value - 1 + u32::from(lit_len == 0)) as usize;
    let actual_offset = match idx {
        0..=2 => scratch[idx],
        // A malformed dictionary can seed scratch[0] with 0; saturate so this
        // resolves to 0 (rejected upstream as ZeroOffset) instead of
        // underflowing. See #115.
        _ => scratch[0].saturating_sub(1),
    };
    // The offset used moves to the front
    if idx != 0 {
        if idx != 1 {
            scratch[2] = scratch[1];
        }
        scratch[1] = scratch[0];
        scratch[0] = actual_offset;
    }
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

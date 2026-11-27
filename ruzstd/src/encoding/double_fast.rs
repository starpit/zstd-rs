//! Match finder used for [`super::CompressionLevel::Default`].
//!
//! It follows the "double fast" strategy that the reference implementation uses for its level 3:
//! Two hash tables map the hashes of the 8 and 5 bytes at a position to the latest position with
//! that hash. The long hash finds long matches, the short hash catches the ones the long hash misses.
//! Before each lookup the most recent offset is tried, which costs nearly nothing to encode.
//!
//! In contrast to the matcher used for [`super::CompressionLevel::Fastest`] the data of all blocks
//! in the window is kept in one contiguous buffer, so matches can reach back into earlier blocks.

use alloc::vec::Vec;
use core::convert::TryInto;

use super::Sequence;
use crate::common::MAX_BLOCK_SIZE;

/// The reference implementation uses a window of 2 MiB for level 3
const WINDOW_LOG: u32 = 21;
const LONG_HASH_LOG: u32 = 17;
const SHORT_HASH_LOG: u32 = 16;
/// Bytes hashed for the short table
const SHORT_HASH_LEN: usize = 5;
/// Hashing reads 8 bytes at a time, positions closer than this to the end of a block are not matched
const HASH_READ_SIZE: usize = 8;
/// Controls how fast the search skips ahead in data that does not match:
/// The step grows by one for every `1 << SEARCH_STRENGTH` bytes since the last match.
const SEARCH_STRENGTH: u32 = 8;
/// How much data beyond the window is kept before it is dropped.
/// Dropping data moves the window to the front of the buffer, so it is done in batches.
const COMPACTION_SLACK: usize = 4 * MAX_BLOCK_SIZE as usize;

pub(crate) struct DoubleFastMatcher {
    /// The data in the window, followed by the block that is currently compressed
    history: Vec<u8>,
    /// Where the current block starts in `history`
    block_start: usize,
    /// Maps the hash of the 8 bytes at a position to the last position (in `history`) with that hash.
    /// These are just hints and have to be checked against the actual data.
    long_table: Vec<u32>,
    /// Like `long_table` but for the first [`SHORT_HASH_LEN`] bytes
    short_table: Vec<u32>,
    /// Offsets of the two most recent matches, tried first since they are cheap to encode.
    /// These might not be exactly what the encoder's offset history contains, but
    /// they don't need to be, they are only used to look for matches.
    recent_offsets: [usize; 2],
}

impl DoubleFastMatcher {
    pub(crate) fn new() -> Self {
        Self {
            history: Vec::new(),
            block_start: 0,
            // Allocated on first reset so users of other levels don't pay for them
            long_table: Vec::new(),
            short_table: Vec::new(),
            recent_offsets: [1, 4],
        }
    }

    pub(crate) fn window_size(&self) -> usize {
        1 << WINDOW_LOG
    }

    /// Prepares the matcher for a new frame
    pub(crate) fn reset(&mut self) {
        self.history.clear();
        self.block_start = 0;
        self.long_table.clear();
        self.long_table.resize(1 << LONG_HASH_LOG, 0);
        self.short_table.clear();
        self.short_table.resize(1 << SHORT_HASH_LOG, 0);
        self.recent_offsets = [1, 4];
    }

    /// The block that was last added with [`DoubleFastMatcher::add_block`]
    pub(crate) fn current_block(&self) -> &[u8] {
        &self.history[self.block_start..]
    }

    /// Appends the next block to the history. It is matched by the next call to
    /// [`DoubleFastMatcher::start_matching`] or [`DoubleFastMatcher::skip_matching`].
    pub(crate) fn add_block(&mut self, block: &[u8]) {
        assert!(block.len() <= COMPACTION_SLACK);
        let window_size = self.window_size();
        if self.history.len() + block.len() > window_size + COMPACTION_SLACK {
            let drop = self.history.len() - window_size;
            self.history.drain(..drop);
            // Positions before the new start of the history saturate to 0, which is a valid
            // (if mostly useless) hint.
            for pos in self
                .long_table
                .iter_mut()
                .chain(self.short_table.iter_mut())
            {
                *pos = pos.saturating_sub(drop as u32);
            }
        }
        self.block_start = self.history.len();
        self.history.extend_from_slice(block);
    }

    /// Indexes the current block for future matches without generating sequences for it
    pub(crate) fn skip_matching(&mut self) {
        let end = self.history.len();
        let Self {
            history,
            long_table,
            short_table,
            ..
        } = self;
        for pos in self.block_start..end.saturating_sub(HASH_READ_SIZE) {
            long_table[hash_long(history, pos)] = pos as u32;
            short_table[hash_short(history, pos)] = pos as u32;
        }
    }

    /// Generates the sequences for the current block
    pub(crate) fn start_matching(&mut self, mut handle_sequence: impl for<'a> FnMut(Sequence<'a>)) {
        let window_size = self.window_size();
        let Self {
            history,
            block_start,
            long_table,
            short_table,
            recent_offsets,
        } = self;
        let data = history.as_slice();
        let end = data.len();
        // Positions starting at limit can't be hashed
        let limit = end.saturating_sub(HASH_READ_SIZE);
        // Whether `candidate` is a position a match for `pos` can refer to
        let in_window =
            |candidate: usize, pos: usize| candidate < pos && pos - candidate < window_size;
        // Whether `offset` is a valid offset for a match at `pos`
        let offset_valid = |offset: usize, pos: usize| offset <= pos && offset < window_size;

        // Everything before anchor has already been handed out in a sequence
        let mut anchor = *block_start;
        let mut pos = *block_start;
        while pos < limit {
            let long_hash = hash_long(data, pos);
            let short_hash = hash_short(data, pos);
            let long_candidate = long_table[long_hash] as usize;
            let short_candidate = short_table[short_hash] as usize;
            long_table[long_hash] = pos as u32;
            short_table[short_hash] = pos as u32;

            // Start of the match, its offset and its length
            let (match_start, offset, match_len);

            let rep_pos = pos + 1;
            let rep = recent_offsets[0];
            if offset_valid(rep, rep_pos)
                && read_u32(data, rep_pos - rep) == read_u32(data, rep_pos)
            {
                // The most recent offset matches one byte ahead. Checking at `pos + 1` instead of `pos`
                // guarantees the sequence has literals, which the repeat codes the encoder uses depend on.
                match_start = rep_pos;
                offset = rep;
                match_len = 4 + common_prefix_len(data, rep_pos + 4 - rep, rep_pos + 4);
            } else if in_window(long_candidate, pos)
                && read_u64(data, long_candidate) == read_u64(data, pos)
            {
                let len = 8 + common_prefix_len(data, long_candidate + 8, pos + 8);
                (match_start, offset, match_len) =
                    extend_backwards(data, anchor, long_candidate, pos, len);
            } else if in_window(short_candidate, pos)
                && read_u32(data, short_candidate) == read_u32(data, pos)
            {
                // Prefer a long match at the next position over this short match
                let next = pos + 1;
                let next_hash = hash_long(data, next);
                let next_candidate = long_table[next_hash] as usize;
                long_table[next_hash] = next as u32;
                if in_window(next_candidate, next)
                    && read_u64(data, next_candidate) == read_u64(data, next)
                {
                    let len = 8 + common_prefix_len(data, next_candidate + 8, next + 8);
                    (match_start, offset, match_len) =
                        extend_backwards(data, anchor, next_candidate, next, len);
                } else {
                    let len = 4 + common_prefix_len(data, short_candidate + 4, pos + 4);
                    (match_start, offset, match_len) =
                        extend_backwards(data, anchor, short_candidate, pos, len);
                }
            } else {
                // No match, step ahead faster the longer we did not find one
                pos += ((pos - anchor) >> SEARCH_STRENGTH) + 1;
                continue;
            }

            handle_sequence(Sequence::Triple {
                literals: &data[anchor..match_start],
                offset,
                match_len,
            });
            if offset != recent_offsets[0] {
                *recent_offsets = [offset, recent_offsets[0]];
            }
            pos = match_start + match_len;
            anchor = pos;

            if pos <= limit {
                // Index some positions inside the match, they are likely to be useful later
                let inside = match_start + 2;
                long_table[hash_long(data, inside)] = inside as u32;
                short_table[hash_short(data, inside)] = inside as u32;
                long_table[hash_long(data, pos - 2)] = (pos - 2) as u32;
                short_table[hash_short(data, pos - 1)] = (pos - 1) as u32;

                // Data often continues to match at the second most recent offset right after a match
                while pos <= limit {
                    let rep = recent_offsets[1];
                    if !offset_valid(rep, pos) || read_u32(data, pos - rep) != read_u32(data, pos) {
                        break;
                    }
                    let match_len = 4 + common_prefix_len(data, pos + 4 - rep, pos + 4);
                    recent_offsets.swap(0, 1);
                    long_table[hash_long(data, pos)] = pos as u32;
                    short_table[hash_short(data, pos)] = pos as u32;
                    handle_sequence(Sequence::Triple {
                        literals: &[],
                        offset: rep,
                        match_len,
                    });
                    pos += match_len;
                    anchor = pos;
                }
            }
        }

        if anchor < end {
            handle_sequence(Sequence::Literals {
                literals: &data[anchor..],
            });
        }
    }
}

/// Grows a match of `len` bytes between `candidate` and `pos` towards the front,
/// as long as the bytes before both match and are not already covered by a sequence.
///
/// Returns the new start, offset and length of the match.
#[inline(always)]
fn extend_backwards(
    data: &[u8],
    anchor: usize,
    mut candidate: usize,
    mut pos: usize,
    mut len: usize,
) -> (usize, usize, usize) {
    while pos > anchor && candidate > 0 && data[pos - 1] == data[candidate - 1] {
        pos -= 1;
        candidate -= 1;
        len += 1;
    }
    (pos, pos - candidate, len)
}

/// How many bytes starting at `a` and `b` are equal, without reading beyond the end of `data`.
/// `a` must be smaller than `b`.
#[inline(always)]
fn common_prefix_len(data: &[u8], a: usize, b: usize) -> usize {
    debug_assert!(a < b);
    let max = data.len().saturating_sub(b);
    let mut len = 0;
    while len + 8 <= max {
        let diff = read_u64(data, a + len) ^ read_u64(data, b + len);
        if diff != 0 {
            return len + (diff.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    while len < max && data[a + len] == data[b + len] {
        len += 1;
    }
    len
}

#[inline(always)]
fn read_u64(data: &[u8], pos: usize) -> u64 {
    u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap())
}

#[inline(always)]
fn read_u32(data: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap())
}

/// Hash of the 8 bytes at `pos`
#[inline(always)]
fn hash_long(data: &[u8], pos: usize) -> usize {
    const PRIME_8_BYTES: u64 = 0xCF1BBCDCB7A56463;
    (read_u64(data, pos).wrapping_mul(PRIME_8_BYTES) >> (64 - LONG_HASH_LOG)) as usize
}

/// Hash of the [`SHORT_HASH_LEN`] bytes at `pos`
#[inline(always)]
fn hash_short(data: &[u8], pos: usize) -> usize {
    const PRIME_5_BYTES: u64 = 0xCF1BBCDCBB;
    // Shift out the bytes that are not part of the hash
    let bytes = read_u64(data, pos) << (64 - 8 * SHORT_HASH_LEN);
    (bytes.wrapping_mul(PRIME_5_BYTES) >> (64 - SHORT_HASH_LOG)) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// Runs the matcher over `blocks` and rebuilds the data from the sequences, like a decoder would
    fn roundtrip(blocks: &[&[u8]]) -> Vec<(usize, usize, usize)> {
        let mut matcher = DoubleFastMatcher::new();
        matcher.reset();
        let mut reconstructed = Vec::new();
        let mut original = Vec::new();
        let mut triples = Vec::new();
        for block in blocks {
            original.extend_from_slice(block);
            matcher.add_block(block);
            assert_eq!(matcher.current_block(), *block);
            matcher.start_matching(|seq| match seq {
                Sequence::Literals { literals } => reconstructed.extend_from_slice(literals),
                Sequence::Triple {
                    literals,
                    offset,
                    match_len,
                } => {
                    reconstructed.extend_from_slice(literals);
                    assert!(offset > 0 && offset <= reconstructed.len());
                    assert!(match_len >= 3);
                    triples.push((literals.len(), offset, match_len));
                    let start = reconstructed.len() - offset;
                    // byte by byte since the match may overlap with itself
                    for idx in start..start + match_len {
                        reconstructed.push(reconstructed[idx]);
                    }
                }
            });
            assert_eq!(reconstructed, original);
        }
        triples
    }

    #[test]
    fn finds_matches_within_a_block() {
        let triples = roundtrip(&[b"abcdefgh_abcdefgh_abcdefgh_0123456789"]);
        assert_eq!(triples, vec![(9, 9, 18)]);
    }

    #[test]
    fn finds_matches_across_blocks() {
        let phrase: Vec<u8> = (0..64u8).collect();
        let triples = roundtrip(&[&phrase, &phrase]);
        assert_eq!(triples, vec![(0, 64, 64)]);
    }

    #[test]
    fn repeat_offset_after_match() {
        // "xyzw" repeats after an interruption: the second match should reuse the offset
        let triples = roundtrip(&[b"0123456789abcdef!0123456789ab?def!0123"]);
        // The first match ends at the '?', the following ones continue with the same offset
        assert!(triples.iter().all(|t| t.1 == 17), "{:?}", triples);
    }

    #[test]
    fn short_and_empty_blocks() {
        roundtrip(&[b"", b"a", b"abcdefg", b"abcdefgh", b"abcdefghabcdefgh", b""]);
    }

    #[test]
    fn runs_of_one_byte() {
        let zeros = vec![0u8; 100_000];
        let triples = roundtrip(&[&zeros]);
        assert_eq!(triples, vec![(1, 1, 99_999)]);
    }

    #[test]
    fn window_is_respected_and_compaction_keeps_matches_valid() {
        // Pseudo random data so matches only occur where we put them
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut random = |len: usize| {
            let mut data = Vec::with_capacity(len);
            while data.len() < len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                data.extend_from_slice(&state.to_le_bytes());
            }
            data.truncate(len);
            data
        };
        let block_size = MAX_BLOCK_SIZE as usize;
        let first = random(block_size);
        let mut blocks = vec![first.clone()];
        // Enough data to push `first` out of the window and to force at least one compaction
        for _ in 0..(1 << WINDOW_LOG) / block_size + COMPACTION_SLACK / block_size + 1 {
            blocks.push(random(block_size));
        }
        // A copy of a recent block must be found again, the copy of `first` must not
        let recent = blocks[blocks.len() - 2].clone();
        blocks.push(recent);
        blocks.push(first);
        let block_refs: Vec<&[u8]> = blocks.iter().map(|b| b.as_slice()).collect();

        let mut matcher = DoubleFastMatcher::new();
        matcher.reset();
        let mut total = 0;
        for (idx, block) in block_refs.iter().enumerate() {
            matcher.add_block(block);
            let mut matched = 0;
            matcher.start_matching(|seq| {
                if let Sequence::Triple {
                    offset, match_len, ..
                } = seq
                {
                    assert!(offset < matcher_window());
                    matched += match_len;
                }
            });
            total += block.len();
            if idx == block_refs.len() - 2 {
                assert!(
                    matched > block_size - 64,
                    "copy of a recent block not found"
                );
            }
            if idx == block_refs.len() - 1 {
                assert!(matched < 64, "match beyond the window");
            }
        }
        assert!(matcher.history.len() <= (1 << WINDOW_LOG) + COMPACTION_SLACK);
        assert!(total > matcher.history.len(), "history was never compacted");

        fn matcher_window() -> usize {
            1 << WINDOW_LOG
        }
    }
}

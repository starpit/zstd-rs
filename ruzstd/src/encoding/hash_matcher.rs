//! Match finders used for [`super::CompressionLevel::Fastest`] and [`super::CompressionLevel::Default`].
//!
//! They follow the "fast" and "double fast" strategies the reference implementation uses for its
//! levels 1 and 3:
//! * Fast: one hash table maps the hash of the first 7 bytes at a position to the latest position
//!   with that hash.
//! * Double fast: two hash tables for the first 8 and 5 bytes. The long hash finds long matches,
//!   the short hash catches the ones the long hash misses.
//!
//! Before each lookup the most recent offset is tried, which costs nearly nothing to encode. When
//! nothing matches, the search skips ahead faster and faster, so incompressible data is cheap.
//!
//! The data of all blocks in the window is kept in one contiguous buffer, so matches can reach
//! back into earlier blocks.

use alloc::vec::Vec;
use core::convert::TryInto;

use super::{BlockSequences, Sequence};
use crate::common::MAX_BLOCK_SIZE;

/// Which of the strategies a [`HashMatcher`] uses
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Strategy {
    /// Like level 1 of the reference implementation
    Fast,
    /// Like level 3 of the reference implementation
    DoubleFast,
    /// Hash chains with lazy matching, like level 7 of the reference implementation
    Lazy,
    /// Hash chains with lazy matching two positions ahead, like level 11 of the reference implementation
    Lazy2,
}

/// The parameters of a strategy. These are constants so the matching loop is compiled
/// for each strategy and the double fast parts disappear from the fast one.
trait Params {
    const WINDOW_LOG: u32;
    /// Size of the (short) hash table
    const HASH_LOG: u32;
    /// Bytes hashed for the (short) hash table
    const HASH_LEN: usize;
    /// Size of the hash table over 8 bytes. 0 if there is none.
    const LONG_HASH_LOG: u32;
    /// The step of the search grows by one for every `1 << SEARCH_STRENGTH` bytes since the last match
    const SEARCH_STRENGTH: u32;
}

/// Level 1: `{ windowLog 19, hashLog 14, minMatch 7, ZSTD_fast }`
struct FastParams;
impl Params for FastParams {
    const WINDOW_LOG: u32 = 19;
    const HASH_LOG: u32 = 14;
    const HASH_LEN: usize = 7;
    const LONG_HASH_LOG: u32 = 0;
    const SEARCH_STRENGTH: u32 = 7;
}

/// Level 3: `{ windowLog 21, chainLog 16, hashLog 17, minMatch 5, ZSTD_dfast }`
struct DoubleFastParams;
impl Params for DoubleFastParams {
    const WINDOW_LOG: u32 = 21;
    const HASH_LOG: u32 = 16;
    const HASH_LEN: usize = 5;
    const LONG_HASH_LOG: u32 = 17;
    const SEARCH_STRENGTH: u32 = 8;
}

/// The parameters of the strategies that search hash chains
trait ChainParams: Params {
    /// Size of the chain table, which links each position to the previous one with the same hash
    const CHAIN_LOG: u32;
    /// Up to `1 << SEARCH_LOG` positions of a chain are compared
    const SEARCH_LOG: u32;
    /// How many positions ahead lazy matching looks for a better match (1 or 2)
    const DEPTH: u32;
}

/// Level 7: `{ windowLog 21, chainLog 19, hashLog 20, searchLog 4, minMatch 5, ZSTD_lazy }`
struct LazyParams;
impl Params for LazyParams {
    const WINDOW_LOG: u32 = 21;
    const HASH_LOG: u32 = 20;
    const HASH_LEN: usize = 5;
    const LONG_HASH_LOG: u32 = 0;
    const SEARCH_STRENGTH: u32 = 8;
}
impl ChainParams for LazyParams {
    const CHAIN_LOG: u32 = 19;
    const SEARCH_LOG: u32 = 4;
    const DEPTH: u32 = 1;
}

/// Level 11: `{ windowLog 22, chainLog 21, hashLog 22, searchLog 6, minMatch 5, ZSTD_lazy2 }`
struct Lazy2Params;
impl Params for Lazy2Params {
    const WINDOW_LOG: u32 = 22;
    const HASH_LOG: u32 = 22;
    const HASH_LEN: usize = 5;
    const LONG_HASH_LOG: u32 = 0;
    const SEARCH_STRENGTH: u32 = 8;
}
impl ChainParams for Lazy2Params {
    const CHAIN_LOG: u32 = 21;
    const SEARCH_LOG: u32 = 6;
    const DEPTH: u32 = 2;
}

/// Hashing reads 8 bytes at a time, positions closer than this to the end of a block are not matched
const HASH_READ_SIZE: usize = 8;
/// Dropping data that left the window moves the window to the front of the buffer, so it is only
/// done once the buffer holds this many times the window size. This way each byte is moved
/// about `1 / (COMPACTION_FACTOR - 1)` times.
const COMPACTION_FACTOR: usize = 2;

pub(crate) struct HashMatcher {
    strategy: Strategy,
    /// The data in the window, followed by the block that is currently compressed and input that
    /// was read ahead (`block_end..filled`). Bytes after `filled` are just buffer space.
    history: Vec<u8>,
    /// Where the current block starts in `history`
    block_start: usize,
    /// Where the current block ends in `history`
    block_end: usize,
    /// How much of `history` holds data
    filled: usize,
    /// Maps the hash of the first [`Params::HASH_LEN`] bytes at a position to the last position
    /// (in `history`) with that hash. These are just hints and have to be checked against the data.
    table: Vec<u32>,
    /// Like `table` but for 8 bytes, only used by [`Strategy::DoubleFast`]
    long_table: Vec<u32>,
    /// Only used by the lazy strategies: at `pos & mask` the previous position with the same hash as `pos`
    chain_table: Vec<u32>,
    /// Only used by the lazy strategies: positions from here on are not in the hash chains yet
    next_to_insert: usize,
    /// Offsets of the two most recent matches, tried first since they are cheap to encode.
    /// These might not be exactly what the encoder's offset history contains, but
    /// they don't need to be, they are only used to look for matches.
    recent_offsets: [usize; 2],
}

impl HashMatcher {
    pub(crate) fn new() -> Self {
        Self {
            strategy: Strategy::Fast,
            history: Vec::new(),
            block_start: 0,
            block_end: 0,
            filled: 0,
            // Allocated on reset so only the tables that are needed are allocated
            table: Vec::new(),
            long_table: Vec::new(),
            chain_table: Vec::new(),
            next_to_insert: 0,
            recent_offsets: [1, 4],
        }
    }

    pub(crate) fn window_size(&self) -> usize {
        match self.strategy {
            Strategy::Fast => 1 << FastParams::WINDOW_LOG,
            Strategy::DoubleFast => 1 << DoubleFastParams::WINDOW_LOG,
            Strategy::Lazy => 1 << LazyParams::WINDOW_LOG,
            Strategy::Lazy2 => 1 << Lazy2Params::WINDOW_LOG,
        }
    }

    /// Prepares the matcher for a new frame
    pub(crate) fn reset(&mut self, strategy: Strategy) {
        self.strategy = strategy;
        let (hash_log, long_hash_log, chain_log) = match strategy {
            Strategy::Fast => (FastParams::HASH_LOG, FastParams::LONG_HASH_LOG, 0),
            Strategy::DoubleFast => (
                DoubleFastParams::HASH_LOG,
                DoubleFastParams::LONG_HASH_LOG,
                0,
            ),
            Strategy::Lazy => (LazyParams::HASH_LOG, 0, LazyParams::CHAIN_LOG),
            Strategy::Lazy2 => (Lazy2Params::HASH_LOG, 0, Lazy2Params::CHAIN_LOG),
        };
        self.chain_table.clear();
        if chain_log > 0 {
            self.chain_table.resize(1 << chain_log, 0);
        }
        self.next_to_insert = 0;
        self.block_start = 0;
        self.block_end = 0;
        self.filled = 0;
        self.table.clear();
        self.table.resize(1 << hash_log, 0);
        self.long_table.clear();
        if long_hash_log > 0 {
            self.long_table.resize(1 << long_hash_log, 0);
        }
        self.recent_offsets = [1, 4];
    }

    /// The block that was last committed
    pub(crate) fn current_block(&self) -> &[u8] {
        &self.history[self.block_start..self.block_end]
    }

    /// Appends the next block to the history. It is matched by the next call to
    /// [`HashMatcher::start_matching`] or [`HashMatcher::skip_matching`].
    pub(crate) fn add_block(&mut self, block: &[u8]) {
        assert!(block.len() <= MAX_BLOCK_SIZE as usize);
        assert!(self.pending().is_empty());
        self.spare(block.len())[..block.len()].copy_from_slice(block);
        self.fill(block.len());
        self.commit(block.len());
    }

    /// Room for at least `min_len` more bytes of input after the data
    pub(crate) fn spare(&mut self, min_len: usize) -> &mut [u8] {
        let window_size = self.window_size();
        if self.filled + min_len > COMPACTION_FACTOR * window_size {
            // Drop what the next block can't refer to anymore. Moving the data to the front is
            // only done once the buffer holds about twice the window, so each byte moves about once.
            let mut drop = self.block_end.saturating_sub(window_size);
            if !self.chain_table.is_empty() {
                // Positions index the chain table modulo its size. Dropping a multiple of it
                // keeps every position at its slot.
                drop &= !(self.chain_table.len() - 1);
            }
            if drop > 0 {
                self.history.copy_within(drop..self.filled, 0);
                self.block_start = self.block_start.saturating_sub(drop);
                self.block_end -= drop;
                self.filled -= drop;
                // Positions before the new start of the history saturate to 0, which is a valid
                // (if mostly useless) hint.
                for pos in self
                    .table
                    .iter_mut()
                    .chain(self.long_table.iter_mut())
                    .chain(self.chain_table.iter_mut())
                {
                    *pos = pos.saturating_sub(drop as u32);
                }
                self.next_to_insert = self.next_to_insert.saturating_sub(drop);
            }
        }
        if self.history.len() < self.filled + min_len {
            // The buffer only grows (and is zeroed) up to its largest size once
            self.history.resize(self.filled + min_len, 0);
        }
        &mut self.history[self.filled..]
    }

    /// The first `len` bytes of the last [`HashMatcher::spare`] hold input now
    pub(crate) fn fill(&mut self, len: usize) {
        assert!(self.filled + len <= self.history.len());
        self.filled += len;
    }

    /// Input that is not part of a block yet
    pub(crate) fn pending(&self) -> &[u8] {
        &self.history[self.block_end..self.filled]
    }

    /// The first `len` bytes of [`HashMatcher::pending`] become the next block
    pub(crate) fn commit(&mut self, len: usize) {
        assert!(len <= self.filled - self.block_end);
        assert!(len <= MAX_BLOCK_SIZE as usize);
        self.block_start = self.block_end;
        self.block_end += len;
    }

    /// Indexes the current block for future matches without generating sequences for it
    pub(crate) fn skip_matching(&mut self) {
        match self.strategy {
            Strategy::Fast => self.skip_matching_with::<FastParams>(),
            Strategy::DoubleFast => self.skip_matching_with::<DoubleFastParams>(),
            Strategy::Lazy => self.insert_into_chains::<LazyParams>(self.block_end),
            Strategy::Lazy2 => self.insert_into_chains::<Lazy2Params>(self.block_end),
        }
    }

    fn skip_matching_with<P: Params>(&mut self) {
        let end = self.block_end;
        let Self {
            history,
            table,
            long_table,
            ..
        } = self;
        for pos in self.block_start..end.saturating_sub(HASH_READ_SIZE) {
            table[hash::<P>(history, pos)] = pos as u32;
            if P::LONG_HASH_LOG > 0 {
                long_table[hash_long::<P>(history, pos)] = pos as u32;
            }
        }
    }

    /// Generates the sequences for the current block
    pub(crate) fn start_matching(&mut self, handle_sequence: impl for<'a> FnMut(Sequence<'a>)) {
        let mut sink = CallbackSink(handle_sequence);
        match self.strategy {
            Strategy::Fast => self.start_matching_with::<FastParams>(&mut sink),
            Strategy::DoubleFast => self.start_matching_with::<DoubleFastParams>(&mut sink),
            Strategy::Lazy => self.start_matching_lazy::<LazyParams>(&mut sink),
            Strategy::Lazy2 => self.start_matching_lazy::<Lazy2Params>(&mut sink),
        }
    }

    /// Generates the sequences for the current block into `sequences`
    pub(crate) fn start_matching_into(&mut self, sequences: &mut BlockSequences) {
        sequences.reserve_literals(self.current_block().len());
        match self.strategy {
            Strategy::Fast => self.start_matching_with::<FastParams>(sequences),
            Strategy::DoubleFast => self.start_matching_with::<DoubleFastParams>(sequences),
            Strategy::Lazy => self.start_matching_lazy::<LazyParams>(sequences),
            Strategy::Lazy2 => self.start_matching_lazy::<Lazy2Params>(sequences),
        }
    }

    /// Adds the positions up to `end` (exclusive, as far as they can be hashed) to the hash chains
    fn insert_into_chains<P: ChainParams>(&mut self, end: usize) {
        let end = usize::min(end, self.block_end.saturating_sub(HASH_READ_SIZE));
        let chain_mask = (1usize << P::CHAIN_LOG) - 1;
        let table = &mut self.table[..1 << P::HASH_LOG];
        let chain_table = &mut self.chain_table[..1 << P::CHAIN_LOG];
        for pos in self.next_to_insert..end {
            let hash = hash::<P>(&self.history, pos);
            chain_table[pos & chain_mask] = table[hash];
            table[hash] = pos as u32;
        }
        self.next_to_insert = usize::max(self.next_to_insert, end);
    }

    /// The longest match for the data at `pos` among the positions in its hash chain
    /// (`ZSTD_HcFindBestMatch`), as length and offset. The length is 0 if there is none.
    #[inline(always)]
    fn find_best_match<P: ChainParams>(&mut self, pos: usize) -> (usize, usize) {
        self.insert_into_chains::<P>(pos);
        let window_size = 1usize << P::WINDOW_LOG;
        let chain_size = 1usize << P::CHAIN_LOG;
        let data = &self.history[..self.block_end];
        let end = data.len();
        let mut candidate = self.table[hash::<P>(data, pos)] as usize;
        // Chain slots of positions older than this have been reused
        let oldest_linked = pos.saturating_sub(chain_size);
        let mut best_len = 3;
        let mut best_offset = 0;
        for _ in 0..1 << P::SEARCH_LOG {
            if candidate >= pos || pos - candidate >= window_size {
                break;
            }
            // Only a match longer than the best so far is interesting, so check that byte first
            if pos + best_len < end && data[candidate + best_len] == data[pos + best_len] {
                let len = common_prefix_len(data, candidate, pos);
                if len > best_len {
                    best_len = len;
                    best_offset = pos - candidate;
                    if pos + len == end {
                        // Nothing can be longer
                        break;
                    }
                }
            }
            if candidate <= oldest_linked {
                break;
            }
            candidate = self.chain_table[candidate & (chain_size - 1)] as usize;
        }
        if best_len >= 4 {
            (best_len, best_offset)
        } else {
            (0, 0)
        }
    }

    /// The lazy strategies, following `ZSTD_compressBlock_lazy_generic` of the reference
    /// implementation: after finding a match, the next one or two positions are searched too,
    /// and a match found there is taken instead if it is worth more than its longer literals
    /// and offset cost.
    fn start_matching_lazy<P: ChainParams>(&mut self, sink: &mut impl SequenceSink) {
        let window_size = 1usize << P::WINDOW_LOG;
        let block_start = self.block_start;
        let end = self.block_end;
        let limit = end.saturating_sub(HASH_READ_SIZE);
        let offset_valid = |offset: usize, pos: usize| offset <= pos && offset < window_size;
        // The cost of an offset in bits, roughly (`ZSTD_highbit32` of the offset value)
        let offset_cost =
            |offset_value: usize| (usize::BITS - 1 - offset_value.leading_zeros()) as isize;
        // Offset values: 1 for the most recent offset, the offset + 3 for others
        const REPEAT: usize = 1;

        let mut anchor = block_start;
        let mut pos = block_start;
        while pos < limit {
            let rep = self.recent_offsets[0];
            let data = &self.history[..end];
            // The match found so far: start, length, offset and offset value
            let mut match_len = 0;
            let mut start = pos + 1;
            let mut offset = rep;
            let mut offset_value = REPEAT;
            if offset_valid(rep, pos + 1)
                && read_u32(data, pos + 1 - rep) == read_u32(data, pos + 1)
            {
                match_len = 4 + common_prefix_len(data, pos + 1 + 4 - rep, pos + 1 + 4);
            }
            let (len, found_offset) = self.find_best_match::<P>(pos);
            if len > match_len {
                match_len = len;
                start = pos;
                offset = found_offset;
                offset_value = found_offset + 3;
            }
            if match_len < 4 {
                // No match, step ahead faster the longer we did not find one
                pos += ((pos - anchor) >> P::SEARCH_STRENGTH) + 1;
                continue;
            }

            // Look for a better match at the next positions
            'lazy: while pos < limit {
                for depth in 1..=P::DEPTH {
                    if depth > 1 && pos >= limit {
                        break 'lazy;
                    }
                    pos += 1;
                    let data = &self.history[..end];
                    let rep = self.recent_offsets[0];
                    let (rep_weight, rep_bonus, search_bonus) =
                        if depth == 1 { (3, 1, 4) } else { (4, 1, 7) };
                    if offset_valid(rep, pos) && read_u32(data, pos) == read_u32(data, pos - rep) {
                        let rep_len = 4 + common_prefix_len(data, pos + 4 - rep, pos + 4);
                        let gain_rep = (rep_len * rep_weight) as isize;
                        let gain_current = (match_len * rep_weight) as isize
                            - offset_cost(offset_value)
                            + rep_bonus;
                        if gain_rep > gain_current {
                            match_len = rep_len;
                            start = pos;
                            offset = rep;
                            offset_value = REPEAT;
                        }
                    }
                    let (len, found_offset) = self.find_best_match::<P>(pos);
                    if len >= 4 {
                        let gain_found = (len * 4) as isize - offset_cost(found_offset + 3);
                        let gain_current =
                            (match_len * 4) as isize - offset_cost(offset_value) + search_bonus;
                        if gain_found > gain_current {
                            match_len = len;
                            start = pos;
                            offset = found_offset;
                            offset_value = found_offset + 3;
                            // Search on from here
                            continue 'lazy;
                        }
                    }
                }
                break;
            }

            let data = &self.history[..end];
            if offset_value != REPEAT {
                // Grow the match towards the front
                while start > anchor
                    && start > offset
                    && data[start - 1] == data[start - 1 - offset]
                {
                    start -= 1;
                    match_len += 1;
                }
                self.recent_offsets = [offset, self.recent_offsets[0]];
            }
            sink.sequence(data, anchor, start, offset, match_len);
            pos = start + match_len;
            anchor = pos;

            // Data often continues to match at the second most recent offset right after a match
            while pos <= limit {
                let rep = self.recent_offsets[1];
                if !offset_valid(rep, pos) || read_u32(data, pos - rep) != read_u32(data, pos) {
                    break;
                }
                let match_len = 4 + common_prefix_len(data, pos + 4 - rep, pos + 4);
                self.recent_offsets.swap(0, 1);
                sink.sequence(data, pos, pos, rep, match_len);
                pos += match_len;
                anchor = pos;
            }
        }

        if anchor < end {
            sink.literals(&self.history[..end], anchor);
        }
    }

    fn start_matching_with<P: Params>(&mut self, sink: &mut impl SequenceSink) {
        let window_size = 1usize << P::WINDOW_LOG;
        let Self {
            history,
            block_start,
            block_end,
            table,
            long_table,
            recent_offsets,
            ..
        } = self;
        // Matches must end in the current block, so the data read ahead is left out
        let data = &history[..*block_end];
        let end = data.len();
        // With the lengths known at compile time, the hashes are known to be in bounds
        let table = &mut table[..1 << P::HASH_LOG];
        let long_table = &mut long_table[..if P::LONG_HASH_LOG > 0 {
            1 << P::LONG_HASH_LOG
        } else {
            0
        }];
        // Positions starting at limit can't be hashed
        let limit = end.saturating_sub(HASH_READ_SIZE);
        // Whether `candidate` is a position a match for `pos` can refer to
        let in_window =
            |candidate: usize, pos: usize| candidate < pos && pos - candidate < window_size;
        // Whether `offset` is a valid offset for a match at `pos`
        let offset_valid = |offset: usize, pos: usize| offset <= pos && offset < window_size;
        let insert = |table: &mut [u32], long_table: &mut [u32], pos: usize| {
            table[hash::<P>(data, pos)] = pos as u32;
            if P::LONG_HASH_LOG > 0 {
                long_table[hash_long::<P>(data, pos)] = pos as u32;
            }
        };

        // Everything before anchor has already been handed out in a sequence
        let mut anchor = *block_start;
        let mut pos = *block_start;
        while pos < limit {
            let short_hash = hash::<P>(data, pos);
            let short_candidate = table[short_hash] as usize;
            table[short_hash] = pos as u32;
            let mut long_candidate = 0;
            if P::LONG_HASH_LOG > 0 {
                let long_hash = hash_long::<P>(data, pos);
                long_candidate = long_table[long_hash] as usize;
                long_table[long_hash] = pos as u32;
            }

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
            } else if P::LONG_HASH_LOG > 0
                && in_window(long_candidate, pos)
                && read_u64(data, long_candidate) == read_u64(data, pos)
            {
                let len = 8 + common_prefix_len(data, long_candidate + 8, pos + 8);
                (match_start, offset, match_len) =
                    extend_backwards(data, anchor, long_candidate, pos, len);
            } else if in_window(short_candidate, pos)
                && read_u32(data, short_candidate) == read_u32(data, pos)
            {
                // Prefer a long match at the next position over this short match
                let mut next_long = None;
                if P::LONG_HASH_LOG > 0 {
                    let next = pos + 1;
                    let next_hash = hash_long::<P>(data, next);
                    let next_candidate = long_table[next_hash] as usize;
                    long_table[next_hash] = next as u32;
                    if in_window(next_candidate, next)
                        && read_u64(data, next_candidate) == read_u64(data, next)
                    {
                        next_long = Some((next_candidate, next));
                    }
                }
                if let Some((next_candidate, next)) = next_long {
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
                pos += ((pos - anchor) >> P::SEARCH_STRENGTH) + 1;
                continue;
            }

            sink.sequence(data, anchor, match_start, offset, match_len);
            if offset != recent_offsets[0] {
                *recent_offsets = [offset, recent_offsets[0]];
            }
            pos = match_start + match_len;
            anchor = pos;

            if pos <= limit {
                // Index some positions inside the match, they are likely to be useful later
                insert(table, long_table, match_start + 2);
                insert(table, long_table, pos - 2);
                if P::LONG_HASH_LOG > 0 {
                    table[hash::<P>(data, pos - 1)] = (pos - 1) as u32;
                }

                // Data often continues to match at the second most recent offset right after a match
                while pos <= limit {
                    let rep = recent_offsets[1];
                    if !offset_valid(rep, pos) || read_u32(data, pos - rep) != read_u32(data, pos) {
                        break;
                    }
                    let match_len = 4 + common_prefix_len(data, pos + 4 - rep, pos + 4);
                    recent_offsets.swap(0, 1);
                    insert(table, long_table, pos);
                    sink.sequence(data, pos, pos, rep, match_len);
                    pos += match_len;
                    anchor = pos;
                }
            }
        }

        if anchor < end {
            sink.literals(data, anchor);
        }
    }
}

/// Where the matching loop puts the sequences it finds. Generic, so the loop is compiled
/// for each kind of sink without any indirection.
trait SequenceSink {
    /// A sequence with the literals `data[literals_start..literals_end]`
    fn sequence(
        &mut self,
        data: &[u8],
        literals_start: usize,
        literals_end: usize,
        offset: usize,
        match_len: usize,
    );
    /// The literals `data[start..]` at the end of the block
    fn literals(&mut self, data: &[u8], start: usize);
}

struct CallbackSink<F>(F);

impl<F: for<'a> FnMut(Sequence<'a>)> SequenceSink for CallbackSink<F> {
    #[inline(always)]
    fn sequence(
        &mut self,
        data: &[u8],
        literals_start: usize,
        literals_end: usize,
        offset: usize,
        match_len: usize,
    ) {
        (self.0)(Sequence::Triple {
            literals: &data[literals_start..literals_end],
            offset,
            match_len,
        });
    }

    #[inline(always)]
    fn literals(&mut self, data: &[u8], start: usize) {
        (self.0)(Sequence::Literals {
            literals: &data[start..],
        });
    }
}

impl SequenceSink for BlockSequences {
    #[inline(always)]
    fn sequence(
        &mut self,
        data: &[u8],
        literals_start: usize,
        literals_end: usize,
        offset: usize,
        match_len: usize,
    ) {
        self.push_sequence(data, literals_start, literals_end, offset, match_len);
    }

    #[inline(always)]
    fn literals(&mut self, data: &[u8], start: usize) {
        self.push_literals(data, start, data.len());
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

/// Hash of the first [`Params::HASH_LEN`] bytes at `pos`, for the table of size [`Params::HASH_LOG`]
#[inline(always)]
fn hash<P: Params>(data: &[u8], pos: usize) -> usize {
    // Primes used by the reference implementation for 5, 6, 7 and 8 bytes
    let prime: u64 = match P::HASH_LEN {
        5 => 889523592379,
        6 => 227718039650203,
        7 => 58295818150454627,
        _ => 0xCF1BBCDCB7A56463,
    };
    // Shift out the bytes that are not part of the hash
    let bytes = read_u64(data, pos) << (64 - 8 * P::HASH_LEN);
    (bytes.wrapping_mul(prime) >> (64 - P::HASH_LOG)) as usize
}

/// Hash of the 8 bytes at `pos`, for the table of size [`Params::LONG_HASH_LOG`]
#[inline(always)]
fn hash_long<P: Params>(data: &[u8], pos: usize) -> usize {
    const PRIME_8_BYTES: u64 = 0xCF1BBCDCB7A56463;
    (read_u64(data, pos).wrapping_mul(PRIME_8_BYTES) >> (64 - P::LONG_HASH_LOG)) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const STRATEGIES: [Strategy; 4] = [
        Strategy::Fast,
        Strategy::DoubleFast,
        Strategy::Lazy,
        Strategy::Lazy2,
    ];

    /// Runs the matcher over `blocks` and rebuilds the data from the sequences, like a decoder would
    fn roundtrip(strategy: Strategy, blocks: &[&[u8]]) -> Vec<(usize, usize, usize)> {
        let mut matcher = HashMatcher::new();
        matcher.reset(strategy);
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
        for strategy in STRATEGIES {
            let triples = roundtrip(strategy, &[b"abcdefgh_abcdefgh_abcdefgh_0123456789"]);
            assert_eq!(triples, vec![(9, 9, 18)]);
        }
    }

    #[test]
    fn finds_matches_across_blocks() {
        for strategy in STRATEGIES {
            let phrase: Vec<u8> = (0..64u8).collect();
            let triples = roundtrip(strategy, &[&phrase, &phrase]);
            assert_eq!(triples, vec![(0, 64, 64)]);
        }
    }

    #[test]
    fn repeat_offset_after_match() {
        for strategy in STRATEGIES {
            // "xyzw" repeats after an interruption: the second match should reuse the offset
            let triples = roundtrip(strategy, &[b"0123456789abcdef!0123456789ab?def!0123"]);
            // The first match ends at the '?', the following ones continue with the same offset
            assert!(triples.iter().all(|t| t.1 == 17), "{:?}", triples);
        }
    }

    #[test]
    fn short_and_empty_blocks() {
        for strategy in STRATEGIES {
            roundtrip(
                strategy,
                &[b"", b"a", b"abcdefg", b"abcdefgh", b"abcdefghabcdefgh", b""],
            );
        }
    }

    #[test]
    fn runs_of_one_byte() {
        for strategy in STRATEGIES {
            let zeros = vec![0u8; 100_000];
            let triples = roundtrip(strategy, &[&zeros]);
            assert_eq!(triples, vec![(1, 1, 99_999)]);
        }
    }

    #[test]
    fn matches_end_before_the_data_read_ahead() {
        for strategy in STRATEGIES {
            let mut matcher = HashMatcher::new();
            matcher.reset(strategy);
            let data: Vec<u8> = b"0123456789abcdefghij".repeat(100);
            matcher.spare(data.len())[..data.len()].copy_from_slice(&data);
            matcher.fill(data.len());
            let mut offset = 0;
            for block_len in [7, 100, 1, 500, 1392] {
                matcher.commit(block_len);
                assert_eq!(matcher.current_block(), &data[offset..offset + block_len]);
                let mut covered = 0;
                matcher.start_matching(|seq| match seq {
                    Sequence::Literals { literals } => covered += literals.len(),
                    Sequence::Triple {
                        literals,
                        match_len,
                        ..
                    } => covered += literals.len() + match_len,
                });
                assert_eq!(covered, block_len, "{:?}", strategy);
                offset += block_len;
                assert_eq!(matcher.pending(), &data[offset..]);
            }
        }
    }

    #[test]
    fn window_is_respected_and_compaction_keeps_matches_valid() {
        for strategy in STRATEGIES {
            window_is_respected(strategy);
        }
    }

    fn window_is_respected(strategy: Strategy) {
        let mut matcher = HashMatcher::new();
        matcher.reset(strategy);
        let window_size = matcher.window_size();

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
        for _ in 0..COMPACTION_FACTOR * window_size / block_size + 1 {
            blocks.push(random(block_size));
        }
        // A copy of a recent block must be found again, the copy of `first` must not
        let recent = blocks[blocks.len() - 2].clone();
        blocks.push(recent);
        blocks.push(first);

        let mut total = 0;
        for (idx, block) in blocks.iter().enumerate() {
            matcher.add_block(block);
            let mut matched = 0;
            matcher.start_matching(|seq| {
                if let Sequence::Triple {
                    offset, match_len, ..
                } = seq
                {
                    assert!(offset < window_size);
                    matched += match_len;
                }
            });
            total += block.len();
            if idx == blocks.len() - 2 {
                assert!(
                    matched > block_size - 64,
                    "{:?}: copy of a recent block not found",
                    strategy
                );
            }
            if idx == blocks.len() - 1 {
                assert!(matched < 64, "{:?}: match beyond the window", strategy);
            }
        }
        assert!(matcher.filled <= COMPACTION_FACTOR * window_size);
        assert!(total > matcher.filled, "history was never compacted");
    }
}

//! Matching algorithm used find repeated parts in the original data
//!
//! The Zstd format relies on finden repeated sequences of data and compressing these sequences as instructions to the decoder.
//! A sequence basically tells the decoder "Go back X bytes and copy Y bytes to the end of your decode buffer".
//!
//! The task here is to efficiently find matches in the already encoded data for the current suffix of the not yet encoded data.

use alloc::vec::Vec;

use super::hash_matcher::{HashMatcher, Strategy};
use super::BlockSequences;
use super::CompressionLevel;
use super::InputBuffer;
use super::Matcher;
use super::Sequence;

/// This is the default implementation of the `Matcher` trait. It allocates and reuses the buffers when possible.
///
/// Which algorithm is used to find matches depends on the [`CompressionLevel`] passed to [`Matcher::reset`].
pub struct MatchGeneratorDriver {
    vec_pool: Vec<Vec<u8>>,
    matcher: HashMatcher,
    slice_size: usize,
    /// The matcher right after the last [`Matcher::prime`], so the next frame against the same
    /// dictionary doesn't index it again
    primed: Option<HashMatcher>,
}

impl MatchGeneratorDriver {
    /// slice_size says how big the slices should be that are allocated to work with
    pub(crate) fn new(slice_size: usize) -> Self {
        Self {
            vec_pool: Vec::new(),
            matcher: HashMatcher::new(),
            slice_size,
            primed: None,
        }
    }
}

impl Matcher for MatchGeneratorDriver {
    fn reset(&mut self, level: CompressionLevel) {
        let strategy = match level {
            CompressionLevel::Uncompressed | CompressionLevel::Fastest => Strategy::Fast,
            CompressionLevel::Default => Strategy::DoubleFast,
            CompressionLevel::Better => Strategy::Lazy,
            CompressionLevel::Best => Strategy::Lazy2,
        };
        self.matcher.reset(strategy);
    }

    fn prime(&mut self, content: &[u8]) {
        self.matcher.prime_with_snapshot(content, &mut self.primed);
    }

    fn window_size(&self) -> u64 {
        self.matcher.window_size() as u64
    }

    fn get_next_space(&mut self) -> Vec<u8> {
        self.vec_pool.pop().unwrap_or_else(|| {
            let mut space = alloc::vec![0; self.slice_size];
            space.resize(space.capacity(), 0);
            space
        })
    }

    fn get_last_space(&mut self) -> &[u8] {
        self.matcher.current_block()
    }

    fn commit_space(&mut self, mut space: Vec<u8>) {
        // The matcher keeps its own contiguous copy of the window
        self.matcher.add_block(&space);
        space.resize(space.capacity(), 0);
        self.vec_pool.push(space);
    }

    fn start_matching(&mut self, handle_sequence: impl for<'a> FnMut(Sequence<'a>)) {
        self.matcher.start_matching(handle_sequence);
    }

    fn skip_matching(&mut self) {
        self.matcher.skip_matching();
    }

    fn start_matching_into(&mut self, sequences: &mut BlockSequences) {
        self.matcher.start_matching_into(sequences);
    }

    fn input_buffer(&mut self) -> Option<&mut dyn InputBuffer> {
        Some(&mut self.matcher)
    }
}

impl InputBuffer for HashMatcher {
    fn spare(&mut self, min_len: usize) -> &mut [u8] {
        HashMatcher::spare(self, min_len)
    }

    fn fill(&mut self, len: usize) {
        HashMatcher::fill(self, len)
    }

    fn pending(&self) -> &[u8] {
        HashMatcher::pending(self)
    }

    fn commit(&mut self, len: usize) {
        HashMatcher::commit(self, len)
    }
}

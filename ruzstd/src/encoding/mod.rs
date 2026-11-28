//! Structures and utilities used for compressing/encoding data into the Zstd format.

pub(crate) mod block_header;
mod block_splitter;
pub(crate) mod blocks;
mod dictionary;
pub(crate) mod frame_header;
pub(crate) mod hash_matcher;
pub(crate) mod match_generator;
pub(crate) mod util;

mod frame_compressor;
mod levels;
#[cfg(feature = "std")]
mod parallel;
pub use dictionary::EncoderDictionary;
pub use frame_compressor::FrameCompressor;
pub use match_generator::MatchGeneratorDriver;
#[cfg(feature = "std")]
pub use parallel::compress_to_vec_parallel;

use crate::io::{Read, Write};
use alloc::vec::Vec;

/// Convenience function to compress some source into a target without reusing any resources of the compressor
/// ```rust
/// use ruzstd::encoding::{compress, CompressionLevel};
/// let data: &[u8] = &[0,0,0,0,0,0,0,0,0,0,0,0];
/// let mut target = Vec::new();
/// compress(data, &mut target, CompressionLevel::Fastest);
/// ```
pub fn compress<R: Read, W: Write>(source: R, target: W, level: CompressionLevel) {
    let mut frame_enc = FrameCompressor::new(level);
    frame_enc.set_source(source);
    frame_enc.set_drain(target);
    frame_enc.compress();
}

/// Convenience function to compress some source into a Vec without reusing any resources of the compressor
/// ```rust
/// use ruzstd::encoding::{compress_to_vec, CompressionLevel};
/// let data: &[u8] = &[0,0,0,0,0,0,0,0,0,0,0,0];
/// let compressed = compress_to_vec(data, CompressionLevel::Fastest);
/// ```
pub fn compress_to_vec<R: Read>(source: R, level: CompressionLevel) -> Vec<u8> {
    let mut vec = Vec::new();
    compress(source, &mut vec, level);
    vec
}

/// The compression mode used impacts the speed of compression,
/// and resulting compression ratios. Faster compression will result
/// in worse compression ratios, and vice versa.
#[derive(Copy, Clone, Debug)]
pub enum CompressionLevel {
    /// This level does not compress the data at all, and simply wraps
    /// it in a Zstandard frame.
    Uncompressed,
    /// This level is roughly equivalent to Zstd compression level 1
    ///
    /// Uses a 512 KiB window, so the decoder needs that much memory.
    Fastest,
    /// This level is roughly equivalent to Zstd level 3,
    /// or the one used by the official compressor when no level
    /// is specified.
    ///
    /// Uses a 2 MiB window, so the decoder needs that much memory.
    Default,
    /// This level is roughly equivalent to Zstd level 7.
    ///
    /// Uses a 2 MiB window, so the decoder needs that much memory.
    Better,
    /// This level is roughly equivalent to Zstd level 11.
    ///
    /// Uses a 4 MiB window, so the decoder needs that much memory.
    Best,
}

/// Trait used by the encoder that users can use to extend the matching facilities with their own algorithm
/// making their own tradeoffs between runtime, memory usage and compression ratio
///
/// This trait operates on buffers that represent the chunks of data the matching algorithm wants to work on.
/// Each one of these buffers is referred to as a *space*. One or more of these buffers represent the window
/// the decoder will need to decode the data again.
///
/// This library asks the Matcher for a new buffer using `get_next_space` to allow reusing of allocated buffers when they are no longer part of the
/// window of data that is being used for matching.
///
/// The library fills the buffer with data that is to be compressed and commits them back to the matcher using `commit_space`.
///
/// Then it will either call `start_matching` or, if the space is deemed not worth compressing, `skip_matching` is called.
///
/// This is repeated until no more data is left to be compressed.
pub trait Matcher {
    /// Get a space where we can put data to be matched on. Will be encoded as one block. The maximum allowed size is 128 kB.
    fn get_next_space(&mut self) -> alloc::vec::Vec<u8>;
    /// Get a reference to the last commited space
    fn get_last_space(&mut self) -> &[u8];
    /// Commit a space to the matcher so it can be matched against
    fn commit_space(&mut self, space: alloc::vec::Vec<u8>);
    /// Just process the data in the last commited space for future matching
    fn skip_matching(&mut self);
    /// Process the data in the last commited space for future matching AND generate matches for the data
    fn start_matching(&mut self, handle_sequence: impl for<'a> FnMut(Sequence<'a>));
    /// Reset this matcher so it can be used for the next new frame
    fn reset(&mut self, level: CompressionLevel);
    /// Called after [`Matcher::reset`] when the frame is compressed against a dictionary: the
    /// dictionary's content precedes the frame's data, matches can refer to it. Matchers that
    /// don't implement it (the default) don't find matches in the dictionary.
    fn prime(&mut self, _content: &[u8]) {}
    /// The size of the window the decoder will need to execute all sequences produced by this matcher
    ///
    /// May change after a call to reset with a different compression level
    fn window_size(&self) -> u64;
    /// Like [`Matcher::start_matching`], but collects the sequences in `sequences`.
    ///
    /// The default implementation calls [`Matcher::start_matching`] with [`BlockSequences::push`].
    /// Matchers can implement it themselves to avoid going through a callback for every sequence.
    fn start_matching_into(&mut self, sequences: &mut BlockSequences) {
        self.start_matching(|seq| sequences.push(seq));
    }
    /// Optionally, the matcher can provide its own input buffer that the compressor reads the
    /// input into directly, see [`InputBuffer`]. This saves copying every block from a space into
    /// the matcher, and lets the compressor look ahead to decide where blocks should end.
    ///
    /// If this returns `None` (the default), blocks are handed over with
    /// [`Matcher::get_next_space`] and [`Matcher::commit_space`] instead.
    fn input_buffer(&mut self) -> Option<&mut dyn InputBuffer> {
        None
    }
}

/// An input buffer owned by a [`Matcher`], see [`Matcher::input_buffer`].
///
/// The compressor reads input into [`InputBuffer::spare`] and announces it with
/// [`InputBuffer::fill`]. Input that is not part of a block yet is [`InputBuffer::pending`].
/// [`InputBuffer::commit`] makes the first bytes of it the next block, which then takes the place
/// of a committed space: it is returned by [`Matcher::get_last_space`] and matched by
/// [`Matcher::start_matching`] or [`Matcher::skip_matching`].
pub trait InputBuffer {
    /// Room for at least `min_len` more bytes of input
    fn spare(&mut self, min_len: usize) -> &mut [u8];
    /// The first `len` bytes of the room returned by the last [`InputBuffer::spare`] now hold input
    fn fill(&mut self, len: usize);
    /// Input that was filled in but is not part of a block yet
    fn pending(&self) -> &[u8];
    /// The first `len` bytes of [`InputBuffer::pending`] become the next block. At most 128 KiB.
    fn commit(&mut self, len: usize);
}

/// The literals and sequences of a block, see [`Matcher::start_matching_into`]
pub struct BlockSequences {
    /// The first `num_literals` bytes are the literals. The buffer is longer than that, so
    /// literals can be copied in chunks that run past their end.
    literals: Vec<u8>,
    num_literals: usize,
    sequences: Vec<RawSequence>,
}

/// A sequence with the offset as the actual distance, before the encoder turns it into an offset value
#[derive(Clone, Copy)]
pub(crate) struct RawSequence {
    pub(crate) literal_len: u32,
    pub(crate) match_len: u32,
    pub(crate) offset: u32,
}

impl BlockSequences {
    /// Literals are copied in chunks of this size
    const CHUNK: usize = 16;

    pub(crate) fn new() -> Self {
        Self {
            literals: Vec::new(),
            num_literals: 0,
            sequences: Vec::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.num_literals = 0;
        self.sequences.clear();
    }

    /// Adds a sequence (or the literals at the end of the block)
    pub fn push(&mut self, sequence: Sequence<'_>) {
        match sequence {
            Sequence::Literals { literals } => self.push_literals(literals, 0, literals.len()),
            Sequence::Triple {
                literals,
                offset,
                match_len,
            } => self.push_sequence(literals, 0, literals.len(), offset, match_len),
        }
    }

    /// Adds a sequence whose literals are `data[literals_start..literals_end]`.
    /// The data after them makes copying them cheaper.
    #[inline(always)]
    pub(crate) fn push_sequence(
        &mut self,
        data: &[u8],
        literals_start: usize,
        literals_end: usize,
        offset: usize,
        match_len: usize,
    ) {
        self.push_literals(data, literals_start, literals_end);
        self.sequences.push(RawSequence {
            literal_len: (literals_end - literals_start) as u32,
            match_len: match_len as u32,
            offset: offset as u32,
        });
    }

    /// Adds `data[start..end]` to the literals
    #[inline(always)]
    pub(crate) fn push_literals(&mut self, data: &[u8], start: usize, end: usize) {
        let len = end - start;
        let pos = self.num_literals;
        if self.literals.len() < pos + len + Self::CHUNK {
            // Only grows (and zeroes) the buffer up to its largest size once
            self.literals
                .resize((pos + len + Self::CHUNK).max(2 * self.literals.len()), 0);
        }
        let chunked_len = len.next_multiple_of(Self::CHUNK);
        if start + chunked_len <= data.len() {
            // Most runs of literals are short, fixed size copies are much cheaper than calling
            // memcpy for them. The copy may write past the literals, the buffer has room for that.
            for offset in (0..chunked_len).step_by(Self::CHUNK) {
                let chunk = &data[start + offset..start + offset + Self::CHUNK];
                self.literals[pos + offset..pos + offset + Self::CHUNK].copy_from_slice(chunk);
            }
        } else {
            self.literals[pos..pos + len].copy_from_slice(&data[start..end]);
        }
        self.num_literals += len;
    }

    /// Makes room for at least `len` more literals
    pub(crate) fn reserve_literals(&mut self, len: usize) {
        let needed = self.num_literals + len + Self::CHUNK;
        if self.literals.len() < needed {
            self.literals.resize(needed, 0);
        }
    }

    pub(crate) fn literals(&self) -> &[u8] {
        &self.literals[..self.num_literals]
    }

    pub(crate) fn sequences(&self) -> &[RawSequence] {
        &self.sequences
    }
}

#[derive(PartialEq, Eq, Debug)]
/// Sequences that a [`Matcher`] can produce
pub enum Sequence<'data> {
    /// Is encoded as a sequence for the decoder sequence execution.
    ///
    /// First the literals will be copied to the decoded data,
    /// then `match_len` bytes are copied from `offset` bytes back in the decoded data
    Triple {
        literals: &'data [u8],
        offset: usize,
        match_len: usize,
    },
    /// This is returned as the last sequence in a block
    ///
    /// These literals will just be copied at the end of the sequence execution by the decoder
    Literals { literals: &'data [u8] },
}

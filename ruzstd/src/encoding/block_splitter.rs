// Parts of this file follow libzstd's lib/compress/zstd_preSplit.c and the block splitting of
// lib/compress/zstd_compress.c.
// libzstd: Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved. Used under its
// BSD license, in LICENSE-zstd (libzstd is also available under the GPLv2).

//! Decides where to end a block before compressing it, a port of the pre-splitter of the
//! reference implementation (`zstd_preSplit.c`).
//!
//! Each block gets its own entropy tables. If the statistics of the data change in the middle of a
//! full block, ending the block there lets both parts use tables that fit them better.

/// How thoroughly to look for a better place to end a block
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SplitLevel {
    /// Only compare the borders and the middle of the block (used with the fast strategy)
    Borders,
    /// Compare fingerprints of 8 KiB chunks, sampling every 43rd byte (used with the double fast strategy)
    Chunks,
    /// Like [`SplitLevel::Chunks`], but sampling every 11th pair of bytes (used with the lazy strategy)
    FineChunks,
    /// Like [`SplitLevel::Chunks`], but sampling every 5th pair of bytes (used with the lazy2 strategy)
    FinerChunks,
}

/// Only full blocks of this size are split
pub(crate) const SPLIT_BLOCK_SIZE: usize = 128 * 1024;

const THRESHOLD_PENALTY_RATE: u64 = 16;
const THRESHOLD_BASE: u64 = THRESHOLD_PENALTY_RATE - 2;
const THRESHOLD_PENALTY: u64 = 3;
const CHUNK_SIZE: usize = 8 * 1024;
const SEGMENT_SIZE: usize = 512;
/// The largest table of events a fingerprint uses
const MAX_HASH_LOG: u32 = 10;

/// How often each byte value (or hash of two bytes) occurs in some part of the data
struct Fingerprint {
    events: [u32; 1 << MAX_HASH_LOG],
    /// Only the first `1 << hash_log` events are used
    hash_log: u32,
    num_events: u64,
}

impl Fingerprint {
    fn new(hash_log: u32) -> Self {
        Self {
            events: [0; 1 << MAX_HASH_LOG],
            hash_log,
            num_events: 0,
        }
    }

    /// How often each byte value occurs in `data` (`HIST_add`)
    fn histogram(data: &[u8]) -> Self {
        let mut fingerprint = Self::new(8);
        for &byte in data {
            fingerprint.events[byte as usize] += 1;
        }
        fingerprint.num_events = data.len() as u64;
        fingerprint
    }

    /// Fingerprint of every `sampling_rate`-th position of `data`, counted exactly like
    /// `recordFingerprint_generic`: with a `hash_log` of 8 the byte at the position counts,
    /// otherwise a hash of the two bytes there.
    fn sampled(data: &[u8], sampling_rate: usize, hash_log: u32) -> Self {
        // Two bytes are read, so the last position is one before the end
        let limit = data.len() - 1;
        let mut fingerprint = Self::new(hash_log);
        for pos in (0..limit).step_by(sampling_rate) {
            let event = if hash_log == 8 {
                data[pos] as usize
            } else {
                const KNUTH: u32 = 0x9e37_79b9;
                let pair = u16::from_le_bytes([data[pos], data[pos + 1]]) as u32;
                (pair.wrapping_mul(KNUTH) >> (32 - hash_log)) as usize
            };
            fingerprint.events[event] += 1;
        }
        fingerprint.num_events = (limit / sampling_rate) as u64;
        fingerprint
    }

    fn merge(&mut self, other: &Self) {
        let used = 1 << self.hash_log;
        for (event, other) in self.events[..used].iter_mut().zip(&other.events[..used]) {
            *event += other;
        }
        self.num_events += other.num_events;
    }

    /// How different the distributions are, scaled by the number of events of both
    fn distance(&self, other: &Self) -> u64 {
        let used = 1 << self.hash_log;
        self.events[..used]
            .iter()
            .zip(&other.events[..used])
            .map(|(&a, &b)| {
                (a as i64 * other.num_events as i64 - b as i64 * self.num_events as i64)
                    .unsigned_abs()
            })
            .sum()
    }

    /// Whether `new` is different enough from `self` to end the block before it
    fn differs(&self, new: &Self, penalty: u64) -> bool {
        let p50 = self.num_events * new.num_events;
        let threshold = p50 * (THRESHOLD_BASE + penalty) / THRESHOLD_PENALTY_RATE;
        self.distance(new) >= threshold
    }
}

/// How many bytes of `block` (a full block of [`SPLIT_BLOCK_SIZE`] bytes) should go into the next
/// compressed block. The rest is better compressed separately.
pub(crate) fn split_point(block: &[u8], level: SplitLevel) -> usize {
    assert_eq!(block.len(), SPLIT_BLOCK_SIZE);
    match level {
        SplitLevel::Borders => split_from_borders(block),
        SplitLevel::Chunks => split_by_chunks(block, 43, 8),
        SplitLevel::FineChunks => split_by_chunks(block, 11, 9),
        SplitLevel::FinerChunks => split_by_chunks(block, 5, 10),
    }
}

/// `ZSTD_splitBlock_byChunks`: ends the block before the first chunk that looks different
/// from all chunks before it
fn split_by_chunks(block: &[u8], sampling_rate: usize, hash_log: u32) -> usize {
    let mut past = Fingerprint::sampled(&block[..CHUNK_SIZE], sampling_rate, hash_log);
    let mut penalty = THRESHOLD_PENALTY;
    for pos in (CHUNK_SIZE..block.len()).step_by(CHUNK_SIZE) {
        let new = Fingerprint::sampled(&block[pos..pos + CHUNK_SIZE], sampling_rate, hash_log);
        if past.differs(&new, penalty) {
            return pos;
        }
        past.merge(&new);
        penalty = penalty.saturating_sub(1);
    }
    block.len()
}

/// `ZSTD_splitBlock_fromBorders`: if the beginning and end of the block look different,
/// ends the block where the middle starts to look more like one or the other
fn split_from_borders(block: &[u8]) -> usize {
    let begin = Fingerprint::histogram(&block[..SEGMENT_SIZE]);
    let end = Fingerprint::histogram(&block[block.len() - SEGMENT_SIZE..]);
    if !begin.differs(&end, 0) {
        return block.len();
    }
    let middle_start = block.len() / 2 - SEGMENT_SIZE / 2;
    let middle = Fingerprint::histogram(&block[middle_start..middle_start + SEGMENT_SIZE]);
    let from_begin = begin.distance(&middle);
    let from_end = end.distance(&middle);
    let min_distance = (SEGMENT_SIZE * SEGMENT_SIZE / 3) as u64;
    if from_begin.abs_diff(from_end) < min_distance {
        64 * 1024
    } else if from_begin > from_end {
        32 * 1024
    } else {
        96 * 1024
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Random words, so the sampling doesn't alias with a period of the text
    fn text(len: usize) -> Vec<u8> {
        const WORDS: &[&[u8]] = &[
            b"the ", b"quick ", b"brown ", b"fox ", b"jumps ", b"over ", b"lazy ", b"dog ",
        ];
        let random = binary(len);
        let mut text = Vec::with_capacity(len + 8);
        for &r in &random {
            if text.len() >= len {
                break;
            }
            text.extend_from_slice(WORDS[r as usize % WORDS.len()]);
        }
        text.truncate(len);
        text
    }

    fn binary(len: usize) -> Vec<u8> {
        let mut state = 0x1234_5678u32;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    }

    #[test]
    fn uniform_blocks_are_not_split() {
        for level in [
            SplitLevel::Borders,
            SplitLevel::Chunks,
            SplitLevel::FineChunks,
            SplitLevel::FinerChunks,
        ] {
            assert_eq!(
                split_point(&text(SPLIT_BLOCK_SIZE), level),
                SPLIT_BLOCK_SIZE
            );
        }
        // The fingerprints of chunks of random data differ a lot because they are sampled sparsely,
        // so only the borders level keeps them together. Random data doesn't compress, so the
        // compressor doesn't try to split it anyway.
        assert_eq!(
            split_point(&binary(SPLIT_BLOCK_SIZE), SplitLevel::Borders),
            SPLIT_BLOCK_SIZE
        );
    }

    #[test]
    fn blocks_are_split_where_the_data_changes() {
        let mut block = text(40 * 1024);
        block.extend(binary(SPLIT_BLOCK_SIZE - block.len()));
        assert_eq!(split_point(&block, SplitLevel::Chunks), 40 * 1024);
        assert_eq!(split_point(&block, SplitLevel::Borders), 32 * 1024);
    }
}

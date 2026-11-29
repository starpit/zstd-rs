// Parts of this file follow libzstd's lib/dictBuilder/fastcover.c, cover.c and zdict.c, which it ports.
// libzstd: Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved. Used under its
// BSD license, in LICENSE-zstd (libzstd is also available under the GPLv2).

//! Dictionaries in the format of the reference implementation, trained like its
//! `ZDICT_trainFromBuffer`: FastCover picks the content (`lib/dictBuilder/fastcover.c`), and the
//! entropy tables come from compressing the samples against it (`ZDICT_finalizeDictionary` in
//! `lib/dictBuilder/zdict.c`).
//!
//! FastCover counts how often each d-mer (8 bytes) occurs in the samples, by a hash of 2^20
//! buckets. The samples are divided into epochs, and each epoch contributes the segment of `k`
//! bytes whose d-mers are most frequent, round after round until the dictionary is full. The
//! d-mers of a chosen segment don't count anymore. Several `k` are tried: the dictionaries are
//! built from three quarters of the samples and the one that compresses the rest best wins.

use alloc::vec;
use alloc::vec::Vec;
use core::convert::TryInto;
use core::hash::Hasher;
use twox_hash::XxHash64;

use crate::bit_io::BitWriter;
use crate::encoding::blocks::for_each_code;
use crate::encoding::hash_matcher::{HashMatcher, Strategy};
use crate::encoding::{BlockSequences, CompressionLevel, EncoderDictionary, FrameCompressor};
use crate::fse::fse_encoder::build_table_from_symbol_counts;
use crate::huff0::huff0_encoder::{write_table_description, HuffmanTable};

/// Why no dictionary could be trained
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrainError {
    /// At least 7 samples are needed: 5 to train on and 2 to test the dictionary with
    TooFewSamples { got: usize },
    /// The samples to train on hold less than 8 bytes
    NotEnoughData,
    /// The dictionary can't be smaller than 256 bytes
    DictionaryTooSmall { max_size: usize },
    /// The sample sizes don't add up to the length of the samples
    SampleSizesMismatch { sizes: usize, samples: usize },
}

impl core::fmt::Display for TrainError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooFewSamples { got } => {
                write!(f, "{got} samples are too few, at least 7 are needed")
            }
            Self::NotEnoughData => write!(f, "the samples are too small to train on"),
            Self::DictionaryTooSmall { max_size } => {
                write!(
                    f,
                    "a dictionary of {max_size} bytes is too small, at least 256 are needed"
                )
            }
            Self::SampleSizesMismatch { sizes, samples } => {
                write!(
                    f,
                    "the sample sizes add up to {sizes} bytes, the samples have {samples}"
                )
            }
        }
    }
}

impl std::error::Error for TrainError {}

/// Trains a dictionary of at most `max_size` bytes on `samples`, like `ZDICT_trainFromBuffer` of
/// the reference implementation (and `zstd --train`). Frames are then compressed against it with
/// [`EncoderDictionary::new`] and decoded with [`crate::decoding::Dictionary::decode_dict`].
pub fn train<S: AsRef<[u8]>>(samples: &[S], max_size: usize) -> Result<Vec<u8>, TrainError> {
    let sizes: Vec<usize> = samples.iter().map(|s| s.as_ref().len()).collect();
    let all: Vec<u8> = samples
        .iter()
        .flat_map(|s| s.as_ref().iter().copied())
        .collect();
    train_from_continuous(&all, &sizes, max_size)
}

/// [`train`] with the samples one after the other in `samples`, `sizes` saying how long each is
/// (like `zstd::dict::from_continuous`)
pub fn train_from_continuous(
    samples: &[u8],
    sizes: &[usize],
    max_size: usize,
) -> Result<Vec<u8>, TrainError> {
    let total: usize = sizes.iter().sum();
    if total != samples.len() {
        return Err(TrainError::SampleSizesMismatch {
            sizes: total,
            samples: samples.len(),
        });
    }
    if max_size < DICTIONARY_SIZE_MIN {
        return Err(TrainError::DictionaryTooSmall { max_size });
    }
    let ctx = Context::new(samples, sizes)?;
    // The values of k ZDICT_optimizeTrainFromBuffer_fastCover tries with steps = 4, each on a
    // thread of its own
    let ks: Vec<usize> = (K_MIN..=K_MAX)
        .step_by((K_MAX - K_MIN) / K_STEPS)
        .filter(|&k| k <= max_size)
        .collect();
    let results: Vec<(Vec<u8>, usize)> = std::thread::scope(|scope| {
        let handles: Vec<_> = ks
            .iter()
            .map(|&k| {
                let ctx = &ctx;
                scope.spawn(move || ctx.try_k(k, max_size))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    // The smallest result wins, the first (smallest k) of equal ones like the reference
    let mut best: Option<(Vec<u8>, usize)> = None;
    for (dictionary, size) in results {
        if best.as_ref().is_none_or(|(_, best_size)| size < *best_size) {
            best = Some((dictionary, size));
        }
    }
    Ok(best.expect("at least one k").0)
}

/// The size of the d-mers (`d`), and how many bytes are read to hash one
const D: usize = 8;
/// The log of the number of hash buckets (`f`)
const F: u32 = 20;
/// The range and number of steps of the segment sizes tried (`k`)
const K_MIN: usize = 50;
const K_MAX: usize = 2000;
const K_STEPS: usize = 4;
/// `ZDICT_DICTSIZE_MIN`
const DICTIONARY_SIZE_MIN: usize = 256;
/// The level the reference implementation uses for the statistics and the test
const LEVEL: CompressionLevel = CompressionLevel::Default;
/// Only the first block of a sample counts for the entropy statistics
const BLOCK_SIZE_MAX: usize = 128 * 1024;

#[inline(always)]
fn hash(samples: &[u8], pos: usize) -> usize {
    let value = u64::from_le_bytes(samples[pos..pos + D].try_into().unwrap());
    (value.wrapping_mul(0xCF1BBCDCB7A56463) >> (64 - F)) as usize
}

/// The samples and how often their d-mers occur (`FASTCOVER_ctx_t`)
struct Context<'s> {
    samples: &'s [u8],
    sizes: &'s [usize],
    /// Where each sample starts, and the end of the last
    offsets: Vec<usize>,
    /// The first `train` samples are trained on, the others test the dictionary
    train: usize,
    /// The d-mers of the training samples
    dmers: usize,
    /// How often the d-mers with each hash occur in the training samples
    freqs: Vec<u32>,
}

impl<'s> Context<'s> {
    fn new(samples: &'s [u8], sizes: &'s [usize]) -> Result<Self, TrainError> {
        // Three quarters train (FASTCOVER_DEFAULT_SPLITPOINT), the rest tests
        let train = sizes.len() * 3 / 4;
        if train < 5 || sizes.len() - train < 1 {
            return Err(TrainError::TooFewSamples { got: sizes.len() });
        }
        let mut offsets = vec![0; sizes.len() + 1];
        for (i, size) in sizes.iter().enumerate() {
            offsets[i + 1] = offsets[i] + size;
        }
        let training_size = offsets[train];
        if training_size < D {
            return Err(TrainError::NotEnoughData);
        }
        let mut freqs = vec![0u32; 1 << F];
        for i in 0..train {
            let mut start = offsets[i];
            while start + D <= offsets[i + 1] {
                freqs[hash(samples, start)] += 1;
                start += 1;
            }
        }
        Ok(Self {
            samples,
            sizes,
            offsets,
            train,
            dmers: training_size - D + 1,
            freqs,
        })
    }

    /// Builds and finalizes a dictionary with segments of `k` bytes, returns it and how small it
    /// compresses the test samples (`FASTCOVER_tryParameters`)
    fn try_k(&self, k: usize, max_size: usize) -> (Vec<u8>, usize) {
        let mut freqs = self.freqs.clone();
        let content = self.build(&mut freqs, k, max_size);
        let train_samples = &self.samples[..self.offsets[self.train]];
        let dictionary = finalize(&content, max_size, train_samples, &self.sizes[..self.train]);
        // COVER_checkTotalCompressedSize: the dictionary's size plus the test samples compressed
        // against it, so a dictionary is only as large as it pays
        let mut compressor = FrameCompressor::new(LEVEL);
        compressor
            .set_dictionary(EncoderDictionary::new(&dictionary).expect("a dictionary we made"));
        let mut total = dictionary.len();
        let mut output = Vec::new();
        for i in self.train..self.sizes.len() {
            output.clear();
            compressor.set_source(&self.samples[self.offsets[i]..self.offsets[i + 1]]);
            compressor.set_drain(output);
            compressor.compress();
            output = compressor.take_drain().expect("set above");
            total += output.len();
        }
        (dictionary, total)
    }

    /// The content of a dictionary of at most `max_size` bytes, the best segments last
    /// (`FASTCOVER_buildDictionary`)
    fn build(&self, freqs: &mut [u32], k: usize, max_size: usize) -> Vec<u8> {
        let mut dictionary = vec![0u8; max_size];
        let mut tail = max_size;
        let (num, size) = epochs(max_size, self.dmers, k);
        let mut segment_freqs = vec![0u16; 1 << F];
        const MAX_ZERO_SCORE_RUN: usize = 10;
        let mut zero_score_run = 0;
        let mut epoch = 0;
        while tail > 0 {
            let begin = epoch * size;
            let (start, end, score) =
                self.select_segment(freqs, begin, begin + size, k, &mut segment_freqs);
            epoch = (epoch + 1) % num;
            // Without a segment there may still be some in other epochs, for a while
            if score == 0 {
                zero_score_run += 1;
                if zero_score_run >= MAX_ZERO_SCORE_RUN {
                    break;
                }
                continue;
            }
            zero_score_run = 0;
            let segment_size = usize::min(end - start + D - 1, tail);
            if segment_size < D {
                break;
            }
            // Filled from the back, so the best segments are at the smallest offsets
            tail -= segment_size;
            dictionary[tail..tail + segment_size]
                .copy_from_slice(&self.samples[start..start + segment_size]);
        }
        dictionary.drain(..tail);
        dictionary
    }

    /// The segment of the epoch `begin..end` whose d-mers are most frequent: its start, end (of
    /// its d-mers) and score. The frequencies of its d-mers become 0. (`FASTCOVER_selectSegment`)
    fn select_segment(
        &self,
        freqs: &mut [u32],
        begin: usize,
        end: usize,
        k: usize,
        segment_freqs: &mut [u16],
    ) -> (usize, usize, u64) {
        let dmers_in_k = k - D + 1;
        let mut best = (0, 0, 0u64);
        let (mut active_begin, mut active_end, mut score) = (begin, begin, 0u64);
        while active_end < end {
            let index = hash(self.samples, active_end);
            // A d-mer counts once per segment
            if segment_freqs[index] == 0 {
                score += u64::from(freqs[index]);
            }
            active_end += 1;
            segment_freqs[index] += 1;
            if active_end - active_begin == dmers_in_k + 1 {
                let gone = hash(self.samples, active_begin);
                segment_freqs[gone] -= 1;
                if segment_freqs[gone] == 0 {
                    score -= u64::from(freqs[gone]);
                }
                active_begin += 1;
            }
            if score > best.2 {
                best = (active_begin, active_end, score);
            }
        }
        while active_begin < end {
            segment_freqs[hash(self.samples, active_begin)] -= 1;
            active_begin += 1;
        }
        for pos in best.0..best.1 {
            freqs[hash(self.samples, pos)] = 0;
        }
        best
    }
}

/// The number and size of the epochs (`COVER_computeEpochs` with one pass)
fn epochs(max_size: usize, dmers: usize, k: usize) -> (usize, usize) {
    let min_size = k * 10;
    let num = usize::max(1, max_size / k);
    let size = dmers / num;
    if size >= min_size {
        return (num, size);
    }
    let size = usize::min(min_size, dmers);
    (dmers / size, size)
}

/// The dictionary with `content`, its entropy tables from compressing `samples` against it, at
/// most `max_size` bytes (`ZDICT_finalizeDictionary`)
fn finalize(content: &[u8], max_size: usize, samples: &[u8], sizes: &[usize]) -> Vec<u8> {
    let mut dictionary = Vec::with_capacity(max_size);
    dictionary.extend_from_slice(&MAGIC_NUM);
    let mut hasher = XxHash64::with_seed(0);
    hasher.write(content);
    // IDs below 32768 are reserved
    let id = (hasher.finish() % ((1 << 31) - 32768)) as u32 + 32768;
    dictionary.extend_from_slice(&id.to_le_bytes());
    analyze_entropy(content, samples, sizes, &mut dictionary);
    // The content is cut to what fits. The reference keeps its front, here the end is kept:
    // FastCover puts the best segments there.
    let room = max_size.saturating_sub(dictionary.len());
    let content = &content[content.len().saturating_sub(room)..];
    // At least as long as the largest repeat offset the dictionary starts with, padded in front
    const MIN_CONTENT: usize = 8;
    dictionary.resize(
        dictionary.len() + MIN_CONTENT.saturating_sub(content.len()),
        0,
    );
    dictionary.extend_from_slice(content);
    dictionary
}

const MAGIC_NUM: [u8; 4] = [0x37, 0xA4, 0x30, 0xEC];

/// Appends the entropy tables of a dictionary with `content`: the Huffman table of the literals
/// and the FSE tables of offsets, match lengths and literal lengths of the sequences found when
/// the first block of each sample is compressed against the content, and the repeat offsets
/// (`ZDICT_analyzeEntropy`)
fn analyze_entropy(content: &[u8], samples: &[u8], sizes: &[usize], output: &mut Vec<u8>) {
    // Every symbol starts with a count of one, so every symbol can be encoded
    let mut literals = [1usize; 256];
    let max_offset_code =
        (usize::BITS - 1 - (content.len() + BLOCK_SIZE_MAX).leading_zeros()) as usize;
    let mut offset_codes = [0usize; 32];
    offset_codes[..=max_offset_code].fill(1);
    let mut match_lengths = [1usize; 53];
    let mut literal_lengths = [1usize; 36];

    let mut primed = HashMatcher::new();
    primed.reset(Strategy::DoubleFast);
    primed.prime(content);
    let mut matcher = HashMatcher::new();
    let mut sequences = BlockSequences::new();
    let mut start = 0;
    for &size in sizes {
        let block = &samples[start..start + size.min(BLOCK_SIZE_MAX)];
        start += size;
        if block.is_empty() {
            continue;
        }
        matcher.restore(&primed);
        matcher.add_block(block);
        sequences.clear();
        matcher.start_matching_into(&mut sequences);
        for &byte in sequences.literals() {
            literals[byte as usize] += 1;
        }
        for_each_code(&sequences, [1, 4, 8], |ll, ml, of| {
            literal_lengths[ll as usize] += 1;
            match_lengths[ml as usize] += 1;
            offset_codes[of as usize] += 1;
        });
    }

    let mut huffman = HuffmanTable::build_from_counts(&literals);
    if huffman.max_num_bits() == 8 {
        // 256 codes of 8 bits: a table whose weights can't be compressed, which a table
        // description can't hold. A nearly flat distribution instead (ZDICT_flatLit).
        literals = [2; 256];
        literals[0] = 4;
        literals[253] = 1;
        literals[254] = 1;
        huffman = HuffmanTable::build_from_counts(&literals);
    }
    write_table_description(&huffman, output);
    for (counts, max_log) in [
        (&offset_codes[..=max_offset_code], 8),
        (&match_lengths[..], 9),
        (&literal_lengths[..], 9),
    ] {
        let table = build_table_from_symbol_counts(counts, max_log, false);
        let mut writer = BitWriter::from(&mut *output);
        table.write_table(&mut writer);
        writer.flush();
    }
    // The repeat offsets every frame starts with: the reference doesn't use the statistics either
    for offset in [1u32, 4, 8] {
        output.extend_from_slice(&offset.to_le_bytes());
    }
}

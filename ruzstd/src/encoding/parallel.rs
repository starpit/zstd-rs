// Parts of this file follow libzstd's multithreaded mode (lib/compress/zstdmt_compress.c).
// libzstd: Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved. Used under its
// BSD license, in LICENSE-zstd (libzstd is also available under the GPLv2).

//! Compressing on multiple threads, like the multithreaded mode of the reference implementation.
//!
//! The input is split into jobs of a few times the window size that are compressed independently
//! and then concatenated into the blocks of a single frame. Each job's matcher first indexes
//! the data before the job (the overlap), so matches can still reach back across job borders.
//!
//! The decoder sees one ordinary frame, so the entropy tables and offset history it carries from
//! block to block continue across job borders, while each job starts from scratch. That works
//! because each job only uses state it established itself: its first block builds new tables
//! (no repeated or treeless tables), and it starts with an offset history that matches nothing,
//! so the first offsets are encoded in full and the repeat offsets used afterwards agree with
//! what the decoder tracks.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{
    block_splitter::{split_point, SplitLevel, SPLIT_BLOCK_SIZE},
    frame_compressor::CompressState,
    frame_header::FrameHeader,
    levels::compress_matched,
    CompressionLevel, MatchGeneratorDriver, Matcher,
};
use crate::common::MAX_BLOCK_SIZE;
use crate::encoding::block_header::BlockHeader;

/// Jobs are this many times the window size (`jobLog = windowLog + 2` in the reference implementation)
const JOB_SIZE_FACTOR: usize = 4;
/// Each job indexes this fraction of the window before it
/// (`overlapLog` 6 in the reference implementation, its default for these strategies)
const OVERLAP_DIVISOR: usize = 8;

/// Compresses `data` into a single frame using up to `threads` threads.
///
/// Inputs larger than one job (4 times the window size: 2 MiB for [`CompressionLevel::Fastest`],
/// 8 MiB for [`CompressionLevel::Default`]) are split into jobs that are compressed in parallel.
/// Blocks after a job border can't refer to the entropy tables and repeat offsets of the blocks
/// before it, which costs a little compression, so the output differs from
/// [`super::compress_to_vec`]. It doesn't depend on the number of threads. Inputs of at most one
/// job are compressed on the calling thread, exactly like [`super::compress_to_vec`] does.
///
/// ```rust
/// use ruzstd::encoding::{compress_to_vec_parallel, CompressionLevel};
/// let data = vec![7u8; 10_000_000];
/// let compressed = compress_to_vec_parallel(&data, CompressionLevel::Default, 4);
/// ```
pub fn compress_to_vec_parallel(data: &[u8], level: CompressionLevel, threads: usize) -> Vec<u8> {
    if matches!(level, CompressionLevel::Uncompressed) {
        return super::compress_to_vec(data, level);
    }
    let window_size = {
        let mut matcher = MatchGeneratorDriver::new(MAX_BLOCK_SIZE as usize);
        matcher.reset(level);
        matcher.window_size() as usize
    };
    let job_size = JOB_SIZE_FACTOR * window_size;
    let overlap = window_size / OVERLAP_DIVISOR;
    let num_jobs = data.len().div_ceil(job_size).max(1);
    let threads = threads.clamp(1, num_jobs);

    // Compress the jobs, each thread taking the next job that is not done yet
    let next_job = AtomicUsize::new(0);
    let mut results: Vec<Option<Vec<u8>>> = (0..num_jobs).map(|_| None).collect();
    let compress_jobs = || {
        let mut done = Vec::new();
        let mut state = CompressState::new(MatchGeneratorDriver::new(MAX_BLOCK_SIZE as usize));
        loop {
            let job = next_job.fetch_add(1, Ordering::Relaxed);
            if job >= num_jobs {
                break done;
            }
            let start = job * job_size;
            let end = usize::min(start + job_size, data.len());
            let prefix = &data[start.saturating_sub(overlap)..start];
            done.push((
                job,
                compress_job(
                    &mut state,
                    level,
                    prefix,
                    &data[start..end],
                    job + 1 == num_jobs,
                ),
            ));
        }
    };
    let checksum = std::thread::scope(|scope| {
        // The checksum covers all of the input, so it is computed alongside the jobs
        #[cfg(feature = "hash")]
        let checksum = scope.spawn(|| {
            use core::hash::Hasher;
            let mut hasher = twox_hash::XxHash64::with_seed(0);
            hasher.write(data);
            hasher.finish() as u32
        });
        let workers: Vec<_> = (1..threads).map(|_| scope.spawn(compress_jobs)).collect();
        let mut finished = compress_jobs();
        for worker in workers {
            finished.extend(worker.join().unwrap());
        }
        for (job, output) in finished {
            results[job] = Some(output);
        }
        #[cfg(feature = "hash")]
        return Some(checksum.join().unwrap());
        #[cfg(not(feature = "hash"))]
        None::<u32>
    });

    let mut output = Vec::with_capacity(results.iter().flatten().map(Vec::len).sum::<usize>() + 32);
    FrameHeader {
        frame_content_size: None,
        single_segment: false,
        content_checksum: cfg!(feature = "hash"),
        dictionary_id: None,
        window_size: Some(window_size as u64),
    }
    .serialize(&mut output);
    for result in results {
        output.extend_from_slice(&result.unwrap());
    }
    if let Some(checksum) = checksum {
        output.extend_from_slice(&checksum.to_le_bytes());
    }
    output
}

/// Compresses the blocks of one job. `prefix` is the data before the job that its matches may refer to.
fn compress_job(
    state: &mut CompressState<MatchGeneratorDriver>,
    level: CompressionLevel,
    prefix: &[u8],
    job: &[u8],
    last_job: bool,
) -> Vec<u8> {
    state.reset(level);
    if !prefix.is_empty() {
        // The decoder's offset history continues from the previous job, which this job doesn't
        // know. Offsets of 0 never match, so the first offsets are encoded in full.
        state.offset_hist = [0; 3];
    }
    for chunk in prefix.chunks(MAX_BLOCK_SIZE as usize) {
        let mut space = state.matcher.get_next_space();
        space.clear();
        space.extend_from_slice(chunk);
        state.matcher.commit_space(space);
        state.matcher.skip_matching();
    }

    let mut output = Vec::with_capacity(job.len() / 2);
    if job.is_empty() {
        // Only for an empty input
        BlockHeader {
            last_block: true,
            block_type: crate::blocks::block::BlockType::Raw,
            block_size: 0,
        }
        .serialize(&mut output);
        return output;
    }
    let split_level = match level {
        CompressionLevel::Fastest => SplitLevel::Borders,
        CompressionLevel::Better => SplitLevel::FineChunks,
        CompressionLevel::Best => SplitLevel::FinerChunks,
        _ => SplitLevel::Chunks,
    };
    // How many bytes the job's blocks saved so far. Like the reference implementation, blocks
    // are only split once compression has proven to save something.
    let mut savings: i64 = 0;
    let mut pos = 0;
    while pos < job.len() {
        let mut block_len = usize::min(MAX_BLOCK_SIZE as usize, job.len() - pos);
        if block_len == SPLIT_BLOCK_SIZE && savings >= 3 {
            block_len = split_point(&job[pos..pos + block_len], split_level);
        }
        let mut space = state.matcher.get_next_space();
        space.clear();
        space.extend_from_slice(&job[pos..pos + block_len]);
        let output_before = output.len();
        let last_block = last_job && pos + block_len == job.len();
        state.matcher.commit_space(space);
        compress_matched(state, last_block, &mut output);
        savings += block_len as i64 - (output.len() - output_before) as i64;
        pos += block_len;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_like(len: usize, seed: u64) -> Vec<u8> {
        const WORDS: &[&[u8]] = &[
            b"the ",
            b"quick ",
            b"brown ",
            b"fox ",
            b"jumps ",
            b"over ",
            b"lazy ",
            b"dog ",
            b"\n",
            b"zstd ",
            b"window ",
            b"offset ",
            b"literal ",
            b"sequence ",
        ];
        let mut state = seed;
        let mut data = Vec::with_capacity(len + 16);
        while data.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            data.extend_from_slice(WORDS[state as usize % WORDS.len()]);
        }
        data.truncate(len);
        data
    }

    fn assert_roundtrip(data: &[u8], level: CompressionLevel, threads: usize) -> Vec<u8> {
        let compressed = compress_to_vec_parallel(data, level, threads);
        let mut decoded = Vec::with_capacity(data.len());
        crate::decoding::FrameDecoder::new()
            .decode_all_to_vec(&compressed, &mut decoded)
            .unwrap();
        assert!(decoded == data, "ruzstd decoded something else");
        let decoded = zstd::stream::decode_all(compressed.as_slice()).unwrap();
        assert!(decoded == data, "zstd decoded something else");
        compressed
    }

    #[test]
    fn small_inputs_match_the_single_threaded_output() {
        // Text with incompressible parts so some blocks get split
        let mut mixed = Vec::new();
        let mut state = 0x1234_5678u32;
        for round in 0..12 {
            mixed.extend(text_like(50_000 + round * 3_000, round as u64 + 1));
            mixed.extend((0..30_000).map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            }));
        }
        for level in [CompressionLevel::Fastest, CompressionLevel::Default] {
            for data in [
                Vec::new(),
                text_like(1, 1),
                text_like(1000, 2),
                text_like(300_000, 3),
                mixed.clone(),
            ] {
                assert_eq!(
                    assert_roundtrip(&data, level, 4),
                    crate::encoding::compress_to_vec(data.as_slice(), level),
                );
            }
        }
    }

    #[test]
    fn many_jobs_roundtrip() {
        // Repeats across job borders, and data that only repeats within the overlap
        let mut data = text_like(5 * 1024 * 1024, 7);
        let copy = data[1_000_000..3_000_000].to_vec();
        data.extend_from_slice(&copy);
        data.extend(text_like(20 * 1024 * 1024, 8));
        for level in [CompressionLevel::Fastest, CompressionLevel::Default] {
            let sequential = crate::encoding::compress_to_vec(data.as_slice(), level);
            for threads in [1, 3, 8] {
                let parallel = assert_roundtrip(&data, level, threads);
                // Job borders cost a little, but not much
                assert!(parallel.len() < sequential.len() * 102 / 100);
            }
        }
    }

    #[test]
    fn output_does_not_depend_on_the_number_of_threads() {
        let data = text_like(11 * 1024 * 1024, 9);
        for level in [CompressionLevel::Fastest, CompressionLevel::Default] {
            let one = compress_to_vec_parallel(&data, level, 1);
            assert_eq!(one, compress_to_vec_parallel(&data, level, 5));
        }
    }
}

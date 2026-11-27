use alloc::vec::Vec;

use crate::encoding::{compress_to_vec, CompressionLevel, FrameCompressor};

/// Compresses with [`CompressionLevel::Default`] and checks that both our and the reference decoder
/// get the original data back
fn assert_roundtrip(data: &[u8]) -> Vec<u8> {
    let compressed = compress_to_vec(data, CompressionLevel::Default);

    let mut decoded = Vec::with_capacity(data.len());
    let mut decoder = crate::decoding::FrameDecoder::new();
    decoder
        .decode_all_to_vec(&compressed, &mut decoded)
        .unwrap();
    assert!(decoded == data, "ruzstd decoded something else");

    let mut decoded = Vec::new();
    zstd::stream::copy_decode(compressed.as_slice(), &mut decoded).unwrap();
    assert!(decoded == data, "zstd decoded something else");
    compressed
}

fn xorshift(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut data = Vec::with_capacity(len);
    while data.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.extend_from_slice(&state.to_le_bytes());
    }
    data.truncate(len);
    data
}

/// Text like data with a small alphabet, many short repeats and some long ones
fn text_like(len: usize) -> Vec<u8> {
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
        b"block ",
        b"frame ",
    ];
    let random = xorshift(len, 0xDEAD_BEEF_1234_5678);
    let mut data = Vec::with_capacity(len + 16);
    let mut idx = 0;
    while data.len() < len {
        data.extend_from_slice(WORDS[random[idx] as usize % WORDS.len()]);
        idx += 1;
    }
    data.truncate(len);
    data
}

#[test]
fn default_roundtrips_small_inputs() {
    assert_roundtrip(&[]);
    assert_roundtrip(&[0]);
    assert_roundtrip(b"abcdefg");
    assert_roundtrip(b"abcdefghabcdefgh");
    assert_roundtrip(&[7; 1000]);
    for len in [1, 2, 3, 7, 8, 9, 15, 16, 17, 100, 1023, 1024, 1025] {
        assert_roundtrip(&text_like(len));
        assert_roundtrip(&xorshift(len, len as u64 + 1));
    }
}

#[test]
fn default_roundtrips_multi_block_inputs() {
    // More than the window and the compaction slack, so old data gets dropped
    let text = text_like(3 * 1024 * 1024 + 12345);
    let compressed = assert_roundtrip(&text);
    assert!(compressed.len() < text.len() / 3);

    // Raw blocks in between compressed ones: the encoder must not keep state from the raw blocks
    let mut mixed = Vec::new();
    for round in 0..6u64 {
        mixed.extend(text_like(100_000 + round as usize * 7_000));
        mixed.extend(xorshift(150_000, round + 1));
    }
    assert_roundtrip(&mixed);
}

#[test]
fn default_matches_across_blocks_but_not_beyond_the_window() {
    let block = xorshift(128 * 1024, 42);
    // The repeat is in the next block: should compress to nearly nothing
    let mut repeated = block.clone();
    repeated.extend_from_slice(&block);
    let compressed = assert_roundtrip(&repeated);
    assert!(compressed.len() < block.len() + 1024);

    // Same data repeated after more than the window size: must still decode correctly
    let mut far = block.clone();
    far.extend(xorshift(2 * 1024 * 1024, 43));
    far.extend_from_slice(&block);
    assert_roundtrip(&far);
}

#[test]
fn default_does_not_expand_incompressible_blocks_past_raw_size() {
    for len in [8 * 1024, 128 * 1024, 300 * 1024] {
        let data = xorshift(len, 0x1234_5678_9ABC_DEF0);
        let raw = compress_to_vec(data.as_slice(), CompressionLevel::Uncompressed);
        let default = compress_to_vec(data.as_slice(), CompressionLevel::Default);
        assert!(
            default.len() <= raw.len(),
            "default output should not exceed raw frame size for {len} bytes: {} > {}",
            default.len(),
            raw.len()
        );
    }
}

#[test]
fn default_compresses_better_than_fastest() {
    let data = text_like(1024 * 1024);
    let fastest = compress_to_vec(data.as_slice(), CompressionLevel::Fastest);
    let default = compress_to_vec(data.as_slice(), CompressionLevel::Default);
    assert!(
        default.len() < fastest.len(),
        "{} >= {}",
        default.len(),
        fastest.len()
    );
}

#[test]
fn reused_compressor_produces_the_same_output_as_a_new_one() {
    let inputs = [text_like(400_000), xorshift(200_000, 7), text_like(5_000)];
    let levels = [
        CompressionLevel::Default,
        CompressionLevel::Fastest,
        CompressionLevel::Default,
        CompressionLevel::Uncompressed,
        CompressionLevel::Default,
    ];
    let mut compressor = FrameCompressor::new(CompressionLevel::Default);
    for (idx, level) in levels.iter().copied().enumerate() {
        let input = &inputs[idx % inputs.len()];
        compressor.set_compression_level(level);
        compressor.set_source(input.as_slice());
        compressor.set_drain(Vec::new());
        compressor.compress();
        let reused_output = compressor.take_drain().unwrap();

        assert_eq!(reused_output, compress_to_vec(input.as_slice(), level));
    }
}

/// A matcher that only implements the required methods of [`crate::encoding::Matcher`]
/// (so it uses the default `start_matching_into` and has no input buffer) and hands out
/// literals from its own buffer
struct CallbackOnlyMatcher {
    inner: crate::encoding::MatchGeneratorDriver,
    own_literals: Vec<u8>,
}

impl CallbackOnlyMatcher {
    fn new() -> Self {
        Self {
            inner: crate::encoding::MatchGeneratorDriver::new(128 * 1024),
            own_literals: Vec::new(),
        }
    }
}

impl crate::encoding::Matcher for CallbackOnlyMatcher {
    fn get_next_space(&mut self) -> Vec<u8> {
        self.inner.get_next_space()
    }
    fn get_last_space(&mut self) -> &[u8] {
        self.inner.get_last_space()
    }
    fn commit_space(&mut self, space: Vec<u8>) {
        self.inner.commit_space(space)
    }
    fn skip_matching(&mut self) {
        self.inner.skip_matching()
    }
    fn start_matching(
        &mut self,
        mut handle_sequence: impl for<'a> FnMut(crate::encoding::Sequence<'a>),
    ) {
        use crate::encoding::Sequence;
        let own_literals = &mut self.own_literals;
        self.inner.start_matching(|seq| {
            own_literals.clear();
            match seq {
                Sequence::Literals { literals } => {
                    own_literals.extend_from_slice(literals);
                    handle_sequence(Sequence::Literals {
                        literals: own_literals,
                    })
                }
                Sequence::Triple {
                    literals,
                    offset,
                    match_len,
                } => {
                    own_literals.extend_from_slice(literals);
                    handle_sequence(Sequence::Triple {
                        literals: own_literals,
                        offset,
                        match_len,
                    })
                }
            }
        })
    }
    fn reset(&mut self, level: CompressionLevel) {
        self.inner.reset(level)
    }
    fn window_size(&self) -> u64 {
        self.inner.window_size()
    }
}

fn compress_with<M: crate::encoding::Matcher>(
    matcher: M,
    data: &[u8],
    level: CompressionLevel,
) -> Vec<u8> {
    let mut compressor = FrameCompressor::new_with_matcher(matcher, level);
    compressor.set_source(data);
    compressor.set_drain(Vec::new());
    compressor.compress();
    compressor.take_drain().unwrap()
}

/// Text alternating with data that compresses, but has completely different statistics,
/// in pieces that don't line up with blocks
fn mixed(rounds: usize) -> Vec<u8> {
    let mut data = Vec::new();
    for round in 0..rounds {
        data.extend(text_like(50_000 + round * 3_000));
        // Bytes from a small set of high values, without repetitions to match
        data.extend(
            xorshift(40_000, round as u64 + 1)
                .into_iter()
                .map(|byte| 0xF0 | (byte & 0x0F)),
        );
    }
    data
}

#[test]
fn matchers_with_default_methods_roundtrip() {
    for level in [CompressionLevel::Fastest, CompressionLevel::Default] {
        for data in [text_like(500_000), mixed(10)] {
            let compressed = compress_with(CallbackOnlyMatcher::new(), &data, level);
            let mut decoded = Vec::with_capacity(data.len());
            crate::decoding::FrameDecoder::new()
                .decode_all_to_vec(&compressed, &mut decoded)
                .unwrap();
            assert!(decoded == data);
        }
        // Without blocks being split, the output is the same as with the built in matcher
        let data = text_like(500_000);
        assert_eq!(
            compress_with(CallbackOnlyMatcher::new(), &data, level),
            compress_to_vec(data.as_slice(), level)
        );
    }
}

#[test]
fn blocks_are_split_where_the_data_changes() {
    extern crate std;
    // The decodecorpus files mix data with very different statistics, which is where splitting helps
    let mut data = Vec::new();
    for idx in 0..20 {
        if let Ok(file) = std::fs::read(std::format!("./decodecorpus_files/z{:06}", idx)) {
            data.extend(file);
        }
    }
    assert!(data.len() > 1_000_000);
    for level in [CompressionLevel::Fastest, CompressionLevel::Default] {
        // A matcher without an input buffer can't look ahead, so its blocks aren't split
        let unsplit = compress_with(CallbackOnlyMatcher::new(), &data, level);
        let split = assert_roundtrip_level(&data, level);
        assert!(
            split.len() < unsplit.len(),
            "{:?}: {} >= {}",
            level,
            split.len(),
            unsplit.len()
        );
    }
}

fn assert_roundtrip_level(data: &[u8], level: CompressionLevel) -> Vec<u8> {
    let compressed = compress_to_vec(data, level);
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
fn better_and_best_roundtrip_and_compress_more() {
    let mut data = Vec::new();
    for idx in 0..10 {
        extern crate std;
        if let Ok(file) = std::fs::read(std::format!("./decodecorpus_files/z{:06}", idx)) {
            data.extend(file);
        }
    }
    data.extend(text_like(3 * 1024 * 1024));
    let mut previous = usize::MAX;
    for level in [
        CompressionLevel::Default,
        CompressionLevel::Better,
        CompressionLevel::Best,
    ] {
        let compressed = assert_roundtrip_level(&data, level);
        assert!(compressed.len() < previous, "{:?}", level);
        previous = compressed.len();
    }
}

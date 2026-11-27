use crate::{
    common::MAX_BLOCK_SIZE,
    encoding::{
        block_header::BlockHeader, blocks::compress_block, frame_compressor::CompressState, Matcher,
    },
};
use alloc::vec::Vec;

/// Compresses a single block with the sequences the matcher finds in it.
///
/// This is shared by all levels that compress the data, they only differ in the matcher used
/// (see [`crate::encoding::MatchGeneratorDriver`]).
///
/// # Parameters
/// - `state`: [`CompressState`] so the compressor can refer to data before
///   the start of this block
/// - `last_block`: Whether or not this block is going to be the last block in the frame
///   (needed because this info is written into the block header)
///
/// The block must already be committed to the matcher (see [`Matcher::get_last_space`]).
/// - `output`: As the block is compressed, it's appended to `output`.
#[inline]
pub fn compress_matched<M: Matcher>(
    state: &mut CompressState<M>,
    last_block: bool,
    output: &mut Vec<u8>,
) {
    let block = state.matcher.get_last_space();
    let block_size = block.len() as u32;
    // First check to see if run length encoding can be used for the entire block
    if block.iter().all(|x| block[0].eq(x)) {
        let rle_byte = block[0];
        state.matcher.skip_matching();
        let header = BlockHeader {
            last_block,
            block_type: crate::blocks::block::BlockType::RLE,
            block_size,
        };
        // Write the header, then the block
        header.serialize(output);
        output.push(rle_byte);
    } else {
        // Compress as a standard compressed block, directly behind a placeholder for the header
        let header_pos = output.len();
        output.extend_from_slice(&[0; 3]);
        let state_update = compress_block(state, output);
        let compressed_size = output.len() - header_pos - 3;
        // If compression does not shrink the block, store it raw instead.
        // Also preserve the format guard that compressed blocks must not
        // exceed the maximum block size.
        if compressed_size >= block_size as usize || compressed_size > MAX_BLOCK_SIZE as usize {
            output.truncate(header_pos);
            let header = BlockHeader {
                last_block,
                block_type: crate::blocks::block::BlockType::Raw,
                block_size,
            };
            // Write the header, then the block.
            // The state update is dropped since the decoder never sees this block's entropy tables or offsets.
            header.serialize(output);
            output.extend_from_slice(state.matcher.get_last_space());
        } else {
            let header = BlockHeader {
                last_block,
                block_type: crate::blocks::block::BlockType::Compressed,
                block_size: compressed_size as u32,
            };
            let mut header_bytes = Vec::with_capacity(3);
            header.serialize(&mut header_bytes);
            output[header_pos..header_pos + 3].copy_from_slice(&header_bytes);
            state_update.apply(state);
        }
    }
}

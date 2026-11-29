//! Structures that wrap around various decoders to make decoding easier.

use super::decode_buffer::DecodeBuffer;
use super::sequence_section_decoder::{SeqEntry, SeqTable, SEQ_TABLE_SIZE};
use crate::decoding::dictionary::{Dictionary, Shared};
use crate::fse::FSETable;
use crate::huff0::HuffmanTable;
use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::blocks::sequence_section::{
    MAX_LITERAL_LENGTH_CODE, MAX_MATCH_LENGTH_CODE, MAX_OFFSET_CODE,
};

/// A block level decoding buffer.
pub struct DecoderScratch {
    /// The decoder used for Huffman blocks.
    pub huf: HuffmanScratch,
    /// The decoder used for FSE blocks.
    pub fse: FSEScratch,

    pub buffer: DecodeBuffer,
    pub offset_hist: [u32; 3],

    pub literals_buffer: Vec<u8>,
    pub block_content_buffer: Vec<u8>,
}

impl DecoderScratch {
    pub fn new(window_size: usize) -> DecoderScratch {
        DecoderScratch {
            huf: HuffmanScratch {
                table: HuffmanTable::new(),
            },
            fse: FSEScratch::new(),
            buffer: DecodeBuffer::new(window_size),
            offset_hist: [1, 4, 8],

            block_content_buffer: Vec::new(),
            literals_buffer: Vec::new(),
        }
    }

    pub fn reset(&mut self, window_size: usize) {
        self.offset_hist = [1, 4, 8];
        self.literals_buffer.clear();
        self.block_content_buffer.clear();

        self.buffer.reset(window_size);

        self.fse.literal_lengths.reset();
        self.fse.match_lengths.reset();
        self.fse.offsets.reset();
        self.fse.ll_rle = None;
        self.fse.ml_rle = None;
        self.fse.of_rle = None;
        self.fse.seq_tables_stale = [true; 3];

        self.huf.table.reset();
    }

    /// Starts the frame with the dictionary's tables and repeat offsets. Its content is shared,
    /// not copied.
    pub fn init_from_dict(&mut self, dict: &Shared<Dictionary>) {
        self.fse.reinit_from(&dict.fse);
        self.huf.table.reinit_from(&dict.huf.table);
        self.offset_hist = dict.offset_hist;
        self.buffer.dict = Some(Shared::clone(dict));
    }
}

pub struct HuffmanScratch {
    pub table: HuffmanTable,
}

impl HuffmanScratch {
    pub fn new() -> HuffmanScratch {
        HuffmanScratch {
            table: HuffmanTable::new(),
        }
    }
}

impl Default for HuffmanScratch {
    fn default() -> Self {
        Self::new()
    }
}

pub struct FSEScratch {
    pub offsets: FSETable,
    pub of_rle: Option<u8>,
    pub literal_lengths: FSETable,
    pub ll_rle: Option<u8>,
    pub match_lengths: FSETable,
    pub ml_rle: Option<u8>,
    /// The tables above, as the sequence decoding loop uses them
    pub ll_seq: Box<SeqTable>,
    pub ml_seq: Box<SeqTable>,
    pub of_seq: Box<SeqTable>,
    /// Which of the sequence tables (literal lengths, match lengths, offsets) need to be built
    /// anew from their FSE table
    pub seq_tables_stale: [bool; 3],
    /// Few of the offsets of the offset table are repeat offsets, so the sequences are
    /// decoded with a branch for new offsets. Set with the offset sequence table.
    pub new_offsets: bool,
}

impl FSEScratch {
    pub fn new() -> FSEScratch {
        FSEScratch {
            offsets: FSETable::new(MAX_OFFSET_CODE),
            of_rle: None,
            literal_lengths: FSETable::new(MAX_LITERAL_LENGTH_CODE),
            ll_rle: None,
            match_lengths: FSETable::new(MAX_MATCH_LENGTH_CODE),
            ml_rle: None,
            ll_seq: Box::new([SeqEntry::default(); SEQ_TABLE_SIZE]),
            ml_seq: Box::new([SeqEntry::default(); SEQ_TABLE_SIZE]),
            of_seq: Box::new([SeqEntry::default(); SEQ_TABLE_SIZE]),
            seq_tables_stale: [true; 3],
            new_offsets: false,
        }
    }

    pub fn reinit_from(&mut self, other: &Self) {
        self.offsets.reinit_from(&other.offsets);
        self.literal_lengths.reinit_from(&other.literal_lengths);
        self.match_lengths.reinit_from(&other.match_lengths);
        self.of_rle = other.of_rle;
        self.ll_rle = other.ll_rle;
        self.ml_rle = other.ml_rle;
        self.seq_tables_stale = [true; 3];
    }
}

impl Default for FSEScratch {
    fn default() -> Self {
        Self::new()
    }
}

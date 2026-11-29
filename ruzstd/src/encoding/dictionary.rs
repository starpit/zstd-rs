//! Compressing against a dictionary

use crate::decoding::dictionary::Shared;
use crate::decoding::errors::DictionaryDecodeError;
use crate::decoding::Dictionary;
use crate::fse::fse_encoder::FSETable;
use crate::huff0::huff0_encoder::HuffmanTable;

/// A dictionary prepared for compressing against it, see [`crate::encoding::FrameCompressor::set_dictionary`].
///
/// Frames compressed against it name its ID, and decoding them needs the same dictionary.
/// Cloning it is cheap (the content is shared), for compressors on several threads.
#[derive(Clone)]
pub struct EncoderDictionary {
    /// The ID frames name, `None` for a raw content dictionary
    pub(crate) id: Option<u32>,
    /// What matches can refer to before the frame's data
    pub(crate) content: Shared<[u8]>,
    /// The Huffman table the first block can use for its literals
    pub(crate) huffman: Option<HuffmanTable>,
    /// The tables of literal lengths, match lengths and offsets the first block can repeat
    pub(crate) fse: Option<[FSETable; 3]>,
    /// The repeat offsets the frame starts with
    pub(crate) offset_hist: [u32; 3],
}

/// The first 4 bytes of a dictionary in the format of the reference implementation
const MAGIC_NUM: [u8; 4] = [0x37, 0xA4, 0x30, 0xEC];

impl EncoderDictionary {
    /// A dictionary in the format of the reference implementation (as `zstd --train` or
    /// [`crate::dictionary::train`] make it). Like the reference implementation, bytes that don't
    /// start with its magic number are the content of a raw dictionary, which has no ID and no
    /// tables. Empty bytes are a dictionary with nothing in it.
    pub fn new(raw: &[u8]) -> Result<Self, DictionaryDecodeError> {
        if !raw.starts_with(&MAGIC_NUM) {
            return Ok(Self::raw_content(raw));
        }
        Ok(Self::from_dictionary(&Dictionary::decode_dict(raw)?))
    }

    /// A raw content dictionary: only content for matches to refer to
    pub fn raw_content(content: &[u8]) -> Self {
        Self {
            id: None,
            content: Shared::from(content),
            huffman: None,
            fse: None,
            offset_hist: [1, 4, 8],
        }
    }

    /// The same dictionary as the decoder uses
    pub fn from_dictionary(dict: &Dictionary) -> Self {
        let table = |fse: &crate::fse::FSETable| {
            FSETable::from_probabilities(&fse.symbol_probabilities, fse.accuracy_log)
        };
        Self {
            // An ID of 0 means no dictionary in a frame header
            id: (dict.id != 0).then_some(dict.id),
            content: Shared::from(dict.dict_content.as_slice()),
            huffman: dict
                .huf
                .table
                .all_weights()
                .map(|weights| HuffmanTable::build_from_weights(&weights)),
            fse: Some([
                table(&dict.fse.literal_lengths),
                table(&dict.fse.match_lengths),
                table(&dict.fse.offsets),
            ]),
            offset_hist: dict.offset_hist,
        }
    }

    /// The ID frames compressed against this dictionary name in their header
    pub fn id(&self) -> Option<u32> {
        self.id
    }

    /// The content matches can refer to
    pub fn content(&self) -> &[u8] {
        &self.content
    }
}

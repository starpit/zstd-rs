//! Compressing against a dictionary, checked against the reference implementation

use ruzstd::decoding::{Dictionary, FrameDecoder};
use ruzstd::encoding::{CompressionLevel, EncoderDictionary, FrameCompressor};

/// Many small files that share a lot: the source files of this crate
fn samples() -> Vec<Vec<u8>> {
    fn walk(dir: &std::path::Path, out: &mut Vec<Vec<u8>>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(std::fs::read(path).unwrap());
            }
        }
    }
    let mut out = Vec::new();
    walk(
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src")),
        &mut out,
    );
    out
}

fn compress(dictionary: Option<&[u8]>, data: &[u8], level: CompressionLevel) -> Vec<u8> {
    let mut output = Vec::new();
    let mut compressor = FrameCompressor::new(level);
    if let Some(raw) = dictionary {
        compressor.set_dictionary(EncoderDictionary::new(raw).unwrap());
    }
    compressor.set_source(data);
    compressor.set_drain(&mut output);
    compressor.compress();
    output
}

fn decode_ruzstd(dictionary: &[u8], frame: &[u8], len: usize) -> Vec<u8> {
    let mut decoder = FrameDecoder::new();
    // A copy decodes like the original (decoders on several threads share one this way)
    let parsed = Dictionary::decode_dict(dictionary).unwrap();
    decoder.add_dict(parsed.clone()).unwrap();
    // decode_all_to_vec decodes into the spare capacity
    let mut output = Vec::with_capacity(len);
    decoder.decode_all_to_vec(frame, &mut output).unwrap();
    output
}

#[test]
fn frames_against_a_reference_dictionary_decode_with_both_decoders() {
    let samples = samples();
    let dictionary = zstd::dict::from_samples(&samples, 64 * 1024).unwrap();
    let mut zstd_decoder = zstd::bulk::Decompressor::with_dictionary(&dictionary).unwrap();
    for level in [
        CompressionLevel::Fastest,
        CompressionLevel::Default,
        CompressionLevel::Better,
        CompressionLevel::Best,
    ] {
        let (mut ours, mut plain) = (0, 0);
        for sample in &samples {
            let frame = compress(Some(&dictionary), sample, level);
            assert_eq!(&decode_ruzstd(&dictionary, &frame, sample.len()), sample);
            assert_eq!(
                &zstd_decoder.decompress(&frame, sample.len()).unwrap(),
                sample
            );
            ours += frame.len();
            plain += compress(None, sample, level).len();
        }
        eprintln!("{level:?}: {ours} bytes against the dictionary, {plain} without");
        assert!(ours < plain);
    }
    let mut reference = zstd::bulk::Compressor::with_dictionary(3, &dictionary).unwrap();
    let theirs: usize = samples
        .iter()
        .map(|s| reference.compress(s).unwrap().len())
        .sum();
    eprintln!("libzstd level 3 against the dictionary: {theirs} bytes");
}

#[test]
fn raw_content_and_empty_dictionaries() {
    let samples = samples();
    let content: Vec<u8> = samples[..4].concat();
    for sample in &samples[4..12] {
        let frame = compress(Some(&content), sample, CompressionLevel::Default);
        let mut zstd_decoder = zstd::bulk::Decompressor::with_dictionary(&content).unwrap();
        assert_eq!(
            &zstd_decoder.decompress(&frame, sample.len()).unwrap(),
            sample
        );
        // An empty dictionary is no dictionary
        let frame = compress(Some(&[]), sample, CompressionLevel::Default);
        assert_eq!(&zstd::decode_all(frame.as_slice()).unwrap(), sample);
    }
}

#[cfg(feature = "dict_builder")]
#[test]
fn trained_dictionaries_work_with_both_implementations() {
    let samples = samples();
    // Trained on the even samples, measured on the odd ones
    let (train, test): (Vec<_>, Vec<_>) = samples.iter().enumerate().partition(|(i, _)| i % 2 == 0);
    let train: Vec<&Vec<u8>> = train.into_iter().map(|(_, s)| s).collect();
    let test: Vec<&Vec<u8>> = test.into_iter().map(|(_, s)| s).collect();
    for max_size in [16 * 1024, 64 * 1024] {
        let ours = ruzstd::dictionary::train(&train, max_size).unwrap();
        let theirs = zstd::dict::from_samples(&train, max_size).unwrap();
        assert!(ours.len() <= max_size);
        let mut sizes = Vec::new();
        for (name, dictionary) in [("ruzstd", &ours), ("libzstd", &theirs)] {
            let mut zstd_compressor =
                zstd::bulk::Compressor::with_dictionary(3, dictionary).unwrap();
            let mut zstd_decoder = zstd::bulk::Decompressor::with_dictionary(dictionary).unwrap();
            let (mut by_ruzstd, mut by_zstd) = (0, 0);
            for sample in &test {
                let frame = compress(Some(dictionary), sample, CompressionLevel::Default);
                assert_eq!(
                    &zstd_decoder.decompress(&frame, sample.len()).unwrap(),
                    *sample
                );
                by_ruzstd += frame.len();
                let frame = zstd_compressor.compress(sample).unwrap();
                assert_eq!(&decode_ruzstd(dictionary, &frame, sample.len()), *sample);
                by_zstd += frame.len();
            }
            eprintln!(
                "{max_size} byte dictionary by {name} ({} bytes): ruzstd Default {by_ruzstd}, libzstd 3 {by_zstd}",
                dictionary.len()
            );
            sizes.push(by_zstd);
        }
        // Our dictionary is at most a little worse than the reference's, with the same compressor
        assert!(sizes[0] as f64 <= sizes[1] as f64 * 1.05, "{:?}", sizes);
    }
}

/// One compressor for many frames, and a change of dictionary in between: frames must not use the
/// indexed content of the dictionary before. Decoded by decoders sharing one parsed dictionary.
#[test]
fn reused_compressor_and_shared_dictionaries() {
    use std::sync::Arc;
    let samples = samples();
    let (first, second) = samples.split_at(samples.len() / 2);
    let dict_a = zstd::dict::from_samples(first, 16 * 1024).unwrap();
    let dict_b = zstd::dict::from_samples(second, 16 * 1024).unwrap();
    let shared_a = Arc::new(Dictionary::decode_dict(&dict_a).unwrap());
    let shared_b = Arc::new(Dictionary::decode_dict(&dict_b).unwrap());
    let mut compressor = FrameCompressor::new(CompressionLevel::Default);
    for (dictionary, shared) in [
        (&dict_a, &shared_a),
        (&dict_b, &shared_b),
        (&dict_a, &shared_a),
    ] {
        compressor.set_dictionary(EncoderDictionary::new(dictionary).unwrap());
        for sample in &samples {
            compressor.set_source(sample.as_slice());
            compressor.set_drain(Vec::new());
            compressor.compress();
            let frame = compressor.take_drain().unwrap();
            let mut decoder = FrameDecoder::new();
            decoder.add_shared_dict(Arc::clone(shared));
            let mut output = Vec::with_capacity(sample.len());
            decoder.decode_all_to_vec(&frame, &mut output).unwrap();
            assert_eq!(&output, sample);
            // The same frame as a fresh compressor makes it
            assert_eq!(
                frame,
                compress(Some(dictionary), sample, CompressionLevel::Default)
            );
        }
    }
}

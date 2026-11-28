//! Decoding with a reused `FrameDecoder` into a vector with enough capacity allocates nothing
//! after the first frame.

use ruzstd::decoding::FrameDecoder;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller's guarantees are passed on
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's guarantees are passed on
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller's guarantees are passed on
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn input() -> Vec<u8> {
    let mut data = Vec::new();
    let mut files: Vec<_> =
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/decodecorpus_files"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_none_or(|e| e != "zst"))
            .collect();
    files.sort();
    for file in files.iter().take(40) {
        data.extend(std::fs::read(file).unwrap());
    }
    data
}

#[test]
fn reused_decoder_does_not_allocate() {
    let data = input();
    let frames: Vec<Vec<u8>> = [
        CompressionLevel::Fastest,
        CompressionLevel::Default,
        CompressionLevel::Better,
        CompressionLevel::Best,
    ]
    .iter()
    .map(|&level| compress_to_vec(data.as_slice(), level))
    .collect();

    let mut decoder = FrameDecoder::new();
    let mut output = Vec::with_capacity(data.len());
    // Warm up: the decoder's buffers grow to what the frames need
    for frame in &frames {
        output.clear();
        decoder.decode_all_to_vec(frame, &mut output).unwrap();
        assert_eq!(output, data);
    }
    for frame in &frames {
        output.clear();
        let before = ALLOCATIONS.load(Ordering::Relaxed);
        decoder.decode_all_to_vec(frame, &mut output).unwrap();
        let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;
        assert_eq!(output.len(), data.len());
        assert_eq!(
            allocations, 0,
            "allocations decoding a frame with a warm decoder"
        );
    }
}

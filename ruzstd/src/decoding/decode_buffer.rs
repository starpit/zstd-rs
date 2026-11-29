// Parts of this file follow libzstd's lib/decompress/zstd_decompress_block.c and lib/common/zstd_internal.h
// (wildcopy and the copies of overlapping matches).
// libzstd: Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved. Used under its
// BSD license, in LICENSE-zstd (libzstd is also available under the GPLv2).

use crate::decoding::dictionary::{Dictionary, Shared};
use crate::io::{Error, Read, Write};
use alloc::vec::Vec;
#[cfg(feature = "hash")]
use core::hash::Hasher;

use super::ringbuffer::RingBuffer;
use crate::decoding::errors::DecodeBufferError;

pub struct DecodeBuffer {
    buffer: Storage,
    /// The ring buffer while decoding in place (see [`DecodeBuffer::start_in_place`]), kept for
    /// the next frame that needs it instead of allocating it again
    parked: RingBuffer,
    /// The dictionary of the frame, if it has one: matches can reach into its content
    pub dict: Option<Shared<Dictionary>>,

    pub window_size: usize,
    total_output_counter: u64,
    #[cfg(feature = "hash")]
    pub hash: twox_hash::XxHash64,
    /// Whether the decoded data is hashed (only needed for frames with a checksum)
    #[cfg(feature = "hash")]
    pub hashing: bool,
}

impl Read for DecodeBuffer {
    fn read(&mut self, target: &mut [u8]) -> Result<usize, Error> {
        let max_amount = self.can_drain_to_window_size().unwrap_or(0);
        let amount = max_amount.min(target.len());

        let mut written = 0;
        self.drain_to(amount, |buf| {
            target[written..][..buf.len()].copy_from_slice(buf);
            written += buf.len();
            (buf.len(), Ok(()))
        })?;
        Ok(amount)
    }
}

impl DecodeBuffer {
    pub fn new(window_size: usize) -> DecodeBuffer {
        DecodeBuffer {
            buffer: Storage::Ring(RingBuffer::new()),
            parked: RingBuffer::new(),
            dict: None,
            window_size,
            total_output_counter: 0,
            #[cfg(feature = "hash")]
            hash: twox_hash::XxHash64::with_seed(0),
            #[cfg(feature = "hash")]
            hashing: true,
        }
    }

    /// Starts a frame with the given window size. The ring buffer is only made large enough for
    /// the window when it is used (see [`DecodeBuffer::reserve_window`]), frames decoded in place
    /// don't need it.
    pub fn reset(&mut self, window_size: usize) {
        self.window_size = window_size;
        self.buffer.clear();
        self.dict = None;
        self.total_output_counter = 0;
        #[cfg(feature = "hash")]
        {
            self.hash = twox_hash::XxHash64::with_seed(0);
        }
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// Makes the ring buffer large enough for the window, if it is in use, so it doesn't grow
    /// bit by bit while decoding
    pub fn reserve_window(&mut self) {
        if let Storage::Ring(ring) = &mut self.buffer {
            ring.reserve(self.window_size);
        }
    }

    pub fn extend_and_fill(&mut self, fill_with: u8, fill_length: usize) {
        self.buffer.extend_and_fill(fill_with, fill_length);
    }

    pub fn extend_from_reader<R: Read>(
        &mut self,
        read: R,
        fill_length: usize,
    ) -> Result<(), crate::io::Error> {
        self.buffer.extend_from_reader(read, fill_length)
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buffer.extend(data);
        self.total_output_counter += data.len() as u64;
    }

    /// Push the first `len` bytes of `data`, using the rest of `data` to copy faster.
    #[inline(always)]
    pub fn push_prefix(&mut self, data: &[u8], len: usize) {
        self.buffer.extend_from_prefix(data, len);
        self.total_output_counter += len as u64;
    }

    #[inline(always)]
    pub fn repeat(&mut self, offset: usize, match_length: usize) -> Result<(), DecodeBufferError> {
        if offset > self.buffer.len() {
            return self.repeat_from_dict(offset, match_length);
        }
        let buffer = match &mut self.buffer {
            Storage::Linear(linear) => {
                linear.repeat(offset, match_length);
                self.total_output_counter += match_length as u64;
                return Ok(());
            }
            Storage::Ring(ring) => ring,
        };
        {
            let buf_len = buffer.len();
            let start_idx = buf_len - offset;
            let end_idx = start_idx + match_length;

            buffer.reserve(match_length);
            if end_idx > buf_len {
                // We need to copy in chunks.
                Self::repeat_in_chunks(buffer, offset, match_length, start_idx);
            } else {
                // can just copy parts of the existing buffer
                // SAFETY: Requirements checked:
                // 1. start_idx + match_length must be <= self.buffer.len()
                //      We know that:
                //      1. start_idx = self.buffer.len() - offset
                //      2. end_idx = start_idx + match_length
                //      3. end_idx <= self.buffer.len()
                //      Thus follows: start_idx + match_length <= self.buffer.len()
                //
                // 2. explicitly reserved enough memory for the whole match_length
                unsafe { buffer.extend_from_within_unchecked(start_idx, match_length) };
            }

            self.total_output_counter += match_length as u64;
            Ok(())
        }
    }

    fn repeat_in_chunks(
        buffer: &mut RingBuffer,
        offset: usize,
        match_length: usize,
        start_idx: usize,
    ) {
        // The match repeats the `offset` bytes at start_idx. After each copy the repeated pattern
        // starting at start_idx is longer, so the next copy can be as long as everything from
        // start_idx to the end: offset, 2*offset, 4*offset, ... This keeps every copy aligned to
        // the pattern (copied is always a multiple of offset) and needs only
        // log2(match_length / offset) copies instead of match_length / offset.
        let mut copied = 0;
        while copied < match_length {
            let chunksize = usize::min(offset + copied, match_length - copied);

            // SAFETY: Requirements checked:
            // 1. start_idx + chunksize must be <= self.buffer.len()
            //      We know that:
            //      1. start_idx = buffer.len() - offset before the first iteration
            //      2. the buffer has grown by `copied` bytes since then
            //      3. chunksize <= offset + copied
            //
            //      Thus follows: start_idx + chunksize <= start_idx + offset + copied == self.buffer.len()
            //
            // 2. explicitly reserved enough memory for the whole match_length
            unsafe { buffer.extend_from_within_unchecked(start_idx, chunksize) };
            copied += chunksize;
        }
    }

    #[cold]
    fn repeat_from_dict(
        &mut self,
        offset: usize,
        match_length: usize,
    ) -> Result<(), DecodeBufferError> {
        if self.total_output_counter <= self.window_size as u64 {
            // at least part of that repeat is from the dictionary content
            let bytes_from_dict = offset - self.buffer.len();
            let dict_content: &[u8] = self.dict.as_deref().map_or(&[], |d| &d.dict_content);

            if bytes_from_dict > dict_content.len() {
                return Err(DecodeBufferError::NotEnoughBytesInDictionary {
                    got: dict_content.len(),
                    need: bytes_from_dict,
                });
            }

            if bytes_from_dict < match_length {
                let dict_slice = &dict_content[dict_content.len() - bytes_from_dict..];
                self.buffer.extend(dict_slice);

                self.total_output_counter += bytes_from_dict as u64;
                return self.repeat(self.buffer.len(), match_length - bytes_from_dict);
            } else {
                let low = dict_content.len() - bytes_from_dict;
                let high = low + match_length;
                let dict_slice = &dict_content[low..high];
                self.buffer.extend(dict_slice);
            }
            Ok(())
        } else {
            Err(DecodeBufferError::OffsetTooBig {
                offset,
                buf_len: self.buffer.len(),
            })
        }
    }

    /// Check if and how many bytes can currently be drawn from the buffer
    pub fn can_drain_to_window_size(&self) -> Option<usize> {
        if self.buffer.len() > self.window_size {
            Some(self.buffer.len() - self.window_size)
        } else {
            None
        }
    }

    //How many bytes can be drained if the window_size does not have to be maintained
    pub fn can_drain(&self) -> usize {
        self.buffer.len()
    }

    /// Drain as much as possible while retaining enough so that decoding si still possible with the required window_size
    /// At best call only if can_drain_to_window_size reports a 'high' number of bytes to reduce allocations
    pub fn drain_to_window_size(&mut self) -> Option<Vec<u8>> {
        //TODO investigate if it is possible to return the std::vec::Drain iterator directly without collecting here
        match self.can_drain_to_window_size() {
            None => None,
            Some(can_drain) => {
                let mut vec = Vec::with_capacity(can_drain);
                self.drain_to(can_drain, |buf| {
                    vec.extend_from_slice(buf);
                    (buf.len(), Ok(()))
                })
                .ok()?;
                Some(vec)
            }
        }
    }

    pub fn drain_to_window_size_writer(&mut self, mut sink: impl Write) -> Result<usize, Error> {
        match self.can_drain_to_window_size() {
            None => Ok(0),
            Some(can_drain) => self.drain_to(can_drain, |buf| write_all_bytes(&mut sink, buf)),
        }
    }

    /// drain the buffer completely
    pub fn drain(&mut self) -> Vec<u8> {
        let (slice1, slice2) = self.buffer.as_slices();
        #[cfg(feature = "hash")]
        {
            if self.hashing {
                self.hash.write(slice1);
                self.hash.write(slice2);
            }
        }

        let mut vec = Vec::with_capacity(slice1.len() + slice2.len());
        vec.extend_from_slice(slice1);
        vec.extend_from_slice(slice2);
        self.buffer.clear();
        vec
    }

    pub fn drain_to_writer(&mut self, mut sink: impl Write) -> Result<usize, Error> {
        let write_limit = self.buffer.len();
        self.drain_to(write_limit, |buf| write_all_bytes(&mut sink, buf))
    }

    pub fn read_all(&mut self, target: &mut [u8]) -> Result<usize, Error> {
        let amount = self.buffer.len().min(target.len());

        let mut written = 0;
        self.drain_to(amount, |buf| {
            target[written..][..buf.len()].copy_from_slice(buf);
            written += buf.len();
            (buf.len(), Ok(()))
        })?;
        Ok(amount)
    }

    /// Semantics of write_bytes:
    /// Should dump as many of the provided bytes as possible to whatever sink until no bytes are left or an error is encountered
    /// Return how many bytes have actually been dumped to the sink.
    fn drain_to(
        &mut self,
        amount: usize,
        mut write_bytes: impl FnMut(&[u8]) -> (usize, Result<(), Error>),
    ) -> Result<usize, Error> {
        if amount == 0 {
            return Ok(0);
        }

        struct DrainGuard<'a> {
            buffer: &'a mut Storage,
            amount: usize,
        }

        impl Drop for DrainGuard<'_> {
            fn drop(&mut self) {
                if self.amount != 0 {
                    self.buffer.drop_first_n(self.amount);
                }
            }
        }

        let mut drain_guard = DrainGuard {
            buffer: &mut self.buffer,
            amount: 0,
        };

        let (slice1, slice2) = drain_guard.buffer.as_slices();
        let n1 = slice1.len().min(amount);
        let n2 = slice2.len().min(amount - n1);

        if n1 != 0 {
            let (written1, res1) = write_bytes(&slice1[..n1]);
            #[cfg(feature = "hash")]
            if self.hashing {
                self.hash.write(&slice1[..written1]);
            }
            drain_guard.amount += written1;

            // Apparently this is what clippy thinks is the best way of expressing this
            res1?;

            // Only if the first call to write_bytes was not a partial write we can continue with slice2
            // Partial writes SHOULD never happen without res1 being an error, but lets just protect against it anyways.
            if written1 == n1 && n2 != 0 {
                let (written2, res2) = write_bytes(&slice2[..n2]);
                #[cfg(feature = "hash")]
                if self.hashing {
                    self.hash.write(&slice2[..written2]);
                }
                drain_guard.amount += written2;

                // Apparently this is what clippy thinks is the best way of expressing this
                res2?;
            }
        }

        let amount_written = drain_guard.amount;
        // Make sure we don't accidentally drop `DrainGuard` earlier.
        drop(drain_guard);

        Ok(amount_written)
    }
}

impl DecodeBuffer {
    /// Decode directly into `output` from now on, after its current content, instead of into
    /// the ring buffer. Draining with [`DecodeBuffer::drain_in_place`] leaves the decoded data
    /// where it is and only marks it as drained (and hashes it), so [`DecodeBuffer::finish_in_place`]
    /// returns the output with everything that was drained appended.
    ///
    /// The capacity of `output` is used, it only grows if more is decoded than fits, which callers
    /// treat as an error.
    pub fn start_in_place(&mut self, output: Vec<u8>) {
        debug_assert_eq!(self.buffer.len(), 0);
        let start = output.len();
        let previous = core::mem::replace(
            &mut self.buffer,
            Storage::Linear(LinearBuffer {
                data: output,
                window_start: start,
            }),
        );
        if let Storage::Ring(ring) = previous {
            self.parked = ring;
        }
    }

    /// While decoding in place: marks up to `max` bytes as drained, unless `all` is set keeping
    /// the window. Returns how many bytes were marked.
    pub fn drain_in_place(&mut self, max: usize, all: bool) -> usize {
        let available = if all {
            self.can_drain()
        } else {
            self.can_drain_to_window_size().unwrap_or(0)
        };
        let amount = available.min(max);
        let Storage::Linear(linear) = &mut self.buffer else {
            panic!("not decoding in place");
        };
        #[cfg(feature = "hash")]
        if self.hashing {
            self.hash
                .write(&linear.data[linear.window_start..linear.window_start + amount]);
        }
        linear.window_start += amount;
        amount
    }

    /// While decoding in place and if there is room for `room` more bytes and what copies may
    /// write past them: the output, its length and where the window starts.
    #[inline(always)]
    pub(crate) fn in_place_room(&mut self, room: usize) -> Option<(*mut u8, usize, usize)> {
        match &mut self.buffer {
            Storage::Linear(linear) if linear.has_room_for_wildcopy(room) => Some((
                linear.data.as_mut_ptr(),
                linear.data.len(),
                linear.window_start,
            )),
            _ => None,
        }
    }

    /// While decoding in place: makes the output `end` bytes long, after bytes have been written
    /// to the pointer [`DecodeBuffer::in_place_room`] returned.
    ///
    /// # Safety
    /// `end` must be at least the current length, the bytes up to `end` must have been written
    /// and fit in the capacity.
    #[inline(always)]
    pub(crate) unsafe fn set_in_place_end(&mut self, end: usize) {
        let Storage::Linear(linear) = &mut self.buffer else {
            unreachable!("not decoding in place");
        };
        let old = linear.data.len();
        debug_assert!(end >= old && end <= linear.data.capacity());
        // SAFETY: guaranteed by the caller
        unsafe { linear.data.set_len(end) };
        self.total_output_counter += (end - old) as u64;
    }

    /// How much of the output (including what it held before) is drained while decoding in place
    pub fn drained_in_place(&self) -> usize {
        match &self.buffer {
            Storage::Linear(linear) => linear.window_start,
            Storage::Ring(_) => 0,
        }
    }

    /// Ends [`DecodeBuffer::start_in_place`] and returns the output, which ends with the data
    /// that was drained. Data that was not drained is dropped.
    pub fn finish_in_place(&mut self) -> Vec<u8> {
        let ring = core::mem::replace(&mut self.parked, RingBuffer::new());
        match core::mem::replace(&mut self.buffer, Storage::Ring(ring)) {
            Storage::Linear(mut linear) => {
                linear.data.truncate(linear.window_start);
                linear.data
            }
            Storage::Ring(ring) => {
                self.buffer = Storage::Ring(ring);
                panic!("not decoding in place");
            }
        }
    }
}

/// Where a [`DecodeBuffer`] keeps the decoded data. The methods are those of [`RingBuffer`].
enum Storage {
    /// Keeps the window, data is copied out of it when it is drained
    Ring(RingBuffer),
    /// The output itself, see [`DecodeBuffer::start_in_place`]
    Linear(LinearBuffer),
}

impl Storage {
    #[inline(always)]
    fn len(&self) -> usize {
        match self {
            Storage::Ring(ring) => ring.len(),
            Storage::Linear(linear) => linear.data.len() - linear.window_start,
        }
    }

    fn clear(&mut self) {
        match self {
            Storage::Ring(ring) => ring.clear(),
            // Like the ring buffer, data that was not drained is dropped
            Storage::Linear(linear) => linear.data.truncate(linear.window_start),
        }
    }

    #[inline(always)]
    fn extend(&mut self, data: &[u8]) {
        match self {
            Storage::Ring(ring) => ring.extend(data),
            Storage::Linear(linear) => linear.extend(data),
        }
    }

    #[inline(always)]
    fn extend_from_prefix(&mut self, data: &[u8], len: usize) {
        match self {
            Storage::Ring(ring) => ring.extend_from_prefix(data, len),
            Storage::Linear(linear) => linear.extend_from_prefix(data, len),
        }
    }

    fn extend_and_fill(&mut self, fill_with: u8, fill_length: usize) {
        match self {
            Storage::Ring(ring) => ring.extend_and_fill(fill_with, fill_length),
            Storage::Linear(linear) => {
                linear.reserve(fill_length);
                linear
                    .data
                    .resize(linear.data.len() + fill_length, fill_with);
            }
        }
    }

    fn extend_from_reader<R: Read>(
        &mut self,
        mut read: R,
        fill_length: usize,
    ) -> Result<(), crate::io::Error> {
        match self {
            Storage::Ring(ring) => ring.extend_from_reader(read, fill_length),
            Storage::Linear(linear) => {
                linear.reserve(fill_length);
                let end = linear.data.len();
                linear.data.resize(end + fill_length, 0);
                // Like the ring buffer, nothing is added if reading fails
                read.read_exact(&mut linear.data[end..])
                    .inspect_err(|_| linear.data.truncate(end))
            }
        }
    }

    fn as_slices(&self) -> (&[u8], &[u8]) {
        match self {
            Storage::Ring(ring) => ring.as_slices(),
            Storage::Linear(linear) => (&linear.data[linear.window_start..], &[]),
        }
    }

    fn drop_first_n(&mut self, amount: usize) {
        match self {
            Storage::Ring(ring) => ring.drop_first_n(amount),
            Storage::Linear(linear) => {
                linear.window_start += usize::min(amount, linear.data.len() - linear.window_start)
            }
        }
    }
}

/// Decoded data kept in the output, see [`DecodeBuffer::start_in_place`].
///
/// `data[..window_start]` is the output so far, `data[window_start..]` is what the ring buffer
/// would hold. The spare capacity of `data` is room for more, which lets copies run past their
/// end in fixed size chunks where there is room.
struct LinearBuffer {
    data: Vec<u8>,
    window_start: usize,
}

impl LinearBuffer {
    /// Makes room for `amount` more bytes
    #[inline(always)]
    fn reserve(&mut self, amount: usize) {
        if self.data.capacity() - self.data.len() < amount {
            self.grow(amount);
        }
    }

    /// More is decoded than fits, which is an error for the caller. It stops decoding soon, but
    /// how soon depends on the window. Grow by a quarter (at least a block), so this neither
    /// reallocates too often nor allocates much more than needed.
    #[cold]
    #[inline(never)]
    fn grow(&mut self, amount: usize) {
        let grow = usize::max(crate::common::MAX_BLOCK_SIZE as usize, self.data.len() / 4);
        self.data.reserve_exact(usize::max(amount, grow));
    }

    /// Whether `amount` bytes and what copies of them may write past their end fit
    #[inline(always)]
    fn has_room_for_wildcopy(&self, amount: usize) -> bool {
        self.data.capacity() - self.data.len() >= amount + WILDCOPY_OVERLENGTH
    }

    fn extend(&mut self, data: &[u8]) {
        self.reserve(data.len());
        self.data.extend_from_slice(data);
    }

    /// Like [`RingBuffer::extend_from_prefix`]: appends `data[..len]`, the rest of `data` allows
    /// copying in chunks that run past `len`
    #[inline(always)]
    fn extend_from_prefix(&mut self, data: &[u8], len: usize) {
        assert!(len <= data.len());
        if self.has_room_for_wildcopy(len) && wildcopy_len(len) <= data.len() {
            let end = self.data.len();
            // SAFETY: the chunks read from `data` stay within it (checked above), the chunks
            // written stay within the capacity, which has WILDCOPY_OVERLENGTH bytes more than
            // `len` (checked above), and the two don't overlap since `data` is borrowed.
            // Everything up to `end + len` has been written when the length is set.
            unsafe {
                wildcopy(self.data.as_mut_ptr().add(end), data.as_ptr(), len);
                self.data.set_len(end + len);
            }
        } else {
            self.reserve(len);
            self.data.extend_from_slice(&data[..len]);
        }
    }

    /// Appends `match_length` bytes copied from `offset` bytes back.
    /// `offset` must be at most `self.data.len() - self.window_start`.
    #[inline(always)]
    fn repeat(&mut self, offset: usize, match_length: usize) {
        debug_assert!(offset <= self.data.len() - self.window_start);
        let end = self.data.len();
        if offset > 0 && offset <= end && self.has_room_for_wildcopy(match_length) {
            // SAFETY: the match is copied from the `offset` bytes before the end, which are in
            // the output (checked above), the copy writes within the capacity, which has
            // WILDCOPY_OVERLENGTH bytes more than `match_length` (checked above). Everything up
            // to `end + match_length` has been written when the length is set.
            unsafe {
                copy_match(self.data.as_mut_ptr(), end, offset, match_length);
                self.data.set_len(end + match_length);
            }
        } else {
            self.reserve(match_length);
            // The match repeats the `offset` bytes at start. After each copy the repeated pattern
            // is longer, so the copies double in size (like in the ring buffer)
            let start = end - offset;
            let mut copied = 0;
            while copied < match_length {
                let chunk = usize::min(offset + copied, match_length - copied);
                self.data.extend_from_within(start..start + chunk);
                copied += chunk;
            }
        }
    }
}

/// Copies in chunks of this size where there is room for them
const WILDCOPY_CHUNK: usize = 16;

/// How many bytes [`wildcopy`] and [`copy_match`] may write past the end of what they copy
pub(crate) const WILDCOPY_OVERLENGTH: usize = 2 * WILDCOPY_CHUNK;

/// How many bytes [`wildcopy`] reads and writes to copy `len` bytes: one chunk of 16, then
/// two at a time. Less than `len + WILDCOPY_OVERLENGTH`.
#[inline(always)]
pub(crate) const fn wildcopy_len(len: usize) -> usize {
    if len <= WILDCOPY_CHUNK {
        WILDCOPY_CHUNK
    } else {
        WILDCOPY_CHUNK + (len - WILDCOPY_CHUNK).next_multiple_of(2 * WILDCOPY_CHUNK)
    }
}

/// Copies `len` bytes from `src` to `dst` in chunks of 16 bytes: one chunk, then (like
/// `ZSTD_wildcopy`) two per step, so longer copies take half the steps. Reads and writes
/// [`wildcopy_len`] bytes, up to 31 too many (at least one chunk, even if `len` is 0).
///
/// # Safety
/// `src` must be readable and `dst` writable for `wildcopy_len(len)` bytes, and if they
/// overlap, `dst` must be at least 16 bytes after `src`, so every chunk is read before it is
/// overwritten and after the chunks before it have been written.
#[inline(always)]
pub(crate) unsafe fn wildcopy(dst: *mut u8, src: *const u8, len: usize) {
    // SAFETY: within the bounds the caller guarantees, a chunk doesn't overlap itself, and
    // the chunks are copied in order
    unsafe {
        core::ptr::copy_nonoverlapping(src, dst, WILDCOPY_CHUNK);
        let mut copied = WILDCOPY_CHUNK;
        while copied < len {
            core::ptr::copy_nonoverlapping(src.add(copied), dst.add(copied), WILDCOPY_CHUNK);
            let next = copied + WILDCOPY_CHUNK;
            core::ptr::copy_nonoverlapping(src.add(next), dst.add(next), WILDCOPY_CHUNK);
            copied += 2 * WILDCOPY_CHUNK;
        }
    }
}

/// Copies a match: writes `match_length` bytes to `out + end`, each byte a copy of the one
/// `offset` bytes before it. Writes up to [`WILDCOPY_OVERLENGTH`] bytes too many.
///
/// # Safety
/// `offset` must be in `1..=end`, `out` must be readable for the `end` bytes before
/// `out + end` and writable for `match_length + WILDCOPY_OVERLENGTH` bytes after it.
#[inline(always)]
pub(crate) unsafe fn copy_match(out: *mut u8, end: usize, offset: usize, match_length: usize) {
    debug_assert!(offset > 0 && offset <= end);
    // SAFETY: guaranteed by the caller
    unsafe { copy_match_to(out.add(end), offset, match_length) }
}

/// Like [`copy_match`], writes the match to `dst`.
///
/// # Safety
/// `offset` must be at least 1, `dst` must be readable for the `offset` bytes before it and
/// writable for `match_length + WILDCOPY_OVERLENGTH` bytes.
#[inline(always)]
pub(crate) unsafe fn copy_match_to(dst: *mut u8, offset: usize, match_length: usize) {
    debug_assert!(offset > 0);
    // SAFETY: the caller guarantees the bounds, the comments below that the copies only read
    // what has been written
    unsafe {
        let src = dst.sub(offset);
        if offset >= WILDCOPY_CHUNK {
            // Each chunk is read from at least a chunk before it, so it is complete
            wildcopy(dst, src, match_length);
        } else if offset >= 8 {
            copy_8_byte_chunks(dst, offset, match_length);
        } else {
            // The first 8 bytes one at a time. After that the pattern of `offset` bytes repeats
            // at a distance of at least 8 bytes, so 8 byte chunks can be copied from there.
            for i in 0..8 {
                *dst.add(i) = *src.add(i);
            }
            if match_length > 8 {
                // The smallest multiple of the offset that is at least 8, it is less than 8 more
                // than the offset, so the chunks start within the pattern
                const DISTANCE: [usize; 8] = [0, 8, 8, 9, 8, 10, 12, 14];
                copy_8_byte_chunks(dst.add(8), DISTANCE[offset], match_length - 8);
            }
        }
    }
}

/// Copies `len` bytes to `dst` from `distance` bytes before it, in chunks of 8 bytes.
///
/// # Safety
/// `distance` must be at least 8, the `distance` bytes before `dst` must be readable and
/// `dst` writable for `len + 8` bytes.
#[inline(always)]
unsafe fn copy_8_byte_chunks(dst: *mut u8, distance: usize, len: usize) {
    let mut copied = 0;
    loop {
        // SAFETY: each chunk is read from at least 8 bytes before it, so it doesn't overlap
        // itself and the bytes have been written
        unsafe {
            core::ptr::copy_nonoverlapping(dst.add(copied).sub(distance), dst.add(copied), 8);
        }
        copied += 8;
        if copied >= len {
            break;
        }
    }
}

fn write_all_bytes(mut sink: impl Write, buf: &[u8]) -> (usize, Result<(), Error>) {
    let mut written = 0;
    while written < buf.len() {
        match sink.write(&buf[written..]) {
            Ok(0) => return (written, Ok(())),
            Ok(w) => written += w,
            Err(e) => return (written, Err(e)),
        }
    }
    (written, Ok(()))
}

#[cfg(test)]
mod tests {
    use super::DecodeBuffer;
    use crate::io::{Error, ErrorKind, Write};
    #[cfg(feature = "hash")]
    use core::hash::Hasher;

    extern crate std;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn repeat_matches_bytewise_copy() {
        // Overlapping matches (offset < match_length) repeat the last `offset` bytes.
        // Draining different amounts first makes the copies wrap around the ring buffer
        // at different points.
        for drained in [0, 7, 100, 250] {
            for offset in 1..25 {
                for match_length in 0..200 {
                    let mut decode_buf = DecodeBuffer::new(1000);
                    decode_buf.push(&vec![0xEE; drained]);
                    decode_buf.drain();

                    let start: Vec<u8> = (0..30).collect();
                    decode_buf.push(&start);
                    decode_buf.repeat(offset, match_length).unwrap();

                    let mut expected = start.clone();
                    for _ in 0..match_length {
                        expected.push(expected[expected.len() - offset]);
                    }
                    assert_eq!(
                        decode_buf.drain(),
                        expected,
                        "drained {drained} offset {offset} match_length {match_length}"
                    );
                }
            }
        }
    }

    #[test]
    fn in_place_matches_ring_buffer() {
        // Random operations on a ring buffer and an in place buffer must give the same output,
        // lengths, errors and checksums
        let mut rng = 0x1234_5678u32;
        let mut random = move |below: u32| {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng % below.max(1)
        };
        for round in 0..200 {
            let window_size = 64 + random(2000) as usize;
            let capacity = random(20_000) as usize;
            let prefix: Vec<u8> = (0..random(50)).map(|x| x as u8).collect();

            let mut ring = DecodeBuffer::new(window_size);
            ring.reset(window_size);
            let mut ring_output = prefix.clone();
            ring_output.reserve_exact(capacity);
            let cap = ring_output.capacity();

            let mut in_place = DecodeBuffer::new(window_size);
            in_place.reset(window_size);
            let mut output = prefix.clone();
            output.reserve_exact(capacity);
            let cap2 = output.capacity();
            in_place.start_in_place(output);

            let literals: Vec<u8> = (0..300).map(|_| random(4) as u8).collect();
            for _ in 0..300 {
                match random(6) {
                    0 => {
                        let len = random(40) as usize;
                        let extra = random(40) as usize;
                        let data = &literals[..(len + extra).min(literals.len())];
                        let len = len.min(data.len());
                        ring.push_prefix(data, len);
                        in_place.push_prefix(data, len);
                    }
                    1 => {
                        let offset = 1 + random(300) as usize;
                        let len = random(200) as usize;
                        let a = ring.repeat(offset, len).is_ok();
                        let b = in_place.repeat(offset, len).is_ok();
                        assert_eq!(a, b, "round {round}");
                    }
                    2 => {
                        let len = random(100) as usize;
                        ring.extend_and_fill(7, len);
                        in_place.extend_and_fill(7, len);
                    }
                    3 => {
                        let data = &literals[..random(100) as usize];
                        ring.push(data);
                        in_place.push(data);
                    }
                    4 => {
                        let all = random(4) == 0;
                        let available = if all {
                            ring.can_drain()
                        } else {
                            ring.can_drain_to_window_size().unwrap_or(0)
                        };
                        let room = cap - ring_output.len();
                        // What appending within the capacity drained before
                        let fits = available.min(room);
                        ring.drain_to(fits, |buf| {
                            ring_output.extend_from_slice(buf);
                            (buf.len(), Ok(()))
                        })
                        .unwrap();

                        let room2 = cap2 - in_place.drained_in_place();
                        assert_eq!(in_place.drain_in_place(room2, all), fits);
                    }
                    _ => {}
                }
                assert_eq!(ring.len(), in_place.len(), "round {round}");
            }
            #[cfg(feature = "hash")]
            assert_eq!(ring.hash.finish(), in_place.hash.finish(), "round {round}");
            assert_eq!(in_place.finish_in_place(), ring_output, "round {round}");
        }
    }

    #[test]
    fn short_writer() {
        struct ShortWriter {
            buf: Vec<u8>,
            write_len: usize,
        }

        impl Write for ShortWriter {
            fn write(&mut self, buf: &[u8]) -> std::result::Result<usize, Error> {
                if buf.len() > self.write_len {
                    self.buf.extend_from_slice(&buf[..self.write_len]);
                    Ok(self.write_len)
                } else {
                    self.buf.extend_from_slice(buf);
                    Ok(buf.len())
                }
            }

            fn flush(&mut self) -> std::result::Result<(), Error> {
                Ok(())
            }
        }

        let mut short_writer = ShortWriter {
            buf: vec![],
            write_len: 10,
        };

        let mut decode_buf = DecodeBuffer::new(100);
        decode_buf.push(b"0123456789");
        decode_buf.repeat(10, 90).unwrap();
        let repeats = 1000;
        for _ in 0..repeats {
            assert_eq!(decode_buf.len(), 100);
            decode_buf.repeat(10, 50).unwrap();
            assert_eq!(decode_buf.len(), 150);
            decode_buf
                .drain_to_window_size_writer(&mut short_writer)
                .unwrap();
            assert_eq!(decode_buf.len(), 100);
        }

        assert_eq!(short_writer.buf.len(), repeats * 50);
        decode_buf.drain_to_writer(&mut short_writer).unwrap();
        assert_eq!(short_writer.buf.len(), repeats * 50 + 100);
    }

    #[test]
    fn wouldblock_writer() {
        struct WouldblockWriter {
            buf: Vec<u8>,
            last_blocked: usize,
            block_every: usize,
        }

        impl Write for WouldblockWriter {
            fn write(&mut self, buf: &[u8]) -> std::result::Result<usize, Error> {
                if self.last_blocked < self.block_every {
                    self.buf.extend_from_slice(buf);
                    self.last_blocked += 1;
                    Ok(buf.len())
                } else {
                    self.last_blocked = 0;
                    Err(Error::from(ErrorKind::WouldBlock))
                }
            }

            fn flush(&mut self) -> std::result::Result<(), Error> {
                Ok(())
            }
        }

        let mut short_writer = WouldblockWriter {
            buf: vec![],
            last_blocked: 0,
            block_every: 5,
        };

        let mut decode_buf = DecodeBuffer::new(100);
        decode_buf.push(b"0123456789");
        decode_buf.repeat(10, 90).unwrap();
        let repeats = 1000;
        for _ in 0..repeats {
            assert_eq!(decode_buf.len(), 100);
            decode_buf.repeat(10, 50).unwrap();
            assert_eq!(decode_buf.len(), 150);
            loop {
                match decode_buf.drain_to_window_size_writer(&mut short_writer) {
                    Ok(written) => {
                        if written == 0 {
                            break;
                        }
                    }
                    Err(e) => {
                        if e.kind() == ErrorKind::WouldBlock {
                            continue;
                        } else {
                            panic!("Unexpected error {:?}", e);
                        }
                    }
                }
            }
            assert_eq!(decode_buf.len(), 100);
        }

        assert_eq!(short_writer.buf.len(), repeats * 50);
        loop {
            match decode_buf.drain_to_writer(&mut short_writer) {
                Ok(written) => {
                    if written == 0 {
                        break;
                    }
                }
                Err(e) => {
                    if e.kind() == ErrorKind::WouldBlock {
                        continue;
                    } else {
                        panic!("Unexpected error {:?}", e);
                    }
                }
            }
        }
        assert_eq!(short_writer.buf.len(), repeats * 50 + 100);
    }
}

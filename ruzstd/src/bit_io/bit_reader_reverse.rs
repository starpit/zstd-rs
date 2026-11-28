use core::convert::TryInto;

/// Zstandard encodes some types of data in a way that the data must be read
/// back to front to decode it properly. `BitReaderReversed` provides a
/// convenient interface to do that.
#[derive(Clone, Copy)]
///
/// Invariant: the reader is new (`index == source.len()` and all 64 bits are consumed), or
/// `index == 0`, or `index + 8 <= source.len()` (the container holds the 8 bytes at `index`).
pub struct BitReaderReversed<'s> {
    /// The index of the last read byte in the source.
    index: usize,

    /// How many bits have been consumed from `bit_container`.
    bits_consumed: u8,

    /// How many bits have been consumed past the end of the input. Will be zero until all the input
    /// has been read.
    extra_bits: usize,

    /// The source data to read from.
    source: &'s [u8],

    /// The reader doesn't read directly from the source, it reads bits from here, and the container
    /// is "refilled" as it's emptied.
    bit_container: u64,
}

impl<'s> BitReaderReversed<'s> {
    /// How many bits are left to read by the reader.
    pub fn bits_remaining(&self) -> isize {
        self.index as isize * 8 + (64 - self.bits_consumed as isize) - self.extra_bits as isize
    }

    /// How many bytes are definitely still unread in the stream
    #[cfg(not(target_arch = "x86_64"))]
    pub fn byte_idx(&self) -> usize {
        self.index
    }

    pub fn new(source: &'s [u8]) -> BitReaderReversed<'s> {
        BitReaderReversed {
            index: source.len(),
            bits_consumed: 64,
            source,
            bit_container: 0,
            extra_bits: 0,
        }
    }

    /// Moves the window down by the bytes consumed in the container, without checks.
    ///
    /// # Safety
    ///
    /// `index` must be more than 0 and at least the number of bytes consumed
    /// (`bits_consumed / 8`).
    #[inline(always)]
    pub unsafe fn refill_unchecked(&mut self) {
        let bytes_consumed = self.bits_consumed as usize / 8;
        debug_assert!(self.index > 0 && self.index >= bytes_consumed);
        // If the reader wasn't byte aligned, the byte that was partially read is now in the highest order bits in the `bit_container`
        self.index -= bytes_consumed;
        // Some bits of the `bits_container` might have been consumed already because we read the window byte aligned
        self.bits_consumed &= 7;
        debug_assert!(self.index + 8 <= self.source.len());
        // SAFETY: with index > 0 the reader is new or has the 8 bytes at index (see the invariant
        // of the struct). New, all 8 bytes are consumed, so the index moves from the end of the
        // source to 8 bytes before it, otherwise it doesn't move up. Either way the 8 bytes at
        // the new index are within the source.
        let bytes = unsafe {
            self.source
                .as_ptr()
                .add(self.index)
                .cast::<u64>()
                .read_unaligned()
        };
        self.bit_container = u64::from_le(bytes);
    }

    /// We refill the container in full bytes, shifting the still unread portion to the left, and filling the lower bits with new data
    /// This ensures that at least 56 bits are readable before a new refill is necessary
    ///
    /// The common case, moving the window down while enough source is left, is inlined; the
    /// end of the source is handled out of line in `refill_slow`.
    #[inline(always)]
    pub fn refill(&mut self) {
        let bytes_consumed = self.bits_consumed as usize / 8;
        if bytes_consumed != 0 && self.index >= bytes_consumed {
            // SAFETY: index is at least bytes_consumed, which isn't 0
            unsafe { self.refill_unchecked() };
        } else if bytes_consumed != 0 {
            // By value, so the reader's address doesn't escape and it can stay in registers
            *self = Self::refill_slow(*self, bytes_consumed);
        }
    }

    /// Refill when fewer than `bytes_consumed` bytes of the source are left.
    #[cold]
    #[inline(never)]
    fn refill_slow(mut reader: Self, bytes_consumed: usize) -> Self {
        reader.refill_slow_in_place(bytes_consumed);
        reader
    }

    fn refill_slow_in_place(&mut self, bytes_consumed: usize) {
        debug_assert!(self.index < bytes_consumed);
        if self.index > 0 {
            // Read the last portion of source into the `bit_container`
            if self.source.len() >= 8 {
                self.bit_container = u64::from_le_bytes((&self.source[..8]).try_into().unwrap());
            } else {
                let mut value = [0; 8];
                value[..self.source.len()].copy_from_slice(self.source);
                self.bit_container = u64::from_le_bytes(value);
            }

            self.bits_consumed -= 8 * self.index as u8;
            self.index = 0;

            self.bit_container <<= self.bits_consumed;
            self.extra_bits += self.bits_consumed as usize;
            self.bits_consumed = 0;
        } else if self.bits_consumed < 64 {
            // Shift out already used bits and fill up with zeroes
            self.bit_container <<= self.bits_consumed;
            self.extra_bits += self.bits_consumed as usize;
            self.bits_consumed = 0;
        } else {
            // All useful bits have already been read and more than 64 bits have been consumed, all we now do is return zeroes
            self.extra_bits += self.bits_consumed as usize;
            self.bits_consumed = 0;
            self.bit_container = 0;
        }

        // Assert that at least `56 = 64 - 8` bits are available to read.
        debug_assert!(self.bits_consumed < 8);
    }

    /// Make sure at least `n` bits (at most 56) can be peeked and consumed without refilling.
    #[inline(always)]
    pub fn ensure_bits(&mut self, n: u8) {
        if self.bits_consumed + n > 64 {
            self.refill();
        }
    }

    /// Read `n` number of bits from the source. Will read at most 56 bits.
    /// If there are no more bits to be read from the source zero bits will be returned instead.
    #[inline(always)]
    pub fn get_bits(&mut self, n: u8) -> u64 {
        if self.bits_consumed + n > 64 {
            self.refill();
        }

        let value = self.peek_bits(n);
        self.consume(n);
        value
    }

    /// Get the next `n` bits from the source without consuming them.
    /// Caller is responsible for making sure that `n` many bits have been refilled.
    #[inline(always)]
    pub fn peek_bits(&mut self, n: u8) -> u64 {
        if n == 0 {
            return 0;
        }

        let mask = (1u64 << n) - 1u64;
        let shift_by = 64 - self.bits_consumed - n;
        (self.bit_container >> shift_by) & mask
    }

    /// Get the next `n1` `n2` and `n3` bits from the source without consuming them.
    /// Caller is responsible for making sure that `sum` many bits have been refilled.
    #[inline(always)]
    pub fn peek_bits_triple(&mut self, sum: u8, n1: u8, n2: u8, n3: u8) -> (u64, u64, u64) {
        // all_three contains bits like this: |XXXX..XXX111122223333|
        // Where XXX are already consumed bytes, 1/2/3 are bits of the respective value
        // Lower bits are to the right. The shift is only 64 (masked to 0) if nothing is consumed
        // and nothing is read, then the masks below are 0.
        let all_three = self.bit_container >> ((64 - self.bits_consumed - sum) & 63);

        let mask1 = (1u64 << n1) - 1u64;
        let shift_by1 = n3 + n2;
        let val1 = (all_three >> shift_by1) & mask1;

        let mask2 = (1u64 << n2) - 1u64;
        let shift_by2 = n3;
        let val2 = (all_three >> shift_by2) & mask2;

        let mask3 = (1u64 << n3) - 1u64;
        let val3 = all_three & mask3;

        (val1, val2, val3)
    }

    /// For loops that read the source themselves (like the fast loops of libzstd): if the
    /// container holds the 8 bytes of the source at some index, refills and returns that index
    /// and how many bits of the container are consumed (less than 8). The loop hands the
    /// position back with [`BitReaderReversed::set_window`].
    #[inline(always)]
    pub(crate) fn window(&mut self) -> Option<(usize, u8)> {
        self.refill();
        if self.extra_bits == 0 && self.bits_consumed < 8 && self.index + 8 <= self.source.len() {
            Some((self.index, self.bits_consumed))
        } else {
            None
        }
    }

    /// The source this reads from
    #[inline(always)]
    pub(crate) fn source(&self) -> &'s [u8] {
        self.source
    }

    /// Continues from the 8 bytes of the source at `index`, of which `consumed` bits are
    /// consumed. `index` must be at most where [`BitReaderReversed::window`] was, at least 0 and
    /// `consumed` at most 64.
    #[inline(always)]
    pub(crate) fn set_window(&mut self, index: usize, consumed: u8) {
        debug_assert!(index <= self.index && consumed <= 64);
        self.index = index;
        self.bits_consumed = consumed;
        self.bit_container = u64::from_le_bytes(self.source[index..index + 8].try_into().unwrap());
    }

    /// Consume `n` bits from the source.
    #[inline(always)]
    pub fn consume(&mut self, n: u8) {
        self.bits_consumed += n;
        debug_assert!(self.bits_consumed <= 64);
    }

    /// Same as calling get_bits three times but slightly more performant
    #[inline(always)]
    pub fn get_bits_triple(&mut self, n1: u8, n2: u8, n3: u8) -> (u64, u64, u64) {
        let sum = n1 + n2 + n3;
        if sum == 0 {
            return (0, 0, 0);
        }
        if sum <= 56 {
            self.refill();

            let triple = self.peek_bits_triple(sum, n1, n2, n3);
            self.consume(sum);
            return triple;
        }

        (self.get_bits(n1), self.get_bits(n2), self.get_bits(n3))
    }

    /// Like get_bits_triple but doesn't check whether enough bits are available in the internal buffer
    #[inline(always)]
    pub fn get_bits_triple_unchecked(&mut self, n1: u8, n2: u8, n3: u8) -> (u64, u64, u64) {
        let sum = n1 + n2 + n3;
        let triple = self.peek_bits_triple(sum, n1, n2, n3);
        self.consume(sum);
        triple
    }
}

#[cfg(test)]
mod test {

    #[test]
    fn it_works() {
        let data = [0b10101010, 0b01010101];
        let mut br = super::BitReaderReversed::new(&data);
        assert_eq!(br.get_bits(1), 0);
        assert_eq!(br.get_bits(1), 1);
        assert_eq!(br.get_bits(1), 0);
        assert_eq!(br.get_bits(4), 0b1010);
        assert_eq!(br.get_bits(4), 0b1101);
        assert_eq!(br.get_bits(4), 0b0101);
        // Last 0 from source, three zeroes filled in
        assert_eq!(br.get_bits(4), 0b0000);
        // All zeroes filled in
        assert_eq!(br.get_bits(4), 0b0000);
        assert_eq!(br.bits_remaining(), -7);
    }

    #[test]
    fn matches_bitwise_model() {
        use alloc::vec::Vec;

        // Reads from the end of the source to the front, most significant bit first,
        // with zeroes once the source is used up.
        fn model_bits(source: &[u8], pos: &mut usize, n: u8) -> u64 {
            let mut value = 0;
            for _ in 0..n {
                let total = source.len() * 8;
                let bit = if *pos < total {
                    let bit_idx = total - 1 - *pos;
                    (source[bit_idx / 8] >> (bit_idx % 8)) & 1
                } else {
                    0
                };
                value = (value << 1) | bit as u64;
                *pos += 1;
            }
            value
        }

        let source: Vec<u8> = (0..40u32).map(|x| (x * 151 + 7) as u8).collect();
        let patterns: [&[u8]; 4] = [&[1, 7, 3], &[11, 9, 8], &[56, 1, 13], &[0, 25, 2, 31]];
        for len in 0..source.len() {
            let source = &source[..len];
            for pattern in patterns {
                let mut br = super::BitReaderReversed::new(source);
                let mut pos = 0;
                for (step, &n) in pattern.iter().cycle().take(60).enumerate() {
                    let expected = model_bits(source, &mut pos, n);
                    assert_eq!(br.get_bits(n), expected, "len {len} step {step}");
                    assert_eq!(br.bits_remaining(), len as isize * 8 - pos as isize);
                }
                // get_bits_triple must agree too
                let mut br = super::BitReaderReversed::new(source);
                let mut pos = 0;
                for (step, &n) in pattern.iter().cycle().take(30).enumerate() {
                    let (n1, n2, n3) = (n % 20, n % 7, n % 13);
                    let expected = (
                        model_bits(source, &mut pos, n1),
                        model_bits(source, &mut pos, n2),
                        model_bits(source, &mut pos, n3),
                    );
                    assert_eq!(
                        br.get_bits_triple(n1, n2, n3),
                        expected,
                        "len {len} step {step}"
                    );
                    assert_eq!(br.bits_remaining(), len as isize * 8 - pos as isize);
                }
            }
        }
    }
}

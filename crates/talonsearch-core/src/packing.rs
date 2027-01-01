//! Blocks of 128 whole numbers with the same number of bits each, as the `bitpacking` crate writes them.
//!
//! That crate has a function for each width, which a web page would download as 250 KiB of code. So the
//! browser engine reads and writes the same bytes with one loop for all widths.

#[cfg(not(target_family = "wasm"))]
pub(crate) use bitpacking::{BitPacker, BitPacker4x};
#[cfg(target_family = "wasm")]
pub(crate) use small::{BitPacker, BitPacker4x};

#[cfg(any(test, target_family = "wasm"))]
#[cfg_attr(target_family = "wasm", allow(unreachable_pub, missing_debug_implementations))]
#[cfg_attr(not(target_family = "wasm"), allow(dead_code, unreachable_pub))]
mod small {
    const LEN: usize = 128;
    /// The numbers 0 to 3 are side by side in the first four words, 4 to 7 follow them, and so on.
    const LANES: usize = 4;
    type Row = [u32; LANES];

    /// Stands for the trait of `bitpacking`, so that the same `use` brings in the methods.
    pub trait BitPacker {
        const BLOCK_LEN: usize = LEN;
    }

    #[derive(Clone, Copy)]
    pub struct BitPacker4x;

    impl BitPacker for BitPacker4x {}

    /// Calls `take` with each four numbers, and returns how many bytes they had.
    #[expect(
        clippy::inline_always,
        reason = "a call for each four numbers takes longer than reading them"
    )]
    #[inline(always)]
    fn unpack(packed: &[u8], bits: u8, mut take: impl FnMut(Row)) -> usize {
        let bits = usize::from(bits);
        let bytes = LEN / 8 * bits;
        let (words, _) = packed[..bytes].as_chunks::<4>();
        let (rows, _) = words.as_chunks::<LANES>();
        let Some(last) = rows.len().checked_sub(1) else { return 0 };
        let mask = u32::MAX >> (32 - bits);
        for at in 0..LEN / LANES {
            let from = at * bits;
            let (this, next) = (&rows[from / 32], &rows[(from / 32 + 1).min(last)]);
            let shift = from as u32 % 32;
            // Without a branch for numbers that are in two words, which no processor can guess.
            let read = |lane: usize| {
                let (low, high) = (u32::from_le_bytes(this[lane]), u32::from_le_bytes(next[lane]));
                (low >> shift | high << 1 << (31 - shift)) & mask
            };
            take([read(0), read(1), read(2), read(3)]);
        }
        bytes
    }

    #[expect(clippy::unused_self, reason = "it is called as the one of the crate is")]
    impl BitPacker4x {
        pub(crate) fn new() -> Self {
            Self
        }

        pub(crate) fn num_bits(self, numbers: &[u32]) -> u8 {
            (32 - numbers.iter().fold(0, |all, n| all | n).leading_zeros()) as u8
        }

        pub(crate) fn compress(self, numbers: &[u32], packed: &mut [u8], bits: u8) -> usize {
            let bytes = LEN / 8 * usize::from(bits);
            let (numbers, _) = numbers[..LEN].as_chunks::<LANES>();
            let (words, _) = packed[..bytes].as_chunks_mut::<4>();
            for lane in 0..LANES {
                let (mut waiting, mut filled, mut at) = (0u64, 0, lane);
                for four in numbers {
                    waiting |= u64::from(four[lane]) << filled;
                    filled += u32::from(bits);
                    if filled >= 32 {
                        words[at] = (waiting as u32).to_le_bytes();
                        waiting >>= 32;
                        filled -= 32;
                        at += LANES;
                    }
                }
            }
            bytes
        }

        pub(crate) fn decompress(self, packed: &[u8], numbers: &mut [u32], bits: u8) -> usize {
            let numbers = &mut numbers[..LEN];
            if bits == 0 {
                numbers.fill(0);
                return 0;
            }
            let mut out = numbers.as_chunks_mut::<LANES>().0.iter_mut();
            unpack(packed, bits, |four| {
                if let Some(out) = out.next() {
                    *out = four;
                }
            })
        }

        /// The packed numbers are what each has more than the one before it, less 1.
        pub(crate) fn decompress_strictly_sorted(
            self,
            initial: Option<u32>,
            packed: &[u8],
            numbers: &mut [u32],
            bits: u8,
        ) -> usize {
            let mut last = initial.unwrap_or(u32::MAX);
            let mut next = |more: u32| {
                last = last.wrapping_add(more).wrapping_add(1);
                last
            };
            if bits == 0 {
                numbers[..LEN].fill_with(|| next(0));
                return 0;
            }
            let mut out = numbers[..LEN].as_chunks_mut::<LANES>().0.iter_mut();
            unpack(packed, bits, |[a, b, c, d]| {
                if let Some(out) = out.next() {
                    *out = [next(a), next(b), next(c), next(d)];
                }
            })
        }
    }

    #[test]
    fn reads_and_writes_what_the_crate_does_at_each_width() {
        use bitpacking::{BitPacker as _, BitPacker4x as Crates};
        let (own, crates) = (BitPacker4x::new(), Crates::new());
        let mut random = 0x9e37_79b9_7f4a_7c15_u64;
        for bits in 0..=32u8 {
            let mask = u32::MAX.checked_shr(32 - u32::from(bits)).unwrap_or(0);
            let numbers: [u32; LEN] = std::array::from_fn(|at| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                // The greatest number of the width is among them.
                if at == 77 {
                    mask
                } else {
                    random as u32 & mask
                }
            });
            assert_eq!(own.num_bits(&numbers), crates.num_bits(&numbers));
            let (mut packed, mut expected) = ([7; 4 * LEN], [7; 4 * LEN]);
            let bytes = own.compress(&numbers, &mut packed, bits);
            assert_eq!(bytes, crates.compress(&numbers, &mut expected, bits));
            assert_eq!(packed, expected, "{bits} bits");
            let mut read = [7; LEN];
            assert_eq!(own.decompress(&packed[..bytes], &mut read, bits), bytes);
            assert_eq!(read, numbers, "{bits} bits");
            for first in [None, Some(0), Some(1_000_000)] {
                let (mut read, mut expected) = ([7; LEN], [7; LEN]);
                own.decompress_strictly_sorted(first, &packed, &mut read, bits);
                crates.decompress_strictly_sorted(first, &packed, &mut expected, bits);
                assert_eq!(read, expected, "{bits} bits after {first:?}");
            }
        }
    }
}

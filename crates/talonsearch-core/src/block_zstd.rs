//! The zstd that packs stored blocks and backups: Bun's where the build was given its library
//! (build.rs), else C.
//! Each reads what the other wrote.

#[cfg(all(not(target_family = "wasm"), any(test, not(bun_zstd))))]
mod c;

#[cfg(all(not(target_family = "wasm"), bun_zstd))]
mod bun;

// The targets that `.cargo/config.toml` names, with pointers of 64 bits.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[expect(unsafe_code, reason = "malloc, calloc and free for the C zstd")]
mod memory;

#[cfg(not(target_family = "wasm"))]
pub(crate) mod frames;

#[cfg(all(not(target_family = "wasm"), bun_zstd))]
pub(crate) use bun::{fill_with as fill, make_room, unpack, Buffer, PackDict, Packer, UnpackDict};
#[cfg(all(not(target_family = "wasm"), not(bun_zstd)))]
pub(crate) use c::{fill, make_room, unpack, Buffer, PackDict, Packer, UnpackDict};

#[cfg(target_family = "wasm")]
mod wasm_stub {
    use std::marker::PhantomData;

    pub(crate) struct PackDict;
    impl PackDict {
        pub(crate) fn new(_bytes: &[u8]) -> Self {
            unreachable!("zstd is unavailable in wasm")
        }
    }

    pub(crate) struct Packer<'a>(PhantomData<&'a PackDict>);
    impl<'a> Packer<'a> {
        pub(crate) fn new(_dict: Option<&'a PackDict>) -> Self {
            unreachable!("zstd is unavailable in wasm")
        }
        pub(crate) fn pack(&mut self, _raw: &[u8], _out: &mut Vec<u8>) -> bool {
            unreachable!("zstd is unavailable in wasm")
        }
    }

    pub(crate) struct UnpackDict;
    impl UnpackDict {
        pub(crate) fn new(_bytes: &[u8]) -> Self {
            unreachable!("zstd is unavailable in wasm")
        }
    }

    pub(crate) type Buffer = Vec<u8>;
    pub(crate) fn fill(_out: &mut Buffer, _raw: &[u8]) -> bool {
        unreachable!("zstd is unavailable in wasm")
    }
    pub(crate) fn make_room(_out: &mut Buffer, _room: usize) -> bool {
        unreachable!("zstd is unavailable in wasm")
    }
    pub(crate) fn unpack(_packed: &[u8], _dict: Option<&UnpackDict>, _out: &mut Buffer) -> bool {
        unreachable!("zstd is unavailable in wasm")
    }
}
#[cfg(target_family = "wasm")]
pub(crate) use wasm_stub::{fill, make_room, unpack, Buffer, PackDict, Packer, UnpackDict};

/// A `Buffer` with more room is freed after its use, so that no thread keeps the room of a rare large block.
pub(crate) const KEPT_ROOM: usize = 4 << 20;

const LEVEL: i32 = 9;
/// Blocks are about 6 KiB. Larger tables would take 100 times the memory in each thread.
const TABLE_LOG: u32 = 14;

/// With `TALONSEARCH_BUN_ZSTD` set, these compare the two. Otherwise they test C alone.
#[cfg(test)]
mod tests {
    use std::io::{self, Read as _};
    use zstd::zstd_safe::compress_bound;

    /// Many blocks with one dictionary, each into this much room.
    type Unpack = fn(Option<&[u8]>, &[Vec<u8>], usize) -> Vec<Option<Vec<u8>>>;

    struct Codec {
        name: &'static str,
        pack: fn(Option<&[u8]>, &[u8]) -> Vec<u8>,
        unpack: Unpack,
        pack_frame: fn(&[u8]) -> Vec<u8>,
    }

    macro_rules! codec {
        ($name:ident) => {
            Codec {
                name: stringify!($name),
                pack: |dict, raw| {
                    let dict = dict.map(super::$name::PackDict::new);
                    let mut packer = super::$name::Packer::new(dict.as_ref());
                    let mut out = Vec::with_capacity(compress_bound(raw.len()));
                    assert!(packer.pack(b"an earlier block", &mut out));
                    assert!(packer.pack(raw, &mut out));
                    out
                },
                unpack: |dict, blocks, room| {
                    let dict = dict.map(super::$name::UnpackDict::new);
                    let unpack = |block: &Vec<u8>| {
                        let mut out = super::$name::Buffer::with_capacity(room);
                        let is_whole = super::$name::unpack(block, dict.as_ref(), &mut out);
                        assert_eq!(out.capacity(), room);
                        is_whole.then(|| out.to_vec())
                    };
                    blocks.iter().map(unpack).collect()
                },
                pack_frame: |raw| {
                    let mut out = Vec::with_capacity(compress_bound(raw.len()));
                    assert!(super::$name::Packer::for_frames().pack(raw, &mut out));
                    out
                },
            }
        };
    }

    const CODECS: &[Codec] = &[
        codec!(c),
        #[cfg(bun_zstd)]
        codec!(bun),
    ];

    /// Numbers that look random and are the same in every run.
    fn numbers() -> impl FnMut(usize) -> usize {
        let mut state = 7u64;
        move |below| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (state >> 33) as usize % below
        }
    }

    fn text(words: usize, next: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
        let word = |_| format!("{}{} ", ["over", "sub", "un", "re"][next(4)], next(900));
        (0..words).map(word).collect::<String>().into_bytes()
    }

    fn dictionaries(next: &mut impl FnMut(usize) -> usize) -> [Option<Vec<u8>>; 3] {
        let samples: Vec<_> = (0..96).map(|_| text(700, next)).collect();
        let trained = zstd::dict::from_samples(&samples, 32 * 1024).unwrap();
        [None, Some(trained), Some(b"only content, not in the dictionary format".to_vec())]
    }

    #[test]
    fn each_reads_what_the_other_wrote() {
        let next = &mut numbers();
        let noise: Vec<u8> = (0..5000).map(|_| next(256) as u8).collect();
        let raws =
            [vec![], b"a".to_vec(), text(700, next), text(90_000, next), noise, vec![0; 9000]];
        for dict in dictionaries(next) {
            for writer in CODECS {
                let blocks = raws.each_ref().map(|raw| (writer.pack)(dict.as_deref(), raw));
                for reader in CODECS {
                    let names = (writer.name, reader.name);
                    let got = (reader.unpack)(dict.as_deref(), &blocks, 1 << 20);
                    assert!(got.iter().flatten().eq(&raws), "{names:?}");
                    let too_small =
                        (reader.unpack)(dict.as_deref(), &blocks[2..3], raws[2].len() - 1);
                    assert_eq!(too_small, [None], "{names:?}");
                }
            }
        }
    }

    fn unpack_frames(packed: &[u8]) -> io::Result<Vec<u8>> {
        let mut raw = Vec::new();
        super::frames::unpack_frames(packed)?.read_to_end(&mut raw).map(|_| raw)
    }

    #[test]
    fn a_file_is_packed_in_frames_that_any_zstd_reads() {
        const FRAME: usize = 4 << 20;
        let raw = text(2 * FRAME / 6, &mut numbers());
        let mut packer = super::frames::FramePacker::new(2);
        for len in [0, 1, FRAME - 1, FRAME, FRAME + 1, 2 * FRAME, raw.len()] {
            let (mut packed, mut read) = (Vec::new(), Vec::new());
            let raw = &raw[..len];
            packer.pack(&mut &*raw, &mut packed, &mut |part| read.extend_from_slice(part)).unwrap();
            assert!(read == raw && packed.len() <= len / 2 + 20, "{len}");
            let (mut rest, mut frames) = (&packed[..], 0);
            while !rest.is_empty() {
                rest = &rest[zstd::zstd_safe::find_frame_compressed_size(rest).unwrap()..];
                frames += 1;
            }
            assert_eq!(frames, len.div_ceil(FRAME));
            assert!(len == 0 || unpack_frames(&packed).unwrap() == raw, "{len}");
        }
        for codec in CODECS {
            let mut packed = (codec.pack_frame)(&raw[..FRAME]);
            packed.extend((CODECS[0].pack_frame)(&raw[FRAME..]));
            assert!(unpack_frames(&packed).unwrap() == raw, "{}", codec.name);
        }
    }

    #[test]
    fn damaged_blocks_are_refused_or_stay_within_the_room() {
        let next = &mut numbers();
        let raw = text(700, next);
        for dict in dictionaries(next) {
            for writer in CODECS {
                let block = (writer.pack)(dict.as_deref(), &raw);
                let cut: Vec<_> = (0..block.len()).map(|len| block[..len].to_vec()).collect();
                let mut changed = vec![block; 20_000];
                for block in &mut changed {
                    for _ in 0..=next(3) {
                        // Half of them in the headers, where the lengths are.
                        let within = if next(2) == 0 { 40 } else { block.len() };
                        block[next(within)] = next(256) as u8;
                    }
                }
                for reader in CODECS {
                    // Nothing at all is no frame, and so no error.
                    let got = (reader.unpack)(dict.as_deref(), &cut[1..], raw.len());
                    assert!(got.iter().all(Option::is_none), "{} {}", writer.name, reader.name);
                    for room in [raw.len(), raw.len() * 4] {
                        (reader.unpack)(dict.as_deref(), &changed, room);
                    }
                }
            }
        }
    }
}

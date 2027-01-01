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
mod wasm {
    use parking_lot::Mutex;
    use ruzstd::decoding::{BlockDecodingStrategy, Dictionary, FrameDecoder};
    use std::cell::RefCell;
    use std::io::{self, ErrorKind, Read as _};
    use std::marker::PhantomData;

    /// Cap single-frame window size in WASM to prevent malformed frames from exhausting linear memory.
    const MAX_WASM_WINDOW: u64 = 16 * 1024 * 1024;

    pub(crate) struct PackDict;
    impl PackDict {
        pub(crate) fn new(_bytes: &[u8]) -> Self {
            unreachable!("zstd compression is unavailable in wasm")
        }
    }

    pub(crate) struct Packer<'a>(PhantomData<&'a PackDict>);
    impl<'a> Packer<'a> {
        pub(crate) fn new(_dict: Option<&'a PackDict>) -> Self {
            unreachable!("zstd compression is unavailable in wasm")
        }
        pub(crate) fn pack(&mut self, _raw: &[u8], _out: &mut Vec<u8>) -> bool {
            unreachable!("zstd compression is unavailable in wasm")
        }
    }

    /// Pre-parsed zstd dictionary for `docstore.bin` blocks, reusing one `FrameDecoder` across calls.
    pub(crate) struct UnpackDict {
        decoder: Mutex<Option<FrameDecoder>>,
    }

    impl UnpackDict {
        pub(crate) fn new(bytes: &[u8]) -> Self {
            let bytes = Some(bytes).filter(|_| crate::HAS_SEGMENTS);
            let decoder = bytes.and_then(|b| Dictionary::decode_dict(b).ok()).and_then(|dict| {
                let mut dec = FrameDecoder::new();
                dec.set_max_window_size(MAX_WASM_WINDOW);
                dec.add_dict(dict).ok()?;
                Some(dec)
            });
            Self { decoder: Mutex::new(decoder) }
        }
    }

    thread_local! {
        static DECODER: RefCell<FrameDecoder> = RefCell::new({
            let mut dec = FrameDecoder::new();
            dec.set_max_window_size(MAX_WASM_WINDOW);
            dec
        });
    }

    pub(crate) type Buffer = Vec<u8>;

    fn drain_decoder(dec: &mut FrameDecoder, out: &mut Vec<u8>, limit: usize) -> io::Result<()> {
        let mut chunk = [0u8; 8 * 1024];
        loop {
            let n = dec
                .read(&mut chunk)
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            if n == 0 {
                return Ok(());
            }
            if out.len().saturating_add(n) > limit {
                out.clear();
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "packed block exceeds maximum decompressed size",
                ));
            }
            out.try_reserve(n).map_err(|_| {
                io::Error::new(ErrorKind::OutOfMemory, "packed block exceeds available memory")
            })?;
            out.extend_from_slice(&chunk[..n]);
        }
    }

    fn decode_bounded(
        dec: &mut FrameDecoder,
        mut src: &[u8],
        out: &mut Vec<u8>,
        limit: usize,
    ) -> io::Result<()> {
        out.clear();
        if !crate::HAS_SEGMENTS {
            return Err(ErrorKind::Unsupported.into());
        }
        dec.reset(&mut src).map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        if dec.content_size() > limit as u64 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "packed block exceeds maximum decompressed size",
            ));
        }
        while !dec.is_finished() {
            dec.decode_blocks(&mut src, BlockDecodingStrategy::UptoBytes(32 * 1024))
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            drain_decoder(dec, out, limit)?;
        }
        while dec.can_collect() > 0 {
            drain_decoder(dec, out, limit)?;
        }
        if !src.is_empty() {
            out.clear();
            return Err(io::Error::new(ErrorKind::InvalidData, "trailing bytes after zstd frame"));
        }
        Ok(())
    }

    pub(crate) fn unpack(packed: &[u8], dict: Option<&UnpackDict>, out: &mut Buffer) -> bool {
        let limit =
            packed.len().saturating_mul(crate::codec::MOST_PER_PACKED_BYTE).min(u32::MAX as usize);
        if let Some(dict) = dict {
            let mut guard = dict.decoder.lock();
            let Some(dec) = guard.as_mut() else {
                return false;
            };
            decode_bounded(dec, packed, out, limit).is_ok()
        } else {
            DECODER.with(|cell| {
                let mut dec = cell.borrow_mut();
                decode_bounded(&mut dec, packed, out, limit).is_ok()
            })
        }
    }

    pub(crate) fn frame_content_size(mut packed: &[u8]) -> Option<u64> {
        if !crate::HAS_SEGMENTS {
            return None;
        }
        let desc = *packed.get(4)?;
        let has_size = (desc >> 6) != 0 || (desc & 0x20) != 0;
        if !has_size {
            return None;
        }
        DECODER.with(|cell| {
            let mut dec = cell.borrow_mut();
            dec.reset(&mut packed).ok()?;
            Some(dec.content_size())
        })
    }

    pub(crate) fn read_part_prefix(mut packed: &[u8], max_bytes: usize) -> io::Result<Vec<u8>> {
        if !crate::HAS_SEGMENTS {
            return Err(ErrorKind::Unsupported.into());
        }
        DECODER.with(|cell| {
            let mut dec = cell.borrow_mut();
            dec.reset(&mut packed)
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            let mut out = Vec::with_capacity(max_bytes);
            let mut buf = [0u8; 64];
            while out.len() < max_bytes {
                if dec.can_collect() == 0 {
                    if dec.is_finished() {
                        break;
                    }
                    let need = (max_bytes - out.len()).max(1);
                    dec.decode_blocks(&mut packed, BlockDecodingStrategy::UptoBytes(need))
                        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
                }
                let take = (max_bytes - out.len()).min(buf.len());
                let n = dec
                    .read(&mut buf[..take])
                    .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Ok(out)
        })
    }

    pub(crate) fn unpack_part_bounded(packed: &[u8], limit: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        DECODER.with(|cell| {
            let mut dec = cell.borrow_mut();
            decode_bounded(&mut dec, packed, &mut out, limit)
        })?;
        Ok(out)
    }
}
#[cfg(target_family = "wasm")]
pub(crate) use wasm::{
    frame_content_size, read_part_prefix, unpack, unpack_part_bounded, Buffer, PackDict, Packer,
    UnpackDict,
};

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

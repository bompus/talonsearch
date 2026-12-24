//! The zstd that packs stored blocks: Bun's where the build was given its library (build.rs), else C.
//! Each reads what the other wrote.

#[cfg(any(test, not(bun_zstd)))]
mod c;

#[cfg(bun_zstd)]
mod bun;

#[cfg(bun_zstd)]
pub(crate) use bun::{unpack, Buffer, PackDict, Packer, UnpackDict};
#[cfg(not(bun_zstd))]
pub(crate) use c::{unpack, Buffer, PackDict, Packer, UnpackDict};

/// A `Buffer` with more room is freed after its use, so that no thread keeps 16 MiB for a rare block.
/// With C, that is never.
pub(crate) const KEPT_ROOM: usize = if cfg!(bun_zstd) { 4 << 20 } else { isize::MAX as usize };

const LEVEL: i32 = 9;
/// Blocks are about 6 KiB. Larger tables would take 100 times the memory in each thread.
const TABLE_LOG: u32 = 14;

/// With `TALONSEARCH_BUN_ZSTD` set, these compare the two. Otherwise they test C alone.
#[cfg(test)]
mod tests {
    use zstd::zstd_safe::compress_bound;

    /// Many blocks with one dictionary, each into this much room.
    type Unpack = fn(Option<&[u8]>, &[Vec<u8>], usize) -> Vec<Option<Vec<u8>>>;

    struct Codec {
        name: &'static str,
        pack: fn(Option<&[u8]>, &[u8]) -> Vec<u8>,
        unpack: Unpack,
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

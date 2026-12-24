//! Files packed as zstd frames, one after another. That is standard zstd, so `zstd -d` reads them.

use super::Packer;
use std::io::{self, Read, Write};
use zstd::zstd_safe::compress_bound;

const FRAME_LOG: u32 = 22;
/// How much of a file is in each frame but the last. No frame needs another.
const FRAME: usize = 1 << FRAME_LOG;

/// Packs one frame in each of its threads, and holds no more of a file than those.
#[expect(missing_debug_implementations, reason = "holds only buffers and handles")]
pub struct FramePacker(Vec<Slot>);

struct Slot {
    raw: Vec<u8>,
    packed: Vec<u8>,
    packer: Packer<'static>,
}

impl FramePacker {
    pub fn new(threads: usize) -> Self {
        let slot = |_| Slot { raw: vec![], packed: vec![], packer: Packer::for_frames() };
        Self((0..threads).map(slot).collect())
    }

    /// Writes `from` to `to` as frames. `read` gets what is read, on this thread, while the others
    /// pack it.
    pub fn pack(
        &mut self,
        from: &mut dyn Read,
        to: &mut dyn Write,
        read: &mut dyn FnMut(&[u8]),
    ) -> io::Result<()> {
        loop {
            let mut used = 0;
            for slot in &mut self.0 {
                slot.raw.clear();
                slot.raw.reserve_exact(FRAME);
                if from.take(FRAME as u64).read_to_end(&mut slot.raw)? == 0 {
                    break;
                }
                used += 1;
            }
            std::thread::scope(|threads| {
                for Slot { raw, packed, packer } in &mut self.0[..used] {
                    let raw = raw.as_slice();
                    threads.spawn(move || {
                        packed.clear();
                        packed.reserve_exact(compress_bound(raw.len()));
                        if !packer.pack(raw, packed) {
                            *packed = zstd::encode_all(raw, 3).expect("out of memory");
                        }
                    });
                    read(raw);
                }
            });
            self.0[..used].iter().try_for_each(|slot| to.write_all(&slot.packed))?;
            if used < self.0.len() {
                return Ok(());
            }
        }
    }
}

/// Reads what is in frames, whichever zstd wrote them. Fails where they are damaged or cut off, and
/// needs little memory then too.
pub fn unpack_frames<'a>(from: impl Read + 'a) -> io::Result<impl Read + 'a> {
    let mut frames = zstd::Decoder::new(from)?;
    frames.window_log_max(FRAME_LOG)?;
    Ok(frames)
}

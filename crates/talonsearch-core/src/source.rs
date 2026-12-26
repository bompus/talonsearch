//! Files that a caller loads, as they are or packed with zstd.

use memmap2::Mmap;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read};
use std::path::Path;

/// What is read at once beyond the size that is wanted.
const PIECE: usize = 1024 * 1024;
/// A line of a packed file has to fit into memory. This many times the size of a wave is too long.
const LONGEST: usize = 4;

/// Whether a file begins as zstd's do. No text begins so.
fn is_packed(start: &[u8]) -> bool {
    match *start {
        [0x28, 0xb5, 0x2f, 0xfd] => true,
        // A part that readers pass over. Some programs begin with one.
        [first, 0x2a, 0x4d, 0x18] => first & 0xf0 == 0x50,
        _ => false,
    }
}

/// The content of `input`, unpacked on the way if it is packed with zstd. A packed file that ends too
/// early or is damaged is an error.
pub fn unpacked<'a>(mut input: impl Read + Send + 'a) -> io::Result<Box<dyn Read + Send + 'a>> {
    let mut start = Vec::with_capacity(4);
    input.by_ref().take(4).read_to_end(&mut start)?;
    let packed = is_packed(&start);
    let whole = Cursor::new(start).chain(input);
    if packed {
        return Ok(Box::new(zstd::Decoder::new(whole)?));
    }
    Ok(Box::new(whole))
}

/// The lines of a file, a wave at a time. A wave has a little more than the wanted size.
pub(crate) struct Waves {
    lines: Lines,
    target: usize,
    /// The current wave.
    start: usize,
    end: usize,
}

enum Lines {
    Mapped(Mmap),
    /// Holds the current wave, and the little that was read after it.
    Packed {
        input: Box<dyn Read + Send>,
        read: Vec<u8>,
        has_ended: bool,
    },
}

/// Where the first line that begins after `from` begins.
fn line_after(data: &[u8], from: usize) -> Option<usize> {
    let rest = data.get(from..)?;
    rest.iter().position(|&b| b == b'\n').map(|at| from + at + 1)
}

impl Waves {
    /// Opens a file at its first wave.
    pub(crate) fn open(path: &Path, target: usize) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let mut start = Vec::with_capacity(4);
        file.by_ref().take(4).read_to_end(&mut start)?;
        let lines = if start.is_empty() || is_packed(&start) {
            let input = unpacked(BufReader::with_capacity(PIECE, File::open(path)?))?;
            Lines::Packed { input, read: Vec::new(), has_ended: false }
        } else {
            #[expect(unsafe_code, reason = "read-only mmap of an input file that nobody writes")]
            Lines::Mapped(unsafe { Mmap::map(&file)? })
        };
        let mut waves = Self { lines, target, start: 0, end: 0 };
        waves.advance()?;
        Ok(waves)
    }

    /// The lines of the current wave. None when the file has none, or after the last.
    pub(crate) fn current(&self) -> &[u8] {
        match &self.lines {
            Lines::Mapped(map) => &map[self.start..self.end],
            Lines::Packed { read, .. } => &read[self.start..self.end],
        }
    }

    /// Whether no more follow.
    pub(crate) fn is_last(&self) -> bool {
        match &self.lines {
            Lines::Mapped(map) => self.end == map.len(),
            Lines::Packed { read, has_ended, .. } => *has_ended && self.end == read.len(),
        }
    }

    /// Whether `advance` has something to unpack.
    pub(crate) fn advance_takes_time(&self) -> bool {
        matches!(self.lines, Lines::Packed { .. }) && !self.is_last()
    }

    /// Goes to the next wave, and gives back the memory of this one.
    pub(crate) fn advance(&mut self) -> io::Result<()> {
        let is_last = self.is_last();
        match &mut self.lines {
            Lines::Mapped(map) => {
                release(map, self.start, self.end);
                self.start = self.end;
                self.end = line_after(map, self.start + self.target).unwrap_or(map.len());
            }
            Lines::Packed { read, .. } if is_last => {
                *read = Vec::new();
                self.end = 0;
            }
            Lines::Packed { input, read, has_ended } => {
                read.drain(..self.end);
                let (mut end, mut searched) = (None, self.target);
                loop {
                    if end.is_none() {
                        end = line_after(read, searched);
                        searched = searched.max(read.len());
                    }
                    // Up to the start of the next wave, to know whether there is one.
                    if *has_ended || end.is_some_and(|end| end < read.len()) {
                        break;
                    }
                    if read.len() / LONGEST > self.target.max(PIECE) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "a line of the packed file is too long",
                        ));
                    }
                    let wanted = self.target.saturating_sub(read.len()) + PIECE;
                    read.reserve_exact(wanted);
                    *has_ended = input.take(wanted as u64).read_to_end(read)? < wanted;
                }
                self.end = end.unwrap_or(read.len());
            }
        }
        Ok(())
    }
}

/// Lets the system take back the pages of a file that were read. Without this they count as this
/// process's memory until the build ends.
#[cfg(target_os = "linux")]
#[expect(unsafe_code, reason = "a read-only file mapping reads the same bytes again if touched")]
fn release(map: &Mmap, start: usize, end: usize) {
    // SAFETY: the mapping is never written, so there are no changes to lose.
    let _ = unsafe {
        map.unchecked_advise_range(memmap2::UncheckedAdvice::DontNeed, start, end - start)
    };
}

#[cfg(not(target_os = "linux"))]
fn release(_: &Mmap, _: usize, _: usize) {}

#[cfg(test)]
mod tests {
    use super::{unpacked, Waves};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};

    fn file(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("talon_source_{name}_{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn waves(path: &Path, target: usize) -> std::io::Result<Vec<Vec<u8>>> {
        let mut waves = Waves::open(path, target)?;
        let mut all = Vec::new();
        loop {
            all.push(waves.current().to_vec());
            let is_last = waves.is_last();
            waves.advance()?;
            if is_last {
                assert!(waves.current().is_empty() && waves.is_last());
                return Ok(all);
            }
        }
    }

    #[test]
    fn a_packed_file_has_the_waves_of_a_plain_one() {
        let texts =
            ["", "a", "a\n", "\n", "\n\n\n", "ab\ncd", "ab\ncd\n", "abcdefghijkl\nm\n\nno\n"];
        let long: Vec<_> = (0..60_000).map(|n| format!("{n} {}\n", "x".repeat(n % 97))).collect();
        let long = long.concat();
        for text in texts.into_iter().chain([long.as_str()]) {
            let targets = if text.len() < 100 { 0..16 } else { 1_000_000..1_000_003 };
            // Also in two frames, as `cat a.zst b.zst` makes.
            let (a, b) = text.as_bytes().split_at(text.len() / 2);
            let two = [a, b].map(|part| zstd::encode_all(part, 1).unwrap()).concat();
            let plain = file("plain", text.as_bytes());
            let packed = file("packed", &two);
            for target in targets {
                let wanted = waves(&plain, target).unwrap();
                assert_eq!(wanted.concat(), text.as_bytes());
                assert_eq!(waves(&packed, target).unwrap(), wanted, "{target}");
            }
            for path in [plain, packed] {
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    #[test]
    fn a_packed_file_that_is_cut_or_damaged_is_an_error() {
        let mut packer = zstd::Encoder::new(Vec::new(), 3).unwrap();
        packer.include_checksum(true).unwrap();
        let text = (0..3000).map(|n| format!("{}\n", n * 7919 % 1013)).collect::<Vec<_>>().concat();
        packer.write_all(text.as_bytes()).unwrap();
        let right = packer.finish().unwrap();
        let read = |bytes: &[u8]| {
            let mut text = String::new();
            unpacked(bytes)?.read_to_string(&mut text).map(|_| text)
        };
        assert_eq!(read(&right).unwrap(), text);
        for len in 4..right.len() {
            assert!(read(&right[..len]).is_err(), "{len}");
        }
        for at in 4..right.len() {
            let mut wrong = right.clone();
            wrong[at] ^= 1;
            assert!(read(&wrong).map_or(true, |read| read == text), "{at}");
        }
    }
}

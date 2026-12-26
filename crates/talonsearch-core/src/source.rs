//! Files that a caller loads, as they are or packed with zstd.

use memmap2::{Mmap, MmapMut};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek};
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

/// As `unpacked`, for a file. One whose name says that it is packed has to be, or a file that lost all
/// of its content on the way would count as one without documents.
pub fn open_unpacked(path: &Path) -> io::Result<Box<dyn Read + Send>> {
    let mut file = File::open(path)?;
    starts_packed(path, &mut file)?;
    file.rewind()?;
    unpacked(file)
}

/// Whether the file is packed, by its first bytes, which it reads.
fn starts_packed(path: &Path, file: &mut File) -> io::Result<bool> {
    let mut start = Vec::with_capacity(4);
    file.take(4).read_to_end(&mut start)?;
    let packed = is_packed(&start);
    if !packed && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("zst")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not packed with zstd, or its start is missing", path.display()),
        ));
    }
    Ok(packed)
}

/// What is found in lines that begin at a place in their wave. The lines are whole.
type Look<T> = fn(lines: &[u8], at: usize) -> T;

/// The lines of a file, a wave at a time. A wave has a little more than the wanted size.
pub(crate) struct Waves<T> {
    lines: Lines,
    target: usize,
    /// The current wave.
    start: usize,
    end: usize,
    look: Look<T>,
}

enum Lines {
    Mapped(Mmap),
    /// Holds the current wave, and the little that was read after it.
    Packed {
        input: Box<dyn Read + Send>,
        room: Room,
        has_ended: bool,
    },
}

/// Memory for the text of a wave, in large pages where the system has them. It hands those out much
/// faster than small ones, and only when they are written to.
#[derive(Default)]
struct Room {
    map: Option<MmapMut>,
    len: usize,
}

impl Room {
    fn read(&self) -> &[u8] {
        self.map.as_ref().map_or(&[], |map| &map[..self.len])
    }

    /// The memory, with room for `size` bytes, of which the first `len` are read.
    fn of_size(&mut self, size: usize) -> io::Result<&mut [u8]> {
        if self.map.as_ref().is_none_or(|map| map.len() < size) {
            let mut map = MmapMut::map_anon(size.max(self.len * 2))?;
            #[cfg(target_os = "linux")]
            let _ = map.advise(memmap2::Advice::HugePage);
            map[..self.len].copy_from_slice(self.read());
            self.map = Some(map);
        }
        Ok(self.map.as_deref_mut().unwrap_or_default())
    }

    /// Drops the first bytes and moves the rest to the start.
    fn drain(&mut self, count: usize) {
        if let Some(map) = &mut self.map {
            map.copy_within(count..self.len, 0);
        }
        self.len -= count;
    }
}

/// Fills `to`, or less of it when the input ends. Returns how much.
fn fill(input: &mut impl Read, to: &mut [u8]) -> io::Result<usize> {
    let mut count = 0;
    while count < to.len() {
        match input.read(&mut to[count..]) {
            Ok(0) => break,
            Ok(n) => count += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(count)
}

/// Where the first line that begins after `from` begins.
fn line_after(data: &[u8], from: usize) -> Option<usize> {
    let rest = data.get(from..)?;
    rest.iter().position(|&b| b == b'\n').map(|at| from + at + 1)
}

impl<T: Send> Waves<T> {
    /// Opens a file, before its first wave.
    pub(crate) fn open(path: &Path, target: usize, look: Look<T>) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let is_packed = starts_packed(path, &mut file)?;
        let is_empty = file.metadata()?.len() == 0;
        let lines = if is_packed || is_empty {
            let input = unpacked(BufReader::with_capacity(PIECE, File::open(path)?))?;
            Lines::Packed { input, room: Room::default(), has_ended: is_empty }
        } else {
            #[expect(unsafe_code, reason = "read-only mmap of an input file that nobody writes")]
            Lines::Mapped(unsafe { Mmap::map(&file)? })
        };
        Ok(Self { lines, target, start: 0, end: 0, look })
    }

    /// How large a wave can be, for all that is known without unpacking the file.
    pub(crate) fn size_at_most(&self) -> usize {
        match &self.lines {
            Lines::Mapped(map) => map.len(),
            Lines::Packed { has_ended, .. } => {
                if *has_ended {
                    0
                } else {
                    usize::MAX
                }
            }
        }
    }

    /// The lines of the current wave. None when the file has none.
    pub(crate) fn current(&self) -> &[u8] {
        match &self.lines {
            Lines::Mapped(map) => &map[self.start..self.end],
            Lines::Packed { room, .. } => &room.read()[self.start..self.end],
        }
    }

    /// Whether no more follow.
    pub(crate) fn is_last(&self) -> bool {
        match &self.lines {
            Lines::Mapped(map) => self.end == map.len(),
            Lines::Packed { room, has_ended, .. } => *has_ended && self.end == room.len,
        }
    }

    /// Whether the file is packed, so that the next wave can be unpacked before it is needed.
    pub(crate) const fn is_packed(&self) -> bool {
        matches!(self.lines, Lines::Packed { .. })
    }

    /// Gives back the memory of the current wave, or keeps it for the next one.
    pub(crate) fn release(&mut self) {
        let is_last = self.is_last();
        match &mut self.lines {
            Lines::Mapped(map) => release(map, self.start, self.end),
            Lines::Packed { room, .. } if is_last => {
                *room = Room::default();
                self.end = 0;
            }
            Lines::Packed { .. } => {}
        }
    }

    /// Goes to the next wave, and gives what `look` finds in it, in the order of the lines. The lines
    /// of a packed file are looked at while more of them are unpacked.
    pub(crate) fn advance(&mut self, pool: &rayon::ThreadPool) -> io::Result<Vec<T>> {
        let look = self.look;
        match &mut self.lines {
            Lines::Mapped(map) => {
                self.start = self.end;
                self.end = line_after(map, self.start + self.target).unwrap_or(map.len());
                let wave = &map[self.start..self.end];
                let ranges = split_into_ranges(wave, pool.current_num_threads());
                Ok(pool.install(|| {
                    ranges.par_iter().map(|&(from, to)| look(&wave[from..to], from)).collect()
                }))
            }
            Lines::Packed { input, room, has_ended } => {
                room.drain(self.end);
                let (found, mut seen) = (Mutex::new(Vec::new()), 0);
                let add = |lines: &[u8], at: usize| {
                    let new = look(lines, at);
                    found.lock().push((at, new));
                };
                // All lines that end before `target` are of this wave.
                let (mut len, target) = (room.len, self.target);
                let mut rest = &mut room.of_size(target + PIECE)?[..target.max(len)];
                pool.in_place_scope(|scope| {
                    let add = &add;
                    while !*has_ended && len < target {
                        let to = &mut rest[len - seen..];
                        let wanted = to.len().min(PIECE);
                        let count = fill(input, &mut to[..wanted])?;
                        (len, *has_ended) = (len + count, count < wanted);
                        let read = &rest[..len - seen];
                        if let Some(end) = read.iter().rposition(|&b| b == b'\n') {
                            let (lines, later) = rest.split_at_mut(end + 1);
                            let at = seen;
                            scope.spawn(move |_| add(lines, at));
                            (seen, rest) = (at + end + 1, later);
                        }
                    }
                    io::Result::Ok(())
                })?;
                room.len = len;
                let (mut end, mut searched) = (None, target);
                loop {
                    if end.is_none() {
                        end = line_after(room.read(), searched);
                        searched = searched.max(room.len);
                    }
                    // Up to the start of the next wave, to know whether there is one.
                    if *has_ended || end.is_some_and(|end| end < room.len) {
                        break;
                    }
                    if room.len / LONGEST > target.max(PIECE) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "a line of the packed file is too long",
                        ));
                    }
                    let len = room.len;
                    let count = fill(input, &mut room.of_size(len + PIECE)?[len..len + PIECE])?;
                    (room.len, *has_ended) = (len + count, count < PIECE);
                }
                self.end = end.unwrap_or(room.len);
                if seen < self.end {
                    add(&room.read()[seen..self.end], seen);
                }
                let mut found = found.into_inner();
                found.sort_unstable_by_key(|(at, _)| *at);
                Ok(found.into_iter().map(|(_, new)| new).collect())
            }
        }
    }
}

/// Cuts `data` at line ends into up to `count` ranges of about the same size.
fn split_into_ranges(data: &[u8], count: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::with_capacity(count);
    let mut start = 0;
    for i in 1..=count {
        let near = data.len() * i / count;
        if near > start {
            let end = line_after(data, near).unwrap_or(data.len());
            ranges.push((start, end));
            start = end;
        }
    }
    ranges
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
    use super::{open_unpacked, unpacked, Waves};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};

    fn file(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("talon_source_{name}_{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// All waves, after a check that `look` saw each line once, whole and in order.
    fn waves(path: &Path, target: usize) -> std::io::Result<Vec<Vec<u8>>> {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap();
        let mut waves = Waves::open(path, target, |lines, at| (at, lines.to_vec()))?;
        let mut all = Vec::new();
        loop {
            let mut seen = Vec::new();
            for (at, lines) in waves.advance(&pool)? {
                assert_eq!(at, seen.len());
                assert!(at == 0 || seen.ends_with(b"\n"));
                seen.extend_from_slice(&lines);
            }
            assert_eq!(seen, waves.current());
            all.push(seen);
            let is_last = waves.is_last();
            waves.release();
            if is_last {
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
    fn a_file_named_as_packed_has_to_be() {
        let packed = zstd::encode_all(&b""[..], 1).unwrap();
        let path = file("named", b"").with_extension("jsonl.ZST");
        for (bytes, is_right) in
            [(&packed[..0], false), (&packed[..1], false), (&packed[..3], false), (&packed, true)]
        {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(waves(&path, 10).is_ok(), is_right, "{bytes:?}");
            let read = open_unpacked(&path).and_then(|mut f| f.read_to_end(&mut Vec::new()));
            assert_eq!(read.is_ok(), is_right, "{bytes:?}");
        }
        std::fs::remove_file(&path).unwrap();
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

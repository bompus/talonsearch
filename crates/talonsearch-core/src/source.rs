//! Files that a caller loads, as they are or packed with zstd.

use memmap2::MmapMut;
use parking_lot::Mutex;

use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek};
use std::path::Path;

/// What is read at once beyond the size that is wanted.
const PIECE: usize = 1024 * 1024;
/// The most input to keep while looking for the end of a line, including when reporting an error.
pub(crate) const LONGEST: usize = 1024 * 1024 * 1024;
pub(crate) const TOO_LONG: &str = "an input line exceeds 1 GiB; put one document on each line";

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
pub fn unpacked<'a>(input: impl Read + Send + 'a) -> io::Result<Box<dyn Read + Send + 'a>> {
    unpack(None, input)
}

/// Opens a named input for reading from its current position, including pipes.
pub fn unpacked_file<'a>(path: &Path, file: &'a mut File) -> io::Result<Box<dyn Read + Send + 'a>> {
    unpack(Some(path), file)
}

fn unpack<'a>(
    path: Option<&Path>,
    mut input: impl Read + Send + 'a,
) -> io::Result<Box<dyn Read + Send + 'a>> {
    let mut start = Vec::with_capacity(4);
    input.by_ref().take(4).read_to_end(&mut start)?;
    let packed = packed_start(path, &start)?;
    let whole = Cursor::new(start).chain(input);
    if packed {
        #[cfg(not(target_family = "wasm"))]
        return Ok(Box::new(zstd::Decoder::new(whole)?));
        #[cfg(target_family = "wasm")]
        return Err(io::Error::new(io::ErrorKind::Unsupported, "zstd is unavailable in wasm"));
    }
    Ok(Box::new(whole))
}

/// As `unpacked`, for a file. One whose name says that it is packed has to be, or a file that lost all
/// of its content on the way would count as one without documents.
pub fn open_unpacked(path: &Path) -> io::Result<Box<dyn Read + Send>> {
    unpack(Some(path), File::open(path)?)
}

fn packed_start(path: Option<&Path>, start: &[u8]) -> io::Result<bool> {
    let packed = is_packed(start);
    if let Some(path) =
        path.filter(|p| !packed && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zst")))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not packed with zstd, or its start is missing", path.display()),
        ));
    }
    Ok(packed)
}

/// What is found in lines that begin at a place in their wave. The lines are whole.
type Look<'a, T> = &'a (dyn Fn(&[u8], usize) -> T + Sync);

/// The lines of a file, a wave at a time. A wave has a little more than the wanted size.
pub(crate) struct Waves<'a, T> {
    input: Box<dyn Read + Send>,
    room: Room,
    has_ended: bool,
    size: usize,
    target: usize,
    /// The current wave.
    start: usize,
    end: usize,
    /// When a wave ends at a comma, the end of the physical line.
    list_end: Option<usize>,
    /// For checking a long plain list before the first cut and detecting changes between reads.
    probe: Option<(File, std::time::SystemTime)>,
    /// Physical bytes discarded before the comma now used as an opening bracket.
    consumed: usize,
    /// The most documents of a wave.
    most_docs: usize,
    look: Look<'a, T>,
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
    memchr::memchr(b'\n', rest).map(|at| from + at + 1)
}

impl<'a, T: Send> Waves<'a, T> {
    /// Opens a file, before its first wave.
    pub(crate) fn open(
        path: &Path,
        target: usize,
        most_docs: usize,
        look: Look<'a, T>,
    ) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let mut start = [0; 4];
        let n = fill(&mut file, &mut start)?;
        let is_packed = packed_start(Some(path), &start[..n])?;
        let meta = file.metadata()?;
        let len = meta.len();
        let probe = if !is_packed
            && most_docs != usize::MAX
            && meta.is_file()
            && len > (target + PIECE) as u64
            && len <= LONGEST as u64
        {
            file.try_clone().ok().zip(meta.modified().ok())
        } else {
            None
        };
        file.rewind()?;
        let input: Box<dyn Read + Send> = if is_packed {
            #[cfg(not(target_family = "wasm"))]
            {
                Box::new(zstd::Decoder::new(BufReader::with_capacity(PIECE, file))?)
            }
            #[cfg(target_family = "wasm")]
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "zstd is unavailable in wasm",
                ));
            }
        } else {
            Box::new(file)
        };
        Ok(Self {
            input,
            room: Room::default(),
            has_ended: len == 0,
            size: if is_packed { usize::MAX } else { usize::try_from(len).unwrap_or(usize::MAX) },
            target,
            start: 0,
            end: 0,
            list_end: None,
            probe,
            consumed: 0,
            most_docs,
            look,
        })
    }

    /// How large a wave can be, for all that is known without unpacking the file.
    pub(crate) fn size_at_most(&self) -> usize {
        self.size
    }

    /// The lines of the current wave. None when the file has none.
    pub(crate) fn current(&self) -> &[u8] {
        &self.room.read()[self.start..self.end]
    }

    /// Whether no more follow.
    pub(crate) fn is_last(&self) -> bool {
        self.has_ended && self.end == self.room.len
    }

    /// While the words of this wave are written, read the next one. After a full wave leave
    /// room for its words and checksums by reading only part of the text and no keys.
    pub(crate) fn read_ahead(&mut self, pool: &rayon::ThreadPool) -> io::Result<Option<Vec<T>>> {
        if self.end < self.target || self.most_docs != usize::MAX || self.list_end.is_some() {
            return self.advance(pool).map(Some);
        }
        let tail = &self.room.read()[self.end..];
        let mut next = Room::default();
        next.of_size(self.target + PIECE)?[..tail.len()].copy_from_slice(tail);
        next.len = tail.len();
        self.room = next;
        self.end = 0;

        let end = self.target * 3 / 4;
        let from = self.room.len;
        if !self.has_ended && from < end {
            let count = fill(&mut self.input, &mut self.room.of_size(end)?[from..end])?;
            self.room.len += count;
            self.has_ended = count < end - from;
        }
        Ok(None)
    }

    /// Goes to the next wave, and gives what `look` finds in it, in the order of the lines. The lines
    /// are looked at while more of them are read.
    pub(crate) fn advance(&mut self, pool: &rayon::ThreadPool) -> io::Result<Vec<T>> {
        let (look, most_docs) = (self.look, self.most_docs);
        if let Some(end) = self.list_end {
            // The comma that closed the previous part now opens this one.
            self.start = self.end - 1;
            let line = &mut self.room.of_size(end)?[self.start..end];
            line[0] = b'[';
            let cut = list_cut(line, most_docs, self.target);
            self.list_end = cut.map(|_| end);
            self.end = cut.map_or(end, |n| self.start + n);
            if let Some(n) = cut {
                line[n - 1] = b']';
            }
            return Ok(vec![look(&line[..self.end - self.start], 0)]);
        }
        let (input, room, has_ended) = (&mut self.input, &mut self.room, &mut self.has_ended);
        self.start = 0;
        if self.consumed > 0 {
            room.drain(self.end - 1);
            room.of_size(1)?[0] = b'[';
        } else {
            room.drain(self.end);
        }
        let (found, mut seen) = (Mutex::new(Vec::new()), 0);
        let add = |lines: &[u8], at: usize| {
            let new = look(lines, at);
            found.lock().push((at, new));
        };
        // All lines that end before `target` are of this wave.
        let (buffered, target) = (room.len, self.target);
        let mut len = if buffered < target && most_docs == usize::MAX { 0 } else { buffered };
        let mut docs_seen = 0;
        let mut full = None;
        let mut rest = &mut room.of_size(target + PIECE)?[..target.max(buffered)];
        pool.in_place_scope(|scope| {
            let add = &add;
            let mut searched = 0;
            while len < buffered || (!*has_ended && len < target) {
                let to = &mut rest[len - seen..];
                // Fewer parts keep fewer partly filled arrays of keys until they are joined.
                let wanted = to.len().min(if most_docs == usize::MAX { 4 * PIECE } else { PIECE });
                if len < buffered {
                    len = (len + wanted).min(buffered);
                } else {
                    let count = fill(input, &mut to[..wanted])?;
                    (len, *has_ended) = (len + count, count < wanted);
                }
                // The previous piece ended with part of a line. Search only the new bytes.
                let read = &rest[searched..len - seen];
                if let Some(end) = memchr::memrchr(b'\n', read) {
                    let end = searched + end;
                    let (lines, later) = rest.split_at_mut(end + 1);
                    let at = seen;
                    if most_docs < usize::MAX {
                        let count = count_docs(lines);
                        if docs_seen + count >= most_docs {
                            full = Some(at + lines.len());
                            break;
                        }
                        docs_seen += count;
                    }
                    scope.spawn(move |_| add(lines, at));
                    (seen, rest) = (at + end + 1, later);
                }
                searched = len - seen;
            }
            io::Result::Ok(())
        })?;
        room.len = len;
        // With so many documents, the wave ends with the last whole one.
        let target = full.map_or(target, |end| end - 1);
        let (mut end, mut searched) = (None, target);
        let mut cut = None;
        let mut probe = self.probe.as_ref();
        loop {
            if end.is_none() {
                end = line_after(room.read(), searched);
                searched = searched.max(room.len);
            }
            if end.unwrap_or(room.len) - seen + self.consumed > LONGEST {
                return Err(io::Error::new(io::ErrorKind::InvalidData, TOO_LONG));
            }
            // Up to the start of the next wave, to know whether there is one.
            if *has_ended || end.is_some_and(|end| end < room.len) {
                break;
            }
            // Only split an unfinished line if the rest of the file belongs to this list.
            // Otherwise an error on a later line could change which segments have been written.
            if seen == 0 && end.is_none() && room.len >= target + PIECE {
                if let Some((file, _)) = probe.take() {
                    cut = prefix_cut(room.read(), most_docs, target);
                    if cut.is_some()
                        && (self.consumed > 0 || tail_bracket(file, room.len, self.size)?)
                    {
                        break;
                    }
                    cut = None;
                }
            }
            let len = room.len;
            let count = fill(input, &mut room.of_size(len + PIECE)?[len..len + PIECE])?;
            (room.len, *has_ended) = (len + count, count < PIECE);
        }
        if let Some((file, modified)) = &self.probe {
            let meta = file.metadata()?;
            if meta.modified()? != *modified
                || meta.len() != self.size as u64
                || (*has_ended && self.consumed + room.len != self.size)
                || (self.consumed > 0
                    && cut.is_none()
                    && (!*has_ended || seen > 0 && seen != room.len))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "input changed while reading the list",
                ));
            }
        }
        if let Some(n) = cut {
            self.end = n;
            self.consumed += n - 1;
            room.of_size(n)?[n - 1] = b']';
            return Ok(vec![look(&room.read()[..n], 0)]);
        }
        self.probe = None;
        self.consumed = 0;
        self.end = end.unwrap_or(room.len);
        if seen < self.end {
            let tail = &room.read()[seen..self.end];
            if tail.len() > most_docs - docs_seen || self.end > self.target {
                let (len, list) = end_of_docs(tail, most_docs - docs_seen, seen, self.target);
                self.end = seen + len;
                self.list_end = list.map(|n| seen + n);
            }
            if self.list_end.is_some() {
                room.of_size(self.end)?[self.end - 1] = b']';
            }
            add(&room.read()[seen..self.end], seen);
        }
        let mut found = found.into_inner();
        found.sort_unstable_by_key(|(at, _)| *at);
        Ok(found.into_iter().map(|(_, new)| new).collect())
    }
}

/// Each line with its end.
pub(crate) fn lines_of(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut from = 0;
    let ends = memchr::memchr_iter(b'\n', data).map(|at| at + 1);
    let ends = ends.chain((data.last() != Some(&b'\n')).then_some(data.len()));
    ends.map(move |end| &data[std::mem::replace(&mut from, end)..end])
}

/// How many documents a line counts for: one, or in a list each `{`, which is as many or more.
fn docs_in(line: &[u8]) -> usize {
    match line.trim_ascii_start() {
        list @ [b'[', ..] => memchr::memchr_iter(b'{', list).count().max(1),
        _ => 1,
    }
}

fn count_docs(lines: &[u8]) -> usize {
    lines_of(lines).map(docs_in).sum()
}

/// Where to end a list within both limits, keeping at least one document.
fn list_cut(line: &[u8], most: usize, bytes: usize) -> Option<usize> {
    prefix_cut(line.trim_ascii_end().strip_suffix(b"]")?, most, bytes)
}

#[cfg(any(unix, windows))]
fn tail_bracket(file: &File, from: usize, len: usize) -> io::Result<bool> {
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;

    let mut buf = vec![0; PIECE];
    let mut last = None;
    let mut at = from;
    while at < len {
        let part = &mut buf[..PIECE.min(len - at)];
        #[cfg(unix)]
        file.read_exact_at(part, at as u64)?;
        #[cfg(windows)]
        let part = match file.seek_read(part, at as u64)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => &part[..n],
        };
        if memchr::memchr(b'\n', part).is_some_and(|i| at + i + 1 != len) {
            last = None;
            break;
        }
        at += part.len();
        last = part.trim_ascii_end().last().copied().or(last);
    }
    // Windows seek_read moves the cursor shared with the reader.
    #[cfg(windows)]
    {
        let mut cursor = file;
        cursor.seek(io::SeekFrom::Start(from as u64))?;
    }
    Ok(last == Some(b']'))
}

#[cfg(not(any(unix, windows)))]
fn tail_bracket(_: &File, _: usize, _: usize) -> io::Result<bool> {
    Ok(false)
}

/// The comma where a JSON array can be split near `bytes`, between complete objects.
/// The input can be a prefix. The caller still has to validate both parts.
pub fn json_array_cut(line: &[u8], bytes: usize) -> Option<usize> {
    prefix_cut(line, usize::MAX, bytes).map(|n| n - 1)
}

fn prefix_cut(line: &[u8], mut most: usize, bytes: usize) -> Option<usize> {
    let [b'[', list @ ..] = line.trim_ascii_start() else { return None };
    let start = line.len() - line.trim_ascii_start().len() + 1;
    let mut before = None;
    let mut cut = None;
    if !crate::mapping::list_prefix_cut(list, |at| {
        let rest = &list[at.end..];
        let next = rest.trim_ascii_start();
        let end = start + at.end + rest.len() - next.len() + 1;
        if end > bytes && before.is_some() {
            cut = before;
            return false;
        }
        if !next.starts_with(b",") {
            return false;
        }
        most -= 1;
        before = Some(end);
        if most == 0 || end >= bytes {
            cut = before;
            return false;
        }
        true
    }) {
        return None;
    }
    let cut = cut.or_else(|| before.filter(|_| line.len() > bytes));
    cut.filter(|&n| line[n..].trim_ascii_start().starts_with(b"{"))
}

/// Only the last piece can reach either limit. Keep the rest for the next wave.
fn end_of_docs(data: &[u8], mut left: usize, seen: usize, target: usize) -> (usize, Option<usize>) {
    let mut end = 0;
    for line in lines_of(data) {
        let docs = docs_in(line);
        let room = target.saturating_sub(seen + end);
        if docs > left || line.len() > room {
            let cut = list_cut(line, left, room);
            if seen + end > 0
                && cut.unwrap_or(line.len()) > room
                && (line.len() > PIECE || line.trim_ascii_start().starts_with(b"["))
            {
                break;
            }
            if let Some(cut) = cut {
                return (end + cut, Some(end + line.len()));
            }
        }
        end += line.len();
        if docs >= left {
            break;
        }
        left -= docs;
    }
    (end, None)
}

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
    fn waves(path: &Path, target: usize, most_docs: usize) -> std::io::Result<Vec<Vec<u8>>> {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap();
        let mut waves = Waves::open(path, target, most_docs, &|lines, at| (at, lines.to_vec()))?;
        let mut all = Vec::new();
        let mut next = None;
        loop {
            let mut seen = Vec::new();
            let parts = match next {
                Some(parts) => parts,
                None => waves.advance(&pool)?,
            };
            for (at, lines) in parts {
                assert_eq!(at, seen.len());
                assert!(at == 0 || seen.ends_with(b"\n"));
                seen.extend_from_slice(&lines);
            }
            assert_eq!(seen, waves.current());
            all.push(seen);
            if waves.is_last() {
                return Ok(all);
            }
            next = waves.read_ahead(&pool)?;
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
                let wanted = waves(&plain, target, usize::MAX).unwrap();
                assert_eq!(wanted.concat(), text.as_bytes());
                assert_eq!(waves(&packed, target, usize::MAX).unwrap(), wanted, "{target}");
                for most in if text.len() < 100 { 1..4 } else { 20_000..20_001 } {
                    let few = waves(&plain, target, most).unwrap();
                    assert_eq!(few.concat(), text.as_bytes());
                    let lines = |wave: &[u8]| wave.split_inclusive(|&b| b == b'\n').count();
                    assert!(few.iter().all(|wave| lines(wave) <= most));
                    let few = waves(&packed, target, most).unwrap();
                    assert_eq!(few.concat(), text.as_bytes());
                    assert!(few.iter().all(|wave| lines(wave) <= most));
                }
            }
            for path in [plain, packed] {
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    #[test]
    fn a_line_can_end_either_side_of_a_read_boundary() {
        for (piece, most) in [(super::PIECE, 100), (4 * super::PIECE, usize::MAX)] {
            let mut text = Vec::new();
            for end in [piece - 1, 2 * piece, 3 * piece + 1] {
                text.resize(end - 1, b'x');
                text.push(b'\n');
            }
            text.extend_from_slice(b"last");
            let path = file("boundary", &text);
            let parts = waves(&path, 4 * piece, most).unwrap();
            assert!(parts.concat() == text);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn reading_ahead_keeps_only_part_of_the_next_wave_and_no_keys() {
        let target = 8 * super::PIECE;
        let text = b"one line and its end\n".repeat(target / 10);
        let path = file("ahead", &text);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let mut input = Waves::open(&path, target, usize::MAX, &|_, _| ()).unwrap();
        input.advance(&pool).unwrap();
        let end = input.current().len();
        assert!(input.read_ahead(&pool).unwrap().is_none());
        assert!(input.room.len < target);
        assert_eq!(input.room.read(), &text[end..end + input.room.len]);
        input.advance(&pool).unwrap();
        assert_eq!(input.current(), &text[end..end + input.current().len()]);
        drop(input);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_line_with_a_list_counts_for_its_documents() {
        let text =
            [r#"{"a":[{},{}]}"#, " [{},{ },", "\t[ {}, {}, {} ]", "[]", "{", "[{}]"].join("\n");
        let path = file("lists", text.as_bytes());
        let ends = |most: usize| -> Vec<usize> {
            let waves = waves(&path, 1000, most).unwrap();
            waves.iter().map(|wave| memchr::memchr_iter(b'\n', wave).count()).collect()
        };
        assert_eq!(ends(1), [1, 1, 0, 0, 1, 1, 1, 0]);
        assert_eq!(ends(3), [2, 1, 2]);
        assert_eq!(ends(4), [2, 1, 2]);
        assert_eq!(ends(7), [4, 1]);
        std::fs::remove_file(path).unwrap();
        // A list that is longer than what is counted at once.
        let long = format!("{{}}\n[{}]\n{{}}\n", vec!["{}"; 1_000_000].join(","));
        let path = file("long_list", long.as_bytes());
        assert_eq!(waves(&path, long.len(), 900_000).unwrap().len(), 3);
        assert_eq!(waves(&path, long.len(), 1_000_001).unwrap().len(), 2);
        assert_eq!(waves(&path, long.len(), 1_000_003).unwrap().len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_list_respects_the_byte_target_in_every_part() {
        let first = file("after", b"{}\n[{},{}]");
        assert_eq!(
            waves(&first, 6, 100).unwrap(),
            [b"{}\n".to_vec(), b"[{}]".to_vec(), b"[{}]".to_vec()]
        );
        std::fs::remove_file(first).unwrap();
        // A long line goes to the next part too. A short one may pass the target by its own length.
        let long = format!("{{\"a\":\"{}\"}}\n", "a".repeat(super::PIECE));
        let text = format!("{{}}\n{long}{{}}\n");
        for (name, bytes) in [
            ("long", text.as_bytes().to_vec()),
            ("long_zstd", zstd::encode_all(text.as_bytes(), 1).unwrap()),
        ] {
            let path = file(name, &bytes);
            for target in [100, super::PIECE] {
                let parts = waves(&path, target, usize::MAX).unwrap();
                assert_eq!(parts, [b"{}\n".as_slice(), long.as_bytes(), b"{}\n"]);
            }
            std::fs::remove_file(path).unwrap();
        }
        let text = r#"[{},{},{},{},{},{"large":12345},{}]"#;
        for (name, bytes) in [
            ("bytes", text.as_bytes().to_vec()),
            ("bytes_zstd", zstd::encode_all(text.as_bytes(), 1).unwrap()),
        ] {
            let path = file(name, &bytes);
            for most in [2, 100] {
                let parts = waves(&path, 7, most).unwrap();
                let parts: Vec<_> = parts.iter().map(|p| std::str::from_utf8(p).unwrap()).collect();
                assert_eq!(parts, ["[{},{}]", "[{},{}]", "[{}]", r#"[{"large":12345}]"#, "[{}]"]);
            }
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_long_list_has_the_same_waves_as_its_packed_copy() {
        let item =
            format!(r#"{{"id":1,"text":"}},{{ {}","nested":[{{}},{{}}]}}"#, "x".repeat(8192));
        let list = format!(" [ {} ]\r\n", vec![&item[..]; 601].join(", "));
        let plain = file("one_list", list.as_bytes());
        let packed = file("one_list_packed", &zstd::encode_all(list.as_bytes(), 1).unwrap());
        let target = super::PIECE;
        for most in [59, 400_000, usize::MAX] {
            let parts = waves(&plain, target, most).unwrap();
            assert!(parts.len() > 1);
            assert!(parts.iter().eq(waves(&packed, target, most).unwrap().iter()));
        }
        let giant = format!(r#"[{{"id":1,"title":"{}"}}]"#, "x".repeat(3 * target));
        std::fs::write(&plain, &giant).unwrap();
        assert!(waves(&plain, target, 100)
            .unwrap()
            .iter()
            .map(Vec::as_slice)
            .eq([giant.as_bytes()]));
        // The second line must not supply the missing bracket of the first.
        let bad = format!("{}\n[{{}}]\n", list.trim_end_matches(['\r', '\n', ']']));
        std::fs::write(&plain, &bad).unwrap();
        assert!(waves(&plain, target, 100).unwrap()[0].ends_with(b" \n"));
        for path in [plain, packed] {
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn prefix_cut_handles_truncated_items_closing_brackets_and_straddling_docs() {
        assert_eq!(
            super::json_array_cut(br#"[{"id":1},{"id":2},{"id":3,"body":"incomplete"#, 20),
            Some(18)
        );
        assert_eq!(super::json_array_cut(br#"[{"id":1},{"id":2}]"#, 12), Some(9));
        // Invalid syntax or non-JSON whitespace still returns None.
        assert_eq!(super::json_array_cut(b"[{\"id\":1}\x0c,{\"id\":2}]", 12), None);
        assert_eq!(super::json_array_cut(br#"[{"id":1},{"id":2},invalid"#, 20), None);

        // A document larger than PIECE straddling `target` must still cut at the prior object
        // on the first target + PIECE read without buffering the rest of the file.
        let target = super::PIECE;
        let small = format!(r#"{{"id":1,"title":"{}"}}"#, "a".repeat(8192));
        let straddle = format!(r#"{{"id":2,"title":"{}"}}"#, "b".repeat(super::PIECE + 16_384));
        let mut items = vec![small.as_str(); 100];
        items.push(straddle.as_str());
        items.extend(std::iter::repeat_n(small.as_str(), 400));
        let list = format!("[{}]", items.join(","));
        let path = file("straddling_doc", list.as_bytes());
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let mut input = Waves::open(&path, target, 400_000, &|_, _| ()).unwrap();
        input.advance(&pool).unwrap();
        assert_eq!(input.room.len, target + super::PIECE);
        assert!(input.current().len() <= target);
        assert!(input.consumed > 0);
        drop(input);
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a_list_changed_between_passes_is_an_error() {
        let target = super::PIECE;
        let item = format!(r#"{{"id":1,"title":"{}"}}"#, "x".repeat(8192));
        let list = format!("[{}]", vec![&item[..]; 600].join(","));
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        for append in [false, true] {
            let path = file("changing_list", list.as_bytes());
            let mut input = Waves::open(&path, target, 400_000, &|_, _| ()).unwrap();
            input.advance(&pool).unwrap();
            assert_eq!(input.room.len, 2 * target);
            assert_eq!(input.consumed, input.current().len() - 1);
            // Windows denies `set_len` on an append-only handle; open with write access and seek.
            let mut writer = std::fs::File::options().write(true).open(&path).unwrap();
            if !append {
                writer.set_len((2 * target) as u64).unwrap();
            }
            std::io::Seek::seek(&mut writer, std::io::SeekFrom::End(0)).unwrap();
            writer.write_all(b"]").unwrap();
            drop(writer);
            assert!(input.advance(&pool).is_err());
            drop(input);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    #[ignore = "allocates a full 1 GiB line and its growing buffer"]
    fn a_carried_newline_starts_a_fresh_line_limit() {
        let path = file("carried", &[]);
        let mut out = zstd::Encoder::new(std::fs::File::create(&path).unwrap(), 1).unwrap();
        let target = 2 * super::PIECE;
        out.write_all(b"[{},").unwrap();
        out.write_all(&vec![b' '; target - 6]).unwrap();
        out.write_all(b"{}]\n{}\n").unwrap();
        std::io::copy(&mut std::io::repeat(b' ').take((super::LONGEST - 1) as u64), &mut out)
            .unwrap();
        out.write_all(b"\n").unwrap();
        out.finish().unwrap();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let mut input = Waves::open(&path, target, 100, &|_, _| ()).unwrap();
        while !input.is_last() {
            input.advance(&pool).unwrap();
        }
        assert_eq!(input.current().len(), super::LONGEST);
        drop(input);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_source_can_be_shortened_after_open() {
        const CHILD: &str = "TALON_SHORTEN_SOURCE";
        if std::env::var_os(CHILD).is_some() {
            let path = file("shortened", &b"{\"id\":1}\n".repeat(4096));
            let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
            let mut input = Waves::open(&path, 1024, 100, &|bytes, _| bytes.to_vec()).unwrap();
            std::fs::File::create(&path).unwrap();
            let _ = input.advance(&pool);
            drop(input);
            std::fs::remove_file(path).unwrap();
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("a_source_can_be_shortened_after_open")
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
    }

    #[test]
    fn a_list_resumes_at_the_next_object() {
        let text = " {}\n [ {\"a\":[{},{}]}, {}, {}, {}, {} ]\r\n{}";
        for (name, bytes) in [
            ("split", text.as_bytes().to_vec()),
            ("split_packed", zstd::encode_all(text.as_bytes(), 1).unwrap()),
        ] {
            let path = file(name, &bytes);
            let parts = waves(&path, 100, 2).unwrap();
            let parts: Vec<_> = parts.iter().map(|p| std::str::from_utf8(p).unwrap()).collect();
            assert_eq!(parts, [" {}\n [ {\"a\":[{},{}]}]", "[ {}, {}]", "[ {}, {} ]\r\n", "{}"]);
            std::fs::remove_file(path).unwrap();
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
            assert_eq!(waves(&path, 10, usize::MAX).is_ok(), is_right, "{bytes:?}");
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

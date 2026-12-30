use super::ChunkPosting;
use crate::codec::{read_varint, write_varint};
use std::io;

const BLOCK_BYTES: usize = 1024 * 1024;
/// The bytes at the end of a piece that say where the next one is.
const LINK_BYTES: usize = 4;
/// The sizes of the first pieces of a list. All later ones have the last size.
const PIECE_BYTES: [u16; 13] = [16, 16, 16, 24, 32, 48, 80, 128, 192, 288, 432, 640, 1024];
/// Most words are in one or two documents of a chunk. So few bytes are kept without a piece.
const SHORT_BYTES: usize = 8;

/// The packed postings of the words of a chunk, because a build holds all of a wave's at once. Each
/// posting is a varint of `doc delta << 2 | in title or code << 1 | single position`, the title and
/// code counts if it has any, the number of positions if not one, and the position deltas.
///
/// The lists grow side by side in blocks that they share. Each is a chain of pieces: a list of its
/// own in memory for each word would leave a trail of outgrown ones that the allocator keeps.
#[derive(Default)]
pub(super) struct PackedLists {
    // Give a wave back to the system before the next one needs the room.
    blocks: Vec<memmap2::MmapMut>,
    /// How much of the last block is taken.
    used: usize,
    lists: Vec<List>,
    /// The posting that is being added.
    posting: Vec<u8>,
}

struct List {
    last_doc: u32,
    bytes: Bytes,
}

enum Bytes {
    Short {
        len: u8,
        bytes: [u8; SHORT_BYTES],
    },
    /// Where the first piece is, where the next byte goes, and how many fit there. `piece` is the
    /// place of the last piece in `PIECE_BYTES`.
    Pieces {
        piece: u8,
        left: u16,
        first: u32,
        end: u32,
    },
}

const _: () = assert!(size_of::<List>() == 16);

fn after(piece: u8) -> u8 {
    (piece + 1).min(PIECE_BYTES.len() as u8 - 1)
}

impl PackedLists {
    pub(super) fn len(&self) -> usize {
        self.lists.len()
    }

    /// Adds an empty list.
    pub(super) fn add_list(&mut self) {
        let bytes = Bytes::Short { len: 0, bytes: [0; SHORT_BYTES] };
        self.lists.push(List { last_doc: 0, bytes });
    }

    fn new_piece(&mut self, piece: u8) -> io::Result<u32> {
        let bytes = usize::from(PIECE_BYTES[usize::from(piece)]) + LINK_BYTES;
        if self.blocks.is_empty() || self.used + bytes > BLOCK_BYTES {
            self.blocks.push(memmap2::MmapMut::map_anon(BLOCK_BYTES)?);
            self.used = 0;
        }
        let at = u32::try_from((self.blocks.len() - 1) * BLOCK_BYTES + self.used);
        self.used += bytes;
        at.map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "the postings of one thread exceed 4 GiB")
        })
    }

    fn write(&mut self, at: u32, bytes: &[u8]) {
        let at = at as usize;
        self.blocks[at / BLOCK_BYTES][at % BLOCK_BYTES..][..bytes.len()].copy_from_slice(bytes);
    }

    /// Adds a document to a list, later than the ones before it. `entries` hold a position in their
    /// low half, in ascending order.
    pub(super) fn push(&mut self, list: usize, local_doc: u32, entries: &[u64]) -> io::Result<()> {
        let doc_delta = local_doc - self.lists[list].last_doc;
        self.lists[list].last_doc = local_doc;
        let out = &mut self.posting;
        out.clear();
        if let &[only] = entries {
            let pos = only as u32;
            let field = pos & 3;
            if field == 2 {
                // Common case (~65% of postings): single body-only occurrence.
                write_varint((doc_delta << 2) | 1, out);
            } else {
                write_varint((doc_delta << 2) | 3, out);
                match field {
                    0 => out.extend_from_slice(&[2, 0]),
                    1 => out.extend_from_slice(&[0, 1]),
                    _ => out.extend_from_slice(&[1, 0, 1]),
                }
            }
            write_varint(pos, out);
        } else {
            let (mut tf_title, mut tf_code, mut tf_heading) = (0u32, 0u32, 0u32);
            for &e in entries {
                match e & 3 {
                    0 => tf_title += 1,
                    1 => tf_code += 1,
                    3 => tf_heading += 1,
                    _ => {}
                }
            }
            let has_non_body = tf_title | tf_code | tf_heading != 0;
            write_varint(doc_delta << 2 | u32::from(has_non_body) << 1, out);
            if has_non_body {
                // Bit 0 of the first field-count varint marks whether a 3rd `tf_heading` varint follows,
                // keeping heading-free title/code postings to the exact 2 varints of the 3-field path.
                let has_heading = tf_heading != 0;
                write_varint((tf_title << 1) | u32::from(has_heading), out);
                write_varint(tf_code, out);
                if has_heading {
                    write_varint(tf_heading, out);
                }
            }
            write_varint(entries.len() as u32, out);
            let mut prev = 0u32;
            for &e in entries {
                write_varint(e as u32 - prev, out);
                prev = e as u32;
            }
        }
        let posting = std::mem::take(&mut self.posting);
        let res = self.append(list, &posting);
        self.posting = posting;
        res
    }

    fn append(&mut self, list: usize, mut from: &[u8]) -> io::Result<()> {
        let (mut piece, mut left, first, mut end) = match &mut self.lists[list].bytes {
            Bytes::Short { len, bytes } => {
                let start = usize::from(*len);
                if let Some(to) = bytes.get_mut(start..start + from.len()) {
                    to.copy_from_slice(from);
                    *len += from.len() as u8;
                    return Ok(());
                }
                let bytes = *bytes;
                let first = self.new_piece(0)?;
                self.write(first, &bytes[..start]);
                (0, PIECE_BYTES[0] - start as u16, first, first + start as u32)
            }
            Bytes::Pieces { piece, left, first, end } => (*piece, *left, *first, *end),
        };
        while !from.is_empty() {
            if left == 0 {
                piece = after(piece);
                let next = self.new_piece(piece)?;
                self.write(end, &next.to_le_bytes());
                (left, end) = (PIECE_BYTES[usize::from(piece)], next);
            }
            let (now, later) = from.split_at(from.len().min(usize::from(left)));
            self.write(end, now);
            left -= now.len() as u16;
            end += now.len() as u32;
            from = later;
        }
        self.lists[list].bytes = Bytes::Pieces { piece, left, first, end };
        Ok(())
    }

    /// The bytes of a list, which it puts together in `room` if they are in pieces.
    fn bytes<'a>(&'a self, list: usize, room: &'a mut Vec<u8>) -> &'a [u8] {
        let (mut at, end) = match &self.lists[list].bytes {
            Bytes::Short { len, bytes } => return &bytes[..usize::from(*len)],
            Bytes::Pieces { first, end, .. } => (*first, *end),
        };
        room.clear();
        let mut piece = 0;
        loop {
            let from = &self.blocks[at as usize / BLOCK_BYTES][at as usize % BLOCK_BYTES..];
            let bytes = usize::from(PIECE_BYTES[usize::from(piece)]);
            // No other piece can hold the end: a link follows each.
            if (at..=at + bytes as u32).contains(&end) {
                room.extend_from_slice(&from[..(end - at) as usize]);
                return room;
            }
            room.extend_from_slice(&from[..bytes]);
            at = u32::from_le_bytes(from[bytes..bytes + LINK_BYTES].try_into().unwrap());
            piece = after(piece);
        }
    }

    /// Calls `each` for every posting of a list, in order, with its positions, which it unpacks to
    /// `positions`.
    pub(super) fn read(
        &self,
        list: usize,
        room: &mut Vec<u8>,
        positions: &mut Vec<u32>,
        mut each: impl FnMut(ChunkPosting, &[u32]),
    ) {
        let bytes = self.bytes(list, room);
        let mut cur = 0usize;
        let mut local_doc = 0u32;
        while cur < bytes.len() {
            let posting = unpack(bytes, &mut cur, local_doc, positions);
            local_doc = posting.local_doc;
            each(posting, positions);
        }
    }

    /// About how many bytes a list has.
    pub(super) fn size(&self, list: usize) -> usize {
        match &self.lists[list].bytes {
            Bytes::Short { len, .. } => usize::from(*len),
            Bytes::Pieces { piece, .. } => {
                let (last, all) = (usize::from(*piece), usize::from(PIECE_BYTES[12]));
                PIECE_BYTES[..=last].iter().map(|&bytes| usize::from(bytes)).sum::<usize>() + all
            }
        }
    }
}

/// Unpacks the posting at `cur`, which is after one of the document `before`.
#[expect(clippy::inline_always, reason = "it is most of the loop that calls it")]
#[inline(always)]
fn unpack(bytes: &[u8], cur: &mut usize, before: u32, positions: &mut Vec<u32>) -> ChunkPosting {
    let head = read_varint(bytes, cur);
    positions.clear();
    ChunkPosting { local_doc: before + (head >> 2), ..unpack_rest(bytes, cur, head, positions) }
}

/// The same without the document, after the first number of the posting.
#[expect(clippy::inline_always, reason = "it is most of the loop that calls it")]
#[inline(always)]
fn unpack_rest(bytes: &[u8], cur: &mut usize, head: u32, positions: &mut Vec<u32>) -> ChunkPosting {
    let (mut tf_title, mut tf_code, mut tf_heading) = (0, 0, 0);
    if head & 2 != 0 {
        let packed_t = read_varint(bytes, cur);
        tf_title = packed_t >> 1;
        tf_code = read_varint(bytes, cur);
        if packed_t & 1 != 0 {
            tf_heading = read_varint(bytes, cur);
        }
    }
    let pos_len = if head & 1 != 0 { 1 } else { read_varint(bytes, cur) };
    let mut pos = 0u32;
    for _ in 0..pos_len {
        pos += read_varint(bytes, cur);
        positions.push(pos);
    }
    ChunkPosting { local_doc: 0, pos_len, tf_title, tf_code, tf_heading }
}

/// Goes through several lists at once, in the order of the documents.
#[derive(Default)]
pub(super) struct ListsTogether {
    cursors: Vec<ListCursor>,
    /// The next document of each list above its place, as a tree in which each number is the smaller one
    /// of the two below it. The lists are its second half. So the next list is found without a branch
    /// that depends on the documents.
    tree: Vec<u64>,
}

#[derive(Default)]
struct ListCursor {
    bytes: Vec<u8>,
    at: usize,
    doc: u32,
    /// The first number of the next posting.
    head: u32,
}

impl ListCursor {
    /// Goes to the next posting, and gives its document, or `u32::MAX` at the end.
    #[inline]
    fn next(&mut self) -> u32 {
        if self.at == self.bytes.len() {
            return u32::MAX;
        }
        self.head = read_varint(&self.bytes, &mut self.at);
        self.doc += self.head >> 2;
        self.doc
    }
}

impl ListsTogether {
    /// Begins with these lists of a chunk.
    pub(super) fn begin(&mut self, lists: &PackedLists, wanted: impl Iterator<Item = usize>) {
        let mut count = 0;
        for list in wanted {
            if self.cursors.len() == count {
                self.cursors.push(ListCursor::default());
            }
            let cursor = &mut self.cursors[count];
            if let Bytes::Short { len, bytes } = &lists.lists[list].bytes {
                cursor.bytes.clear();
                cursor.bytes.extend_from_slice(&bytes[..usize::from(*len)]);
            } else {
                lists.bytes(list, &mut cursor.bytes);
            }
            (cursor.at, cursor.doc) = (0, 0);
            count += 1;
        }
        let half = count.next_power_of_two();
        self.tree.clear();
        self.tree.resize(2 * half, u64::MAX);
        for at in 0..count {
            self.tree[half + at] = u64::from(self.cursors[at].next()) << 32 | at as u64;
        }
        for at in (1..half).rev() {
            self.tree[at] = self.tree[2 * at].min(self.tree[2 * at + 1]);
        }
    }

    /// The next document, or `u32::MAX` at the end.
    #[inline]
    pub(super) fn doc(&self) -> u32 {
        (self.tree[1] >> 32) as u32
    }

    /// Unpacks the next document, unless there is none. Its positions in all lists come to `positions`, in
    /// order, and `each` gets the place of each list that has it.
    #[inline]
    pub(super) fn next(
        &mut self,
        positions: &mut Vec<u32>,
        mut each: impl FnMut(usize),
    ) -> ChunkPosting {
        let doc = self.doc();
        positions.clear();
        let mut all = ChunkPosting { local_doc: doc, ..ChunkPosting::default() };
        let mut count = 0;
        while doc != u32::MAX && self.doc() == doc {
            let list = self.tree[1] as u32 as usize;
            each(list);
            let cursor = &mut self.cursors[list];
            let part = unpack_rest(&cursor.bytes, &mut cursor.at, cursor.head, positions);
            all.pos_len += part.pos_len;
            all.tf_title += part.tf_title;
            all.tf_code += part.tf_code;
            all.tf_heading += part.tf_heading;
            count += 1;
            let mut at = self.tree.len() / 2 + list;
            self.tree[at] = u64::from(cursor.next()) << 32 | list as u64;
            while at > 1 {
                at /= 2;
                self.tree[at] = self.tree[2 * at].min(self.tree[2 * at + 1]);
            }
        }
        if count > 1 {
            positions.sort_unstable();
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::{PackedLists, BLOCK_BYTES, PIECE_BYTES, SHORT_BYTES};

    type Docs = Vec<(u32, Vec<u64>)>;

    /// Adds the documents of all lists in the order of the documents, as a build does.
    fn pack(lists: &[Docs]) -> PackedLists {
        let mut packed = PackedLists::default();
        let mut all: Vec<_> = lists
            .iter()
            .enumerate()
            .flat_map(|(at, docs)| docs.iter().map(move |d| (d.0, at, &d.1)))
            .collect();
        all.sort_unstable();
        for _ in lists {
            packed.add_list();
        }
        for (doc, list, entries) in all {
            packed.push(list, doc, entries).unwrap();
        }
        packed
    }

    fn check(lists: &[Docs]) {
        let packed = pack(lists);
        let (mut room, mut positions) = (vec![1], vec![7]);
        for (at, docs) in lists.iter().enumerate() {
            let mut left = docs.iter();
            packed.read(at, &mut room, &mut positions, |p, kept| {
                let (doc, entries) = left.next().unwrap();
                let count = |field| entries.iter().filter(|&e| e & 3 == field).count();
                assert_eq!(p.local_doc, *doc);
                assert_eq!(
                    (p.tf_title as usize, p.tf_code as usize, p.tf_heading as usize),
                    (count(0), count(1), count(3))
                );
                assert_eq!(p.pos_len as usize, entries.len());
                assert_eq!(kept.len(), entries.len());
                assert!(kept.iter().zip(entries).all(|(&k, &e)| u64::from(k) == e));
            });
            assert!(left.next().is_none());
        }
    }

    fn body(positions: impl Iterator<Item = u32>) -> Vec<u64> {
        positions.map(|p| u64::from(p << 2 | 2)).collect()
    }

    #[test]
    fn postings_come_back_as_they_were() {
        let entry = |position: u32, field: u32| u64::from(position << 2 | field);
        check(&[
            vec![],
            vec![
                (0, vec![entry(0, 0)]),
                (1, vec![entry(3, 2)]),
                (2, vec![entry(0, 0), entry(0, 1), entry(0, 2), entry(40, 2), entry(1 << 29, 2)]),
                (300_000, (0..300).map(|p| entry(p, p % 2)).chain([entry(300, 0)]).collect()),
                (300_001, (0..300).map(|p| entry(p, 0)).collect()),
                (300_002, body(0..u32::from(u16::MAX))),
                (300_003, body(0..70_000)),
            ],
            vec![(300_002, body(9..10))],
        ]);
    }

    #[test]
    fn lists_that_end_beside_the_end_of_a_piece_come_back() {
        // Each posting takes two bytes.
        let sizes = PIECE_BYTES.iter().chain([&PIECE_BYTES[12]; 100]).map(|&n| usize::from(n));
        let ends = sizes.scan(0, |end, bytes| {
            *end += bytes;
            Some(*end)
        });
        let ends = [2, SHORT_BYTES].into_iter().chain(ends).chain([BLOCK_BYTES + 2]);
        let docs = |bytes: usize| (0..bytes as u32 / 2).map(|doc| (doc, body(1..2))).collect();
        let lists: Vec<Docs> = ends.flat_map(|end| [end - 2, end, end + 2].map(docs)).collect();
        check(&lists);
    }

    #[test]
    fn random_lists_come_back() {
        let mut seed = 7u64;
        let mut random = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) % below
        };
        for _ in 0..20 {
            let lists: Vec<Docs> = (0..200)
                .map(|_| {
                    let (docs, gap) = (1 << random(12), 1 << random(16));
                    let mut doc = 0;
                    (0..docs)
                        .map(|_| {
                            doc += 1 + random(gap) as u32;
                            let count = 1 + random(4) * random(4) * random(4);
                            let mut at = 0;
                            let entries = (0..count).map(|_| {
                                at += 1 + random(1 << 10);
                                at << 2 | random(4)
                            });
                            (doc, entries.collect())
                        })
                        .collect()
                })
                .collect();
            check(&lists);
        }
    }
}

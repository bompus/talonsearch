use super::ChunkPosting;
use crate::codec::{read_varint, write_varint};
use std::io;

const BLOCK_BYTES: usize = 64 * 1024;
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
    blocks: Vec<Box<[u8]>>,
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
            self.blocks.push(vec![0; BLOCK_BYTES].into_boxed_slice());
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
        let entries = &entries[..entries.len().min(usize::from(u16::MAX))];
        let (mut tf_title, mut tf_code) = (0u32, 0u32);
        for &e in entries {
            match e & 3 {
                0 => tf_title += 1,
                1 => tf_code += 1,
                _ => {}
            }
        }
        let in_title_code = tf_title | tf_code != 0;
        let single = entries.len() == 1;
        let doc_delta = local_doc - self.lists[list].last_doc;
        self.lists[list].last_doc = local_doc;
        let out = &mut self.posting;
        out.clear();
        write_varint(doc_delta << 2 | u32::from(in_title_code) << 1 | u32::from(single), out);
        if in_title_code {
            write_varint(tf_title, out);
            write_varint(tf_code, out);
        }
        if !single {
            write_varint(entries.len() as u32, out);
        }
        let mut prev = 0u32;
        for &e in entries {
            write_varint(e as u32 - prev, out);
            prev = e as u32;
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
            let head = read_varint(bytes, &mut cur);
            local_doc += head >> 2;
            let (mut tf_title, mut tf_code) = (0u16, 0u16);
            if head & 2 != 0 {
                tf_title = read_varint(bytes, &mut cur) as u16;
                tf_code = read_varint(bytes, &mut cur) as u16;
            }
            let pos_len = if head & 1 != 0 { 1 } else { read_varint(bytes, &mut cur) as u16 };
            positions.clear();
            let mut pos = 0u32;
            for _ in 0..pos_len {
                pos += read_varint(bytes, &mut cur);
                positions.push(pos);
            }
            each(ChunkPosting { local_doc, pos_len, tf_title, tf_code }, positions);
        }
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
                assert_eq!((usize::from(p.tf_title), usize::from(p.tf_code)), (count(0), count(1)));
                assert_eq!(usize::from(p.pos_len), entries.len().min(65_535));
                assert_eq!(kept.len(), usize::from(p.pos_len));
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
        let ends: Vec<usize> = [2, SHORT_BYTES].into_iter().chain(ends).collect();
        assert!(ends[ends.len() - 1] > BLOCK_BYTES);
        let docs = |bytes: usize| (0..bytes as u32 / 2).map(|doc| (doc, body(1..2))).collect();
        let lists: Vec<Docs> =
            ends.iter().flat_map(|&end| [end - 2, end, end + 2].map(docs)).collect();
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
                                at << 2 | random(3)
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

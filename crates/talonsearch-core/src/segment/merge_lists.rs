//! Merges segments from their word lists, without splitting the texts of the documents again.
//!
//! The result has the files, byte for byte, that a build from the texts has. What the lists do not
//! say comes from the texts: how many words each field has, counted when a document is packed, and
//! which spellings only the documents had that are left out.

use super::{
    learn_dict, partition_count, read_for_merge, write_segment, ArenaStrMap, ChunkDocs, Counts,
    DocPacker, Lists, MergeKey, MmapSegment, OlderDict, SegmentMeta, SegmentTombstones, WordRef,
    WordTable,
};
use crate::analyzer::{Analyzer, WORD_RULES};
use crate::block_zstd::PackDict;
use crate::codec::{
    decode_block_docs, extract_doc_positions, prepare_block_positions, BlockHeader,
    DecodedPosBlock, BLOCK_LEN,
};
use crate::dict::TermMeta;
use crate::doc::DocInput;
use crate::schema::IndexSchema;
use bitpacking::{BitPacker, BitPacker4x};
use rayon::prelude::*;
use std::fmt::Display;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

/// The new place of a document that is left out.
const GONE: u32 = u32::MAX;

/// Builds a segment from the documents of `keys`, which are in their final order. `None` when it has
/// to be built from the texts.
#[expect(clippy::too_many_arguments, reason = "what to build, where and with what")]
pub(super) fn build(
    sources: &[Arc<MmapSegment>],
    dead: &[SegmentTombstones],
    keys: &[MergeKey],
    index_dir: &Path,
    schema: &IndexSchema,
    pool: &rayon::ThreadPool,
    threads: usize,
    older_dict: Option<OlderDict<'_>>,
) -> io::Result<Option<SegmentMeta>> {
    let docs: usize = sources.iter().map(|s| s.meta.doc_count as usize).sum();
    let is_current = |s: &Arc<MmapSegment>| s.meta.word_rules == WORD_RULES;
    // The texts of the documents that go are split. A `WordRef` counts the sources in 16 bits.
    let can_merge = docs - keys.len() <= keys.len() / 2
        && u16::try_from(sources.len()).is_ok()
        && sources.iter().all(is_current);
    if !can_merge {
        return Ok(None);
    }
    let Some(places) = new_places(sources, keys) else {
        return Ok(None);
    };
    let read = |places| read_for_merge(sources, dead, &keys[places]);
    let block_size = schema.normalized_docstore_block_size();
    let (words, dict) = pool.join(
        || {
            let words: io::Result<Vec<_>> = sources.par_iter().map(|s| read_words(s)).collect();
            let (tables, metas): (Vec<_>, Vec<_>) = words?.into_iter().unzip();
            let spellings = Spellings::new(sources, &places, &tables)?;
            io::Result::Ok((tables, metas, spellings))
        },
        || learn_dict(keys.len(), read, index_dir, block_size, older_dict),
    );
    let dict = dict?;
    let (mut tables, metas, spellings) = match words {
        Ok(words) => words,
        Err(e) => {
            report(e);
            return Ok(None);
        }
    };
    let (in_lists, in_texts) = (AtomicU64::new(0), AtomicU64::new(0));
    let lists = SegmentLists { sources, metas, places, sum: &in_lists };
    let dict = (!dict.is_empty()).then(|| PackDict::new(&dict));
    let pack = |&(start, end): &(usize, usize)| {
        let mut packer = DocPacker::new(end - start, schema, dict.as_ref());
        let mut lens = Vec::with_capacity(end - start);
        let mut sum = 0u64;
        for (place, doc) in (start as u32..).zip(read(start..end)) {
            let doc = doc?;
            let fields = [&*doc.title, &*doc.code, &*doc.body];
            if spellings.left.load(Ordering::Relaxed) > 0 {
                spellings.find_in(fields);
            }
            let mut field = 0;
            lens.push(fields.map(|text| {
                let mut len = 0u16;
                Analyzer::tokenize_raw_lower(text, |_, at| {
                    len = len.saturating_add(1);
                    sum = sum.wrapping_add(checksum(place, at << 2 | field));
                });
                field += 1;
                len
            }));
            packer.add(doc);
        }
        in_texts.fetch_add(sum, Ordering::Relaxed);
        Ok((packer.docs, lens))
    };
    let ranges = partition_count(keys.len(), threads, block_size);
    let packed: Vec<io::Result<(ChunkDocs, Vec<[u16; 3]>)>> =
        pool.install(|| ranges.par_iter().map(pack).collect());
    let (mut docs, mut lens) = (Vec::new(), Vec::with_capacity(keys.len()));
    for part in packed {
        let (of_part, of_lens) = part?;
        docs.push(of_part);
        lens.extend_from_slice(&of_lens);
    }
    spellings.remove_gone(&mut tables);
    let raw_bytes = keys.iter().map(|k| u64::from(k.raw_bytes)).sum();
    let lists = Lists::Segments(lists);
    let meta =
        write_segment(raw_bytes, pool, threads, docs, &lens, tables, lists, index_dir, schema)?;
    // Also when a document has a word more than 65,535 times, as the lists leave the rest out.
    if in_lists.into_inner() != in_texts.into_inner() {
        report("they do not fit the texts");
        return Ok(None);
    }
    Ok(Some(meta))
}

/// Of one word of a document, given by its position as the lists have it. Each word is in one list, so
/// the sum over all lists is that over all texts, unless a list is damaged.
#[inline]
fn checksum(place: u32, position: u32) -> u64 {
    let key = u64::from(place) << 32 | u64::from(position);
    let mixed = (key ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(0xd6e8_feb8_6659_fd93);
    (mixed ^ mixed >> 32).wrapping_mul(0xd6e8_feb8_6659_fd93)
}

/// The texts are enough to build all lists again, so a merge goes on, and repairs the index.
pub(super) fn report(why: impl Display) {
    eprintln!(
        "talonsearch: merging from the texts of the documents, not from the word lists: {why}"
    );
}

/// Where the documents of each source go. `None` when the order of a source would change.
fn new_places(sources: &[Arc<MmapSegment>], keys: &[MergeKey]) -> Option<Vec<Vec<u32>>> {
    let mut places: Vec<_> =
        sources.iter().map(|s| vec![GONE; s.meta.doc_count as usize]).collect();
    let mut next = vec![0; sources.len()];
    for (new, key) in keys.iter().enumerate() {
        let source = key.source as usize;
        if key.doc < next[source] {
            return None;
        }
        next[source] = key.doc + 1;
        places[source][key.doc as usize] = new as u32;
    }
    Some(places)
}

/// The words of a segment, and where their lists are.
fn read_words(source: &MmapSegment) -> io::Result<(WordTable, Vec<TermMeta>)> {
    let (mut table, mut metas) = (WordTable::default(), Vec::new());
    let add = |bytes: &mut Vec<u8>, word: &[u8]| {
        let start = bytes.len() as u32;
        bytes.extend_from_slice(word);
        (start, bytes.len() as u32)
    };
    source.dict.for_each_chunk(|terms, of_terms| {
        terms.for_each_bytes_in_blocks(0, usize::MAX, 0, usize::MAX, |_, word| {
            let (start, end) = add(&mut table.term_bytes, word);
            table.term_spans.push((start, end, ()));
        });
        metas.extend_from_slice(of_terms);
    })?;
    let infix = source.read_infix()?;
    infix.surfaces.for_each_bytes_in_blocks(0, usize::MAX, 0, usize::MAX, |id, word| {
        let (start, end) = add(&mut table.surf_bytes, word);
        let of = (infix.surface_term_id(id), infix.surface_in_title_code(id));
        table.surf_entries.push((start, end, of));
    });
    Ok((table, metas))
}

/// The lists of the segments that are merged.
pub(super) struct SegmentLists<'a> {
    sources: &'a [Arc<MmapSegment>],
    /// For each source, where the list of each word is.
    metas: Vec<Vec<TermMeta>>,
    /// For each source, the new place of each document.
    places: Vec<Vec<u32>>,
    /// The `checksum` of all that was read.
    sum: &'a AtomicU64,
}

/// Reads one list, a block at a time.
struct ListReader {
    /// Where the next block and its positions are.
    at: usize,
    positions_at: u64,
    blocks: u32,
    is_first: bool,
    last_doc: u32,
    docs: [u32; BLOCK_LEN],
    positions: DecodedPosBlock,
    /// The only position in the list, for a word that is in one place.
    single: Option<u32>,
    /// How many documents the block has, and the current one.
    len: usize,
    slot: usize,
}

impl Default for ListReader {
    fn default() -> Self {
        Self {
            at: 0,
            positions_at: 0,
            blocks: 0,
            is_first: true,
            last_doc: 0,
            docs: [0; BLOCK_LEN],
            positions: DecodedPosBlock::default(),
            single: None,
            len: 0,
            slot: 0,
        }
    }
}

impl ListReader {
    /// Begins a list, before its first block.
    fn begin(&mut self, meta: TermMeta) {
        (self.len, self.slot, self.last_doc, self.is_first) = (0, 0, 0, true);
        self.single = meta.is_pulsed().then(|| meta.pulsed_pos());
        if self.single.is_some() {
            self.docs[0] = meta.pulsed_doc();
            self.blocks = 1;
        } else {
            self.at = meta.postings_offset as usize;
            self.positions_at = u64::from(meta.positions_offset);
            self.blocks = meta.block_count();
        }
    }

    fn next_block(&mut self, source: &MmapSegment) -> bool {
        if self.blocks == 0 {
            return false;
        }
        self.blocks -= 1;
        self.slot = 0;
        if self.single.is_some() {
            self.len = 1;
            return true;
        }
        let block = &source.postings_mmap[self.at..];
        let header = BlockHeader::read_from(block, self.last_doc, self.is_first);
        let payload = &block[header.header_bytes()..];
        decode_block_docs(BitPacker4x::new(), &header, payload, &mut self.docs);
        self.len = header.count();
        prepare_block_positions(
            &source.positions_mmap,
            self.positions_at,
            header.pos_byte_len,
            self.len,
            &mut self.positions,
        );
        self.at += header.total_bytes(payload);
        self.positions_at += header.pos_payload_len() as u64;
        (self.last_doc, self.is_first) = (header.last_doc, false);
        true
    }

    /// Goes on from `slot` to a document that stays, and gives its new place, or `GONE` at the end.
    fn find(&mut self, source: &MmapSegment, places: &[u32]) -> u32 {
        loop {
            while self.slot < self.len {
                let place = places[self.docs[self.slot] as usize];
                if place != GONE {
                    return place;
                }
                self.slot += 1;
            }
            if !self.next_block(source) {
                return GONE;
            }
        }
    }

    /// The positions of the word in the current document.
    fn read_positions(&mut self, source: &MmapSegment, out: &mut Vec<u32>) {
        if let Some(position) = self.single {
            out.clear();
            out.push(position);
        } else {
            let file = &source.positions_mmap;
            extract_doc_positions(BitPacker4x::new(), file, &mut self.positions, self.slot, out);
        }
    }
}

/// How many of the positions are in each field.
fn count_fields(positions: &[u32]) -> [u32; 3] {
    let mut counts = [0; 3];
    for position in positions {
        counts[(position & 3) as usize] += 1;
    }
    counts
}

/// What a thread needs to merge the lists of a word.
#[derive(Default)]
pub(super) struct MergeRoom {
    readers: Vec<ListReader>,
    /// The new place of the next document of each reader that has one, and its source.
    next: Vec<(u32, usize)>,
    pub(super) positions: Vec<u32>,
    sum: u64,
}

impl SegmentLists<'_> {
    /// As `Lists::finish`.
    pub(super) fn finish(&self, room: &MergeRoom) {
        self.sum.fetch_add(room.sum, Ordering::Relaxed);
    }

    /// As `Lists::read`.
    #[inline]
    pub(super) fn read(
        &self,
        of_term: &[WordRef],
        room: &mut MergeRoom,
        mut each: impl FnMut(u32, Counts, &[u32]),
    ) {
        room.readers.resize_with(self.sources.len(), ListReader::default);
        room.next.clear();
        for w in of_term {
            let source = usize::from(w.chunk);
            let reader = &mut room.readers[source];
            reader.begin(self.metas[source][w.at as usize]);
            let place = reader.find(&self.sources[source], &self.places[source]);
            if place != GONE {
                room.next.push((place, source));
            }
        }
        while let Some(first) = (0..room.next.len()).min_by_key(|&at| room.next[at].0) {
            let (mut place, source) = room.next.swap_remove(first);
            // Up to here no other source has the next document.
            let until = room.next.iter().map(|&(place, _)| place).min().unwrap_or(GONE);
            let (reader, places) = (&mut room.readers[source], &self.places[source]);
            let source_segment = &self.sources[source];
            loop {
                reader.read_positions(source_segment, &mut room.positions);
                for &position in &room.positions {
                    room.sum = room.sum.wrapping_add(checksum(place, position));
                }
                let [title, code, body] = count_fields(&room.positions).map(|n| n as u16);
                each(place, Counts { title, code, body }, &room.positions);
                reader.slot += 1;
                place = reader.find(source_segment, places);
                if place >= until {
                    break;
                }
            }
            if place != GONE {
                room.next.push((place, source));
            }
        }
    }
}

/// The spelling is in a document that stays.
const IS_THERE: u8 = 1;
/// The same, in a title or code.
const IN_TITLE: u8 = 2;

/// The spellings in documents that are left out. Each stays only if another document has it.
struct Spellings {
    words: ArenaStrMap<()>,
    /// What is known of each, and what the sources say that can still be true.
    found: Vec<AtomicU8>,
    wanted: Vec<AtomicU8>,
    /// How many of them still have to be looked for in the documents.
    left: AtomicUsize,
}

impl Spellings {
    fn new(
        sources: &[Arc<MmapSegment>],
        places: &[Vec<u32>],
        tables: &[WordTable],
    ) -> io::Result<Self> {
        let of_source =
            |(source, places): (&Arc<MmapSegment>, &Vec<u32>)| gone_spellings(source, places);
        let gone: Vec<io::Result<ArenaStrMap<bool>>> =
            sources.par_iter().zip(places).map(of_source).collect();
        let gone = gone.into_iter().collect::<io::Result<Vec<_>>>()?;
        let mut words = ArenaStrMap::with_capacity(64);
        for of_source in &gone {
            for at in 0..of_source.entries.len() {
                let word = of_source.word(at);
                if words.get_idx(word).is_none() {
                    words.insert(word, ());
                }
            }
        }
        let bits = || (0..words.entries.len()).map(|_| AtomicU8::new(0)).collect::<Vec<_>>();
        let (found, wanted) = (bits(), bits());
        tables.par_iter().zip(&gone).for_each(|(table, gone)| {
            (0..table.surf_entries.len()).into_par_iter().with_min_len(1024).for_each(|at| {
                let word = std::str::from_utf8(table.surf_bytes(at)).unwrap_or_default();
                let Some(id) = words.get_idx(word) else {
                    return;
                };
                let in_title = table.surf_entries[at].2 .1;
                let all = if in_title { IS_THERE | IN_TITLE } else { IS_THERE };
                wanted[id].fetch_or(all, Ordering::Relaxed);
                // What no document says that is left out, one that stays must say.
                let sure = match gone.get_idx(word).map(|at| gone.entries[at].2) {
                    None => all,
                    Some(false) if in_title => all,
                    Some(_) => 0,
                };
                found[id].fetch_or(sure, Ordering::Relaxed);
            });
        });
        let is_open = |(found, wanted): &(&AtomicU8, &AtomicU8)| {
            found.load(Ordering::Relaxed) != wanted.load(Ordering::Relaxed)
        };
        let left = AtomicUsize::new(found.iter().zip(&wanted).filter(is_open).count());
        Ok(Self { words, found, wanted, left })
    }

    /// Notes the spellings that are in the title, code and body of a document that stays.
    fn find_in(&self, fields: [&str; 3]) {
        for (field, bits) in fields.into_iter().zip([3, 3, IS_THERE]) {
            Analyzer::tokenize_raw_lower(field, |word, _| {
                let Some(id) = self.words.get_idx(word) else {
                    return;
                };
                let wanted = self.wanted[id].load(Ordering::Relaxed);
                let before = self.found[id].load(Ordering::Relaxed);
                if before & bits == bits & wanted {
                    return;
                }
                let before = self.found[id].fetch_or(bits & wanted, Ordering::Relaxed);
                if before != wanted && before | (bits & wanted) == wanted {
                    self.left.fetch_sub(1, Ordering::Relaxed);
                }
            });
        }
    }

    /// Takes the spellings that no document has any more out of the tables.
    fn remove_gone(&self, tables: &mut [WordTable]) {
        for table in tables {
            let mut entries = std::mem::take(&mut table.surf_entries);
            entries.retain_mut(|(start, end, (_, in_title))| {
                let word = &table.surf_bytes[*start as usize..*end as usize];
                let id = self.words.get_idx(std::str::from_utf8(word).unwrap_or_default());
                let Some(found) = id.map(|id| self.found[id].load(Ordering::Relaxed)) else {
                    return true;
                };
                *in_title = found & IN_TITLE != 0;
                found != 0
            });
            table.surf_entries = entries;
        }
    }
}

/// The spellings in the documents of a source that are left out, and whether one is in a title or
/// code.
fn gone_spellings(source: &MmapSegment, places: &[u32]) -> io::Result<ArenaStrMap<bool>> {
    let size = source.docstore_block_size();
    let is_gone = |block: usize, slot: usize| places.get(block * size + slot) == Some(&GONE);
    let read = |block: usize| -> io::Result<Vec<DocInput>> {
        if !(0..size).any(|slot| is_gone(block, slot)) {
            return Ok(Vec::new());
        }
        source
            .decode_stored_block(block, |slot| is_gone(block, slot))
            .ok_or_else(|| super::corrupt_block(block))
    };
    let add = |mut words: ArenaStrMap<bool>, block| {
        for doc in read(block)? {
            for (field, in_title) in [(&doc.title, true), (&doc.code, true), (&doc.body, false)] {
                Analyzer::tokenize_raw_lower(field, |word, _| add_word(&mut words, word, in_title));
            }
        }
        Ok(words)
    };
    let new = || ArenaStrMap::with_capacity(64);
    let join = |mut a: ArenaStrMap<bool>, b: ArenaStrMap<bool>| {
        for at in 0..b.entries.len() {
            add_word(&mut a, b.word(at), b.entries[at].2);
        }
        Ok(a)
    };
    (0..source.docstore_block_count())
        .into_par_iter()
        .with_min_len(256)
        .try_fold(new, add)
        .try_reduce(new, join)
}

fn add_word(words: &mut ArenaStrMap<bool>, word: &str, in_title: bool) {
    match words.get_mut(word) {
        Some(was_in_title) => *was_in_title |= in_title,
        None => {
            words.insert(word, in_title);
        }
    }
}

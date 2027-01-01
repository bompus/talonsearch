//! Merges segments from their word lists, without splitting the texts of the documents again.
//!
//! The result has the files, byte for byte, that a build from the texts has, except `docstore.bin`
//! and `docstore.dict` when an older dictionary is taken over: a block whose documents stay
//! together from one segment is then copied as it is, compressed with that dictionary, instead of
//! being packed again. What the lists do not say comes from the texts when a document is packed:
//! how many words each field has, and which of the spellings of a word its documents have, when
//! some documents of a segment go elsewhere.

use super::packed_lists::ListsTogether;
use super::{
    learn_dict, partition_count, read_for_merge, write_segment, ArenaStrMap, ChunkDocs, Counts,
    DocPacker, FormsOfTerms, Lists, MergeKey, MmapSegment, OlderDict, OneByOne, OwnValues,
    PackedDocs, SegmentMeta, SegmentTombstones, WordRef, WordTable, DOC_STORE_BLOCK_SIZE,
};
use crate::analyzer::{count_ascii_tokens, has_accents, Analyzer};
use crate::block_zstd::PackDict;
use crate::codec::{
    decode_block_docs, extract_doc_positions, prepare_checked_positions, BlockHeader,
    DecodedPosBlock, BLOCK_LEN,
};
use crate::dict::TermMeta;
use crate::forms::{FormsOfList, NewForms, WordForms, NOT_KEPT};
use crate::infix::{HAS_ACCENTS, IN_HEADING, IN_TITLE_CODE};
use crate::keyed::KeyedSet;
use crate::schema::IndexSchema;
use bitpacking::{BitPacker, BitPacker4x};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::fmt::Display;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

/// The new place of a document that is left out.
const GONE: u32 = u32::MAX;

/// Builds a segment from the documents of `keys`, which are in their final order. They are those
/// that stay of `span`, from a source and a document there to another. `None` when it has to be built
/// from the texts.
#[expect(clippy::too_many_arguments, reason = "what to build, where and with what")]
pub(super) fn build(
    sources: &[Arc<MmapSegment>],
    dead: &[SegmentTombstones],
    keys: &[MergeKey],
    own: Option<OwnValues<'_>>,
    span: Range<(usize, u32)>,
    index_dir: &Path,
    schema: &IndexSchema,
    pool: &rayon::ThreadPool,
    threads: usize,
    older_dict: Option<OlderDict<'_>>,
) -> io::Result<Option<SegmentMeta>> {
    let Some(parts) = Part::all(sources, keys, span) else {
        return Ok(None);
    };
    let docs: usize = parts.iter().map(|part| part.places.len()).sum();
    // The lists of all documents are read, also of those that go. A `WordRef` counts the parts in 16
    // bits.
    let can_merge = docs - keys.len() <= keys.len() / 2 && u16::try_from(parts.len()).is_ok();
    let knows_forms = |source: &Arc<MmapSegment>| source.meta.typed_words;
    if !can_merge || schema.typed_words_first && !sources.iter().all(knows_forms) {
        return Ok(None);
    }
    let texts = super::texts_of(sources);
    let read = |places| read_for_merge(&texts, dead, &keys[places]);
    let block_size = DOC_STORE_BLOCK_SIZE;
    // An older dictionary is taken over as it is, not learned again: blocks packed with it can then
    // be copied from their segments instead of being packed again (see `copied_block`).
    let have_older_dict = older_dict.is_some();
    let older_dict = older_dict.map(|d| OlderDict { path: d.path, is_enough: true });
    let (words, dict) = pool.join(
        || {
            let words: io::Result<Vec<_>> =
                parts.par_iter().map(|part| read_words(part.segment, schema)).collect();
            let (tables, metas): (Vec<_>, Vec<_>) = words?.into_iter().unzip();
            let spellings = Spellings::new(&parts, &tables);
            io::Result::Ok((tables, metas, spellings))
        },
        || learn_dict(keys.len(), read, index_dir, block_size, older_dict),
    );
    let (dict, names) = dict?;
    let (tables, metas, spellings) = match words {
        Ok(words) => words,
        Err(e) => {
            report(e);
            return Ok(None);
        }
    };
    // Of a word with more spellings than are kept, only the texts know all.
    let is_lost = |entry: &(u32, u32, (u32, u8, u16))| entry.2 .2 == u16::from(NOT_KEPT);
    if schema.typed_words_first && tables.iter().any(|t| t.surf_entries.iter().any(is_lost)) {
        return Ok(None);
    }
    let (in_lists, in_texts) = (AtomicU64::new(0), AtomicU64::new(0));
    let found = |metas: &Vec<TermMeta>| metas.iter().map(|_| AtomicU8::new(0)).collect();
    let found = metas.iter().map(found).collect();
    let lists = SegmentLists { parts, metas, found, spellings: &spellings, sum: &in_lists };
    // Value-separated merge: when nothing below needs the texts, retain the sources' blocks
    // and write only handles, filter columns and the lists. Anything it cannot do falls back
    // to packing the documents again, as before.
    let mut tables = tables;
    let mut lists = lists;
    match handle_merge(
        sources,
        keys,
        own,
        index_dir,
        schema,
        pool,
        threads,
        tables,
        lists,
        &names,
        block_size,
        have_older_dict,
        &spellings,
    )? {
        Ok(meta) => return Ok(Some(meta)),
        Err((back_tables, back_lists)) => {
            tables = back_tables;
            lists = back_lists;
        }
    }
    // Of each source segment, whether its blocks were packed with this segment's dictionary and
    // stored names, so a block that stays together can be copied from it as it is.
    let can_copy: Vec<bool> = sources
        .iter()
        .map(|source| {
            source.docstore_dict_bytes() == dict.as_slice()
                && source.docstore_idx.names.as_ref() == names.as_ref()
        })
        .collect();
    let dict = (!dict.is_empty()).then(|| PackDict::new(&dict));
    let pack = |&(start, end): &(usize, usize)| {
        // The compressed block to copy for each block of this range, when its documents stay
        // together from one segment that was packed with this segment's dictionary and names.
        let copies: Vec<Option<&[u8]>> = keys[start..end]
            .chunks(block_size)
            .map(|chunk| copied_block(chunk, sources, &can_copy, block_size))
            .collect();
        let mut packer =
            DocPacker::new(end - start, schema, dict.as_ref(), &names, own.is_none(), None);
        let mut lens = Vec::with_capacity(end - start);
        let mut sum = 0u64;
        let mut with_accents: KeyedSet<String> = KeyedSet::default();
        for (local, (place, doc)) in (start as u32..).zip(read(start..end)).enumerate() {
            let doc = doc?;
            if local % block_size == 0 {
                if let Some(Some(bytes)) = copies.get(local / block_size) {
                    packer.set_verbatim_block(bytes);
                }
            }
            let fields = [&*doc.title, &*doc.code, &*doc.body, &*doc.heading];
            if spellings.left.load(Ordering::Relaxed) > 0 {
                spellings.find_in(fields);
            }
            let mut field = 0;
            lens.push(fields.map(|text| {
                if text.is_empty() {
                    field += 1;
                    return 0;
                }
                let len = if text.is_ascii() {
                    let count = count_ascii_tokens(text);
                    for at in 0..count {
                        sum = sum.wrapping_add(checksum(place, at << 4 | field));
                    }
                    count.min(u32::from(u16::MAX)) as u16
                } else {
                    let mut len = 0u16;
                    Analyzer::tokenize_raw_lower_packed(text, |word, at, written| {
                        if let Some(written) = written.filter(|_| spellings.looks_for_accents) {
                            if !with_accents.contains(word) && has_accents(written, word) {
                                with_accents.insert(word.to_owned());
                            }
                        }
                        len = len.saturating_add(1);
                        sum = sum.wrapping_add(checksum(place, at << 2 | field));
                    });
                    len
                };
                field += 1;
                len
            }));
            packer.add(doc)?;
        }
        in_texts.fetch_add(sum, Ordering::Relaxed);
        spellings.with_accents.lock().extend(with_accents);
        Ok((packer.docs, lens))
    };
    let ranges = partition_count(keys.len(), threads, block_size);
    let packed: Vec<io::Result<(ChunkDocs, Vec<[u16; 4]>)>> =
        pool.install(|| ranges.par_iter().map(pack).collect());
    let (mut docs, mut lens) = (Vec::new(), Vec::with_capacity(keys.len()));
    for part in packed {
        let (of_part, of_lens) = part?;
        docs.push(of_part);
        lens.extend_from_slice(&of_lens);
    }
    let raw_bytes = keys.iter().map(|k| u64::from(k.raw_bytes)).sum();
    let lists = Lists::Segments(lists);
    let meta = write_segment(
        raw_bytes, pool, threads, docs, own, &lens, tables, lists, index_dir, schema,
    )?;
    // Also when a list leaves out places after the first 65,535 of a word in one document, as those of
    // an earlier version do.
    if in_lists.into_inner() != in_texts.into_inner() {
        report("they do not fit the texts");
        return Ok(None);
    }
    Ok(Some(meta))
}

/// A retained source segment (or one of a value-separated segment's retained files) that a
/// handle merge keeps for its blocks.
struct Ret {
    seg: usize,
    file: Option<usize>,
    doc_count: u32,
    block_size: usize,
    has_dict: bool,
}

fn retained_id(
    retained: &mut Vec<Ret>,
    ids: &mut std::collections::HashMap<(usize, Option<usize>), usize>,
    seg_at: usize,
    file: Option<usize>,
    seg: &MmapSegment,
) -> usize {
    if let Some(&id) = ids.get(&(seg_at, file)) {
        return id;
    }
    let (doc_count, block_size, has_dict) = match file {
        None => (seg.meta.doc_count, seg.docstore_block_size(), seg.docstore_dict_file.is_some()),
        Some(f) => {
            let r = &seg.handles.as_ref().unwrap().retained[f];
            (r.doc_count, r.block_size, r.dict_file.is_some())
        }
    };
    let id = retained.len();
    retained.push(Ret { seg: seg_at, file, doc_count, block_size, has_dict });
    ids.insert((seg_at, file), id);
    id
}

/// The filter columns of one document, from its segment's filter bitmaps.
type Scalar = (u32, u32, std::sync::Arc<str>, std::sync::Arc<str>);

/// Builds the merged segment without writing its documents again: the sources' blocks are
/// retained by hardlink, and `handles.bin` says where each document lives in them. The filter
/// columns come from the sources' blocks once, in order, and the field lengths from the word
/// lists, so no text is read a second time (unless the own-field columns cannot be trusted,
/// when they are read from the documents as a packing merge reads them). `Err` hands the
/// tables and lists back for the packing merge above, which is also where anything this
/// cannot do ends up: spellings only the texts can settle, or a fifth or more of the
/// documents gone (that merge is the garbage collection that rewrites the values and
/// releases the retained blocks).
#[expect(clippy::too_many_arguments, reason = "what to build, where and with what")]
fn handle_merge<'a>(
    sources: &[Arc<MmapSegment>],
    keys: &[MergeKey],
    own: Option<OwnValues<'_>>,
    index_dir: &Path,
    schema: &IndexSchema,
    pool: &rayon::ThreadPool,
    threads: usize,
    tables: Vec<WordTable>,
    lists: SegmentLists<'a>,
    names: &Arc<[u8]>,
    block_size: usize,
    have_older_dict: bool,
    spellings: &Spellings,
) -> io::Result<Result<SegmentMeta, (Vec<WordTable>, SegmentLists<'a>)>> {
    use std::collections::HashMap;
    use std::sync::Arc as StdArc;

    let back = |tables: Vec<WordTable>, lists: SegmentLists<'a>| Ok(Err((tables, lists)));
    let gone: usize =
        lists.parts.iter().map(|p| p.places.iter().filter(|&&place| place == GONE).count()).sum();
    let any_handles = sources.iter().any(|s| s.has_handles());
    let can_handle = have_older_dict
        && sources.iter().all(|s| s.docstore_block_size() == block_size)
        && !spellings.looks_for_accents
        && (gone == 0 || (gone * 5 < keys.len() + gone && !any_handles));
    if !can_handle || keys.is_empty() {
        return back(tables, lists);
    }
    // The retained file each document's handle will name: a source's own blocks, or, for a
    // source that is itself value-separated, the retained block its handle already names.
    let mut retained: Vec<Ret> = Vec::new();
    let mut ret_ids: HashMap<(usize, Option<usize>), usize> = HashMap::new();
    let mut ultimate: Vec<(u32, u32, u32)> = Vec::with_capacity(keys.len());
    for key in keys {
        let seg = &sources[key.source as usize];
        let (file, block, slot) = match seg.handle_of(key.doc as usize) {
            Some((f, b, s)) => {
                (retained_id(&mut retained, &mut ret_ids, key.source as usize, Some(f), seg), b, s)
            }
            None => (
                retained_id(&mut retained, &mut ret_ids, key.source as usize, None, seg),
                (key.doc as usize) / block_size,
                (key.doc as usize) % block_size,
            ),
        };
        ultimate.push((file as u32, block as u32, slot as u32));
    }
    if retained.len() > 1024 {
        return back(tables, lists);
    }
    let cleanup = |index_dir: &Path| {
        if let Ok(entries) = std::fs::read_dir(index_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if super::is_retained_file(&name.to_string_lossy()) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    };
    // The filter columns of every source document, from the sources' filter bitmaps: each
    // document is in exactly one bitmap per field, so this permutes them without decoding
    // any block. A segment whose bitmaps cannot be read packs its documents again instead.
    let mut scalars: Vec<Vec<Scalar>> = sources
        .iter()
        .map(|s| vec![(0, 0, StdArc::from(""), StdArc::from("")); s.meta.doc_count as usize])
        .collect();
    let mut interned: [HashMap<String, StdArc<str>>; 2] = [HashMap::new(), HashMap::new()];
    for (si, seg) in sources.iter().enumerate() {
        if scalars[si].is_empty() {
            continue;
        }
        if seg.check_roaring().is_err() {
            return back(tables, lists);
        }
        let maps = seg.roaring();
        let docs = scalars[si].len();
        let mut intern = |which: usize, text: &str| -> StdArc<str> {
            interned[which].entry(text.to_owned()).or_insert_with(|| StdArc::from(text)).clone()
        };
        for (value, bitmap) in &maps.tenants {
            for d in bitmap {
                if (d as usize) < docs {
                    scalars[si][d as usize].0 = *value;
                }
            }
        }
        for (value, bitmap) in &maps.years {
            if *value == 0 {
                continue;
            }
            for d in bitmap {
                if (d as usize) < docs {
                    scalars[si][d as usize].1 = *value;
                }
            }
        }
        for (which, map) in [(0, &maps.statuses), (1, &maps.categories)] {
            for (value, bitmap) in map {
                if value.is_empty() {
                    continue;
                }
                let arc = intern(which, value);
                for d in bitmap {
                    if (d as usize) < docs {
                        if which == 0 {
                            scalars[si][d as usize].2 = arc.clone();
                        } else {
                            scalars[si][d as usize].3 = arc.clone();
                        }
                    }
                }
            }
        }
    }
    // The field lengths of the merged documents, counted from their texts block by block in
    // source order: every block is unpacked once, unlike a packing merge's per-document reads.
    let lens: Vec<[u16; 4]> = {
        let mut lens = vec![[0u16; 4]; keys.len()];
        let mut failed = false;
        for part in &lists.parts {
            let seg = part.segment;
            let bs = seg.docstore_block_size();
            for block in 0..seg.docstore_block_count() {
                let docs = match seg.decode_stored_block(block, |_| true) {
                    Ok(docs) => docs,
                    Err(e) => {
                        report(e);
                        failed = true;
                        break;
                    }
                };
                for (slot, doc) in docs.iter().enumerate() {
                    let src_doc = (block * bs + slot) as u32;
                    if src_doc < part.first {
                        continue;
                    }
                    match part.places.get((src_doc - part.first) as usize) {
                        Some(&place) if place != GONE => {
                            let fields = [&*doc.title, &*doc.code, &*doc.body, &*doc.heading];
                            if spellings.left.load(Ordering::Relaxed) > 0 {
                                spellings.find_in(fields);
                            }
                            lens[place as usize] = fields.map(|text| {
                                if text.is_empty() {
                                    0
                                } else if text.is_ascii() {
                                    count_ascii_tokens(text).min(u32::from(u16::MAX)) as u16
                                } else {
                                    let mut n = 0u16;
                                    Analyzer::tokenize_raw_lower_packed(text, |_, _, _| {
                                        n = n.saturating_add(1);
                                    });
                                    n
                                }
                            });
                        }
                        _ => {}
                    }
                }
            }
            if failed {
                break;
            }
        }
        if failed {
            return back(tables, lists);
        }
        lens
    };
    if spellings.left.load(Ordering::Relaxed) > 0 {
        return back(tables, lists);
    }
    // Retain the blocks: hardlink first, so a stop here leaves the sources untouched and the
    // new directory (which no manifest names yet) holding only unreferenced links.
    let root = index_dir.parent().unwrap_or(index_dir);
    let mut linked = true;
    for (i, ret) in retained.iter().enumerate() {
        let dir = root.join(sources[ret.seg].name());
        let (bin, idx, dict) = match ret.file {
            None => (dir.join("docstore.bin"), dir.join("docstore.idx"), dir.join("docstore.dict")),
            Some(f) => (
                dir.join(format!("values.{f}.bin")),
                dir.join(format!("values.{f}.idx")),
                dir.join(format!("values.{f}.dict")),
            ),
        };
        let link = |from: &Path, to: &Path| -> io::Result<()> {
            std::fs::hard_link(from, to).or_else(|_| std::fs::copy(from, to).map(|_| ()))
        };
        linked &= link(&bin, &index_dir.join(format!("values.{i}.bin"))).is_ok();
        linked &= link(&idx, &index_dir.join(format!("values.{i}.idx"))).is_ok();
        if ret.has_dict {
            linked &= link(&dict, &index_dir.join(format!("values.{i}.dict"))).is_ok();
        }
        if !linked {
            break;
        }
    }
    if !linked {
        cleanup(index_dir);
        return back(tables, lists);
    }
    // The chunks: ids and filter columns in the new order, and an empty docstore whose index
    // still counts the blocks readers expect. When the sources' own-field columns are not to
    // be trusted, the own values are read from the documents instead, as a packing merge does.
    let ranges = partition_count(keys.len(), threads, block_size);
    let chunks: Vec<ChunkDocs> = match pool.install(|| {
        ranges
            .par_iter()
            .map(|&(start, end)| -> io::Result<ChunkDocs> {
                let reads_own = own.is_none() && !schema.fields.own.is_empty();
                let mut ch = ChunkDocs {
                    doc_ids: Vec::with_capacity(end - start),
                    docstore: PackedDocs::default(),
                    docstore_blocks: Vec::with_capacity((end - start).div_ceil(block_size)),
                    names: Arc::clone(names),
                    tenants: crate::keyed::KeyedMap::default(),
                    statuses: crate::keyed::KeyedMap::default(),
                    categories: crate::keyed::KeyedMap::default(),
                    years: crate::keyed::KeyedMap::default(),
                    own: reads_own.then(Box::default),
                };
                for (local, key) in keys[start..end].iter().enumerate() {
                    ch.doc_ids.push(sources[key.source as usize].external_id(key.doc));
                    let (tenant, year, status, category) =
                        &scalars[key.source as usize][key.doc as usize];
                    let local_doc = local as u32;
                    ch.tenants.entry(*tenant).or_default().push(local_doc);
                    let status: &str = status;
                    let category: &str = category;
                    for (text, map) in [(status, &mut ch.statuses), (category, &mut ch.categories)]
                    {
                        if let Some(v) = map.get_mut(text) {
                            v.push(local_doc);
                        } else if !text.is_empty() {
                            map.insert(text.to_owned(), vec![local_doc]);
                        }
                    }
                    if *year > 0 {
                        ch.years.entry(*year).or_default().push(local_doc);
                    }
                    if let Some(own) = &mut ch.own {
                        let doc = sources[key.source as usize].get_doc_by_internal_id(key.doc)?;
                        let doc = super::DocInputBorrowed::from_doc(&doc);
                        let extra = doc.extra.json();
                        own.push(
                            schema,
                            [&doc.title, &doc.code, &doc.body, &doc.heading],
                            &crate::own::Extras::read(&extra),
                        )?;
                    }
                    if (local + 1) % block_size == 0 || local + 1 == end - start {
                        ch.docstore_blocks.push((0, 0));
                    }
                }
                Ok(ch)
            })
            .collect::<io::Result<Vec<_>>>()
    }) {
        Ok(chunks) => chunks,
        Err(e) => {
            report(e);
            cleanup(index_dir);
            return back(tables, lists);
        }
    };
    // `handles.bin`, packed at the widths these retained files need.
    let max_blocks = retained
        .iter()
        .map(|r| (r.doc_count as usize).div_ceil(r.block_size.max(1)))
        .max()
        .unwrap_or(1);
    let (file_bits, block_bits, slot_bits) = (
        super::bits_for(retained.len() as u64),
        super::bits_for(max_blocks as u64),
        super::bits_for(block_size as u64),
    );
    let total_bits = file_bits + block_bits + slot_bits;
    let mut out: Vec<u8> =
        Vec::with_capacity(24 + 12 * retained.len() + keys.len() * total_bits as usize / 8 + 8);
    out.extend_from_slice(super::HANDLES_MAGIC);
    for w in [retained.len() as u32, file_bits, block_bits, slot_bits, keys.len() as u32] {
        out.extend_from_slice(&w.to_le_bytes());
    }
    for r in &retained {
        out.extend_from_slice(&r.doc_count.to_le_bytes());
        out.extend_from_slice(&(r.block_size as u32).to_le_bytes());
        out.extend_from_slice(&u32::from(r.has_dict).to_le_bytes());
    }
    let (mut acc, mut nbits) = (0u64, 0u32);
    for &(f, b, s) in &ultimate {
        let v =
            u64::from(s) | (u64::from(b) << slot_bits) | (u64::from(f) << (slot_bits + block_bits));
        acc |= v << nbits;
        nbits += total_bits;
        while nbits >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            nbits -= 8;
        }
    }
    if nbits > 0 {
        out.push(acc as u8);
    }
    if std::fs::write(index_dir.join(super::HANDLES_FILE), &out).is_err() {
        cleanup(index_dir);
        return back(tables, lists);
    }
    super::sync_one_file(&index_dir.join(super::HANDLES_FILE))?;
    let raw_bytes = keys.iter().map(|k| u64::from(k.raw_bytes)).sum();
    let meta = write_segment(
        raw_bytes,
        pool,
        threads,
        chunks,
        own,
        &lens,
        tables,
        Lists::Segments(lists),
        index_dir,
        schema,
    )?;
    Ok(Ok(meta))
}

/// The compressed block of `chunk` in its source segment, when the chunk is a whole block there:
/// a full block of one segment's documents, in their order, with none left out, from a segment
/// packed with this segment's dictionary and stored names (`can_copy`). `None` when the block is
/// packed again instead of copied.
fn copied_block<'s>(
    chunk: &[MergeKey],
    sources: &'s [Arc<MmapSegment>],
    can_copy: &[bool],
    block_size: usize,
) -> Option<&'s [u8]> {
    let first = chunk.first()?;
    if chunk.len() != block_size || first.doc as usize % block_size != 0 {
        return None;
    }
    let source = sources.get(first.source as usize)?;
    if !can_copy[first.source as usize] || source.docstore_block_size() != block_size {
        return None;
    }
    let stays_together = chunk
        .iter()
        .enumerate()
        .all(|(i, key)| key.source == first.source && key.doc == first.doc + i as u32);
    if !stays_together {
        return None;
    }
    let packed = source.packed_block(first.doc as usize / block_size)?;
    // Blocks packed one by one have their own framing and checksums; pack those again.
    OneByOne::of(packed, Some(block_size)).is_none().then_some(packed)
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
    crate::log!(
        "talonsearch: merging from the texts of the documents, not from the word lists: {why}"
    );
}

/// The documents of a source in the `span` of a new segment.
struct Part<'a> {
    segment: &'a MmapSegment,
    /// The first of them, and the new place of each.
    first: u32,
    places: Vec<u32>,
}

impl<'a> Part<'a> {
    /// `None` when the order of a source would change.
    fn all(
        sources: &'a [Arc<MmapSegment>],
        keys: &[MergeKey],
        span: Range<(usize, u32)>,
    ) -> Option<Vec<Self>> {
        let part = |(at, segment): (usize, &'a Arc<MmapSegment>)| {
            let first = if at == span.start.0 { span.start.1 } else { 0 };
            let end = if at == span.end.0 { span.end.1 } else { segment.meta.doc_count };
            Self { segment, first, places: vec![GONE; end.saturating_sub(first) as usize] }
        };
        let some = sources.iter().enumerate().take(span.end.0 + 1).skip(span.start.0);
        let mut parts: Vec<_> = some.map(part).collect();
        let mut next: Vec<_> = parts.iter().map(|part| part.first).collect();
        for (new, key) in keys.iter().enumerate() {
            let at = key.source as usize - span.start.0;
            if key.doc < next[at] {
                return None;
            }
            next[at] = key.doc + 1;
            let part = &mut parts[at];
            part.places[(key.doc - part.first) as usize] = new as u32;
        }
        parts.retain(|part| !part.places.is_empty());
        Some(parts)
    }

    /// Whether no document of the source is left out.
    fn has_all(&self) -> bool {
        self.places.len() == self.segment.meta.doc_count as usize && !self.places.contains(&GONE)
    }
}

/// The words of a segment, and where their lists are.
fn read_words(
    source: &MmapSegment,
    schema: &IndexSchema,
) -> io::Result<(WordTable, Vec<TermMeta>)> {
    let add = |bytes: &mut Vec<u8>, word: &[u8]| {
        let start = bytes.len() as u32;
        bytes.extend_from_slice(word);
        (start, bytes.len() as u32)
    };
    let read_terms = || {
        let (mut bytes, mut spans, mut metas) = (Vec::new(), Vec::new(), Vec::new());
        source.dict().for_each_chunk(|terms, of_terms| {
            terms.for_each_bytes_in_blocks(0, usize::MAX, 0, usize::MAX, |_, word| {
                let (start, end) = add(&mut bytes, word);
                spans.push((start, end, ()));
            });
            metas.extend_from_slice(of_terms);
        })?;
        io::Result::Ok((bytes, spans, metas))
    };
    let read_spellings = || {
        let (mut bytes, mut entries) = (Vec::new(), Vec::new());
        source.infix().for_each(|word, spelling, form| {
            let (start, end) = add(&mut bytes, word);
            entries.push((start, end, (spelling.term(), spelling.marks(), form.into())));
        })?;
        io::Result::Ok((bytes, entries))
    };
    let (terms, spellings) = rayon::join(read_terms, read_spellings);
    let ((term_bytes, term_spans, metas), (surf_bytes, surf_entries)) = (terms?, spellings?);
    let forms = FormsOfTerms::default();
    let mut words = WordTable { term_bytes, term_spans, surf_bytes, surf_entries, forms };
    if schema.typed_words_first {
        words.find_forms();
    }
    Ok((words, metas))
}

/// The lists of the segments that are merged.
pub(super) struct SegmentLists<'a> {
    parts: Vec<Part<'a>>,
    /// For each part, where the list of each word is, and what it says of the documents that stay.
    metas: Vec<Vec<TermMeta>>,
    found: Vec<Vec<AtomicU8>>,
    spellings: &'a Spellings,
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
    /// The number of the block after this one.
    next_block: u32,
    /// The term, which of the words that are read it is, and what is known of it.
    term: u32,
    from: usize,
    found: u8,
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
            next_block: 0,
            term: 0,
            from: 0,
            found: 0,
        }
    }
}

impl ListReader {
    /// Begins a list, before its first block.
    fn begin(&mut self, meta: TermMeta) {
        (self.len, self.slot, self.last_doc, self.is_first) = (0, 0, 0, true);
        self.next_block = 0;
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

    /// Unpacks the next block, unless all its documents are before `first`.
    fn next_block(&mut self, source: &MmapSegment, first: u32) -> bool {
        if self.blocks == 0 {
            return false;
        }
        self.blocks -= 1;
        self.next_block += 1;
        self.slot = 0;
        if self.single.is_some() {
            self.len = 1;
            return true;
        }
        let block = &source.postings.raw()[self.at..];
        let header = BlockHeader::read_from(block, self.last_doc, self.is_first);
        let payload = &block[header.header_bytes()..];
        self.len = 0;
        if header.last_doc >= first {
            decode_block_docs(BitPacker4x::new(), &header, payload, &mut self.docs);
            self.len = header.count();
            prepare_checked_positions(
                &source.positions,
                self.positions_at,
                header.pos_byte_len,
                self.len,
                &mut self.positions,
            );
        }
        self.at += header.total_bytes(payload);
        self.positions_at += header.pos_payload_len() as u64;
        (self.last_doc, self.is_first) = (header.last_doc, false);
        true
    }

    /// Goes on from `slot` to a document that stays, and gives its new place, or `GONE` at the end.
    fn find(&mut self, part: &Part<'_>) -> u32 {
        loop {
            while self.slot < self.len {
                let doc = self.docs[self.slot];
                if doc >= part.first {
                    match part.places.get((doc - part.first) as usize) {
                        Some(&GONE) => {}
                        Some(&place) => return place,
                        None => return GONE,
                    }
                }
                self.slot += 1;
            }
            if !self.next_block(part.segment, part.first) {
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
            let file = source.positions.raw();
            extract_doc_positions(BitPacker4x::new(), file, &mut self.positions, self.slot, out);
        }
    }
}

/// How many of the positions are in each field.
fn count_fields(positions: &[u32]) -> [u32; 4] {
    let mut counts = [0; 4];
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
    /// The lists of the spellings of a word in a chunk but the longest, the place of each among all
    /// spellings, and the positions in a document of theirs.
    pub(super) together: ListsTogether,
    pub(super) places: Vec<u16>,
    pub(super) of_others: Vec<u32>,
    /// A list that is in pieces, put together.
    pub(super) list: Vec<u8>,
    sum: u64,
}

impl SegmentLists<'_> {
    /// As `Lists::finish`.
    pub(super) fn finish(&self, room: &MergeRoom) {
        self.sum.fetch_add(room.sum, Ordering::Relaxed);
    }

    /// How many documents a word has in a source.
    pub(super) fn docs_of(&self, w: WordRef) -> usize {
        self.metas[usize::from(w.chunk)][w.at as usize].df as usize
    }

    /// What is known of a spelling, or `None` when no document that stays has it. To ask once all lists
    /// and texts were read.
    pub(super) fn marks(&self, tables: &[WordTable], w: WordRef) -> Option<u8> {
        let (part, at) = (usize::from(w.chunk), w.at as usize);
        let (_, _, (term, marks, _)) = tables[part].surf_entries[at];
        let Some(places) = &self.spellings.of_parts[part] else {
            return Some(marks);
        };
        let found = match places[at] {
            ONLY => &self.found[part][term as usize],
            id => &self.spellings.found[id as usize],
        };
        let found = found.load(Ordering::Relaxed);
        let in_title = if found & IN_TITLE != 0 { IN_TITLE_CODE } else { 0 };
        let in_heading = if found & IN_HEADING_FOUND != 0 { IN_HEADING } else { 0 };
        let has_accents = || {
            let word = std::str::from_utf8(tables[part].surf_bytes(at)).unwrap_or_default();
            marks & HAS_ACCENTS != 0 && self.spellings.with_accents.lock().contains(word)
        };
        (found != 0).then(|| in_title | in_heading | if has_accents() { HAS_ACCENTS } else { 0 })
    }

    /// As `Lists::read`.
    #[inline]
    pub(super) fn read<const HAS_FORMS: bool>(
        &self,
        tables: &[WordTable],
        of_term: &[WordRef],
        room: &mut MergeRoom,
        forms: Option<(&WordForms<'_>, &mut [NewForms; 2])>,
        mut each: impl FnMut(u32, Counts, &[u32]),
    ) {
        let mut forms = forms.filter(|_| HAS_FORMS);
        room.readers.resize_with(self.parts.len(), ListReader::default);
        room.next.clear();
        // Of each reader the spellings, if the word has several in its source, and whether the first of
        // them is the usual one in the new segment.
        let mut forms_of: Vec<(Option<FormsOfList<'_>>, bool)> = Vec::new();
        let mut of_doc = Vec::new();
        for (from, w) in of_term.iter().enumerate() {
            let source = usize::from(w.chunk);
            let reader = &mut room.readers[source];
            let meta = self.metas[source][w.at as usize];
            if !meta.is_pulsed() {
                let file = &self.parts[source].segment.postings;
                // Checked here for all blocks, which `next_block` reads one by one.
                file.slice(meta.postings_offset as usize, meta.postings_len() as usize);
            }
            reader.begin(meta);
            (reader.term, reader.from, reader.found) = (w.at, from, 0);
            let place = reader.find(&self.parts[source]);
            if place != GONE {
                room.next.push((place, source));
            }
            if let Some((words, _)) = &forms {
                let has_numbers = tables[source].has_numbers(w.at);
                let postings = &self.parts[source].segment.postings;
                let of_list =
                    (has_numbers && !meta.is_pulsed()).then(|| FormsOfList::new(postings, meta));
                forms_of.push((of_list, words.is_usual(from, has_numbers.into())));
            }
        }
        while let Some(first) = (0..room.next.len()).min_by_key(|&at| room.next[at].0) {
            let (mut place, source) = room.next.swap_remove(first);
            // Up to here no other source has the next document.
            let until = room.next.iter().map(|&(place, _)| place).min().unwrap_or(GONE);
            let (reader, part) = (&mut room.readers[source], &self.parts[source]);
            loop {
                reader.read_positions(part.segment, &mut room.positions);
                for &position in &room.positions {
                    room.sum = room.sum.wrapping_add(checksum(place, position));
                }
                let [title, code, body, heading] = count_fields(&room.positions);
                reader.found |= if title | code != 0 { IS_THERE | IN_TITLE } else { IS_THERE };
                if heading != 0 {
                    reader.found |= IN_HEADING_FOUND;
                }
                if let Some((words, lists)) = &mut forms {
                    let from = reader.from;
                    let (of_list, first_is_usual) = &mut forms_of[from];
                    let (block, slot) = (reader.next_block - 1, reader.slot);
                    let has_first = of_list.as_mut().is_none_or(|list| list.is_usual(block, slot));
                    let lists = &mut lists[..=usize::from(title != 0)];
                    if has_first && *first_is_usual {
                        lists.iter_mut().for_each(NewForms::push_usual);
                    } else {
                        of_doc.clear();
                        of_doc.push(0);
                        if let Some(list) = of_list {
                            list.of(slot, &mut of_doc);
                        }
                        for list in lists {
                            list.push(words.of(from, &of_doc));
                        }
                    }
                }
                each(place, Counts { title, code, body, heading }, &room.positions);
                reader.slot += 1;
                place = reader.find(part);
                if place >= until {
                    break;
                }
            }
            if place == GONE {
                self.found[source][reader.term as usize].store(reader.found, Ordering::Relaxed);
            } else {
                room.next.push((place, source));
            }
        }
    }
}

/// The word is in a document that stays.
const IS_THERE: u8 = 1;
/// The same, in a title or code.
const IN_TITLE: u8 = 2;
/// The same, in a heading.
const IN_HEADING_FOUND: u8 = 4;

/// Stands for a spelling that is the only one of its term in a source.
const ONLY: u32 = u32::MAX;

/// The spellings of the sources that have documents that are left out, or in other new segments.
/// Each stays only if a document of this one has it. For the only spelling of a term, the list of
/// the term says that. The others are looked for in the texts.
struct Spellings {
    words: ArenaStrMap<()>,
    /// For each part, the place in `words` of each spelling, or `ONLY`. `None` when all stay.
    of_parts: Vec<Option<Vec<u32>>>,
    /// What the texts say of each, and what the sources say that can still be true.
    found: Vec<AtomicU8>,
    wanted: Vec<u8>,
    /// How many of them still have to be looked for in the documents.
    left: AtomicUsize,
    /// Whether a source of which only some documents stay has words with accents, and those that the
    /// texts have so.
    looks_for_accents: bool,
    with_accents: Mutex<KeyedSet<String>>,
}

impl Spellings {
    fn new(parts: &[Part<'_>], tables: &[WordTable]) -> Self {
        let (mut words, mut wanted) = (ArenaStrMap::with_capacity(64), Vec::new());
        let mut looks_for_accents = false;
        let mut of_part = |(part, table): (&Part<'_>, &WordTable)| {
            if part.has_all() {
                return None;
            }
            let mut counts = vec![0u8; table.term_spans.len()];
            for (_, _, (term, ..)) in &table.surf_entries {
                counts[*term as usize] = counts[*term as usize].saturating_add(1);
            }
            let place = |(at, &(_, _, (term, marks, _)))| {
                looks_for_accents |= marks & HAS_ACCENTS != 0;
                if counts[term as usize] == 1 {
                    return ONLY;
                }
                let word = std::str::from_utf8(table.surf_bytes(at)).unwrap_or_default();
                let id = words.get_idx(word).unwrap_or_else(|| {
                    wanted.push(IS_THERE);
                    words.insert(word, ())
                });
                wanted[id] |= if marks & IN_TITLE_CODE != 0 { IN_TITLE } else { 0 }
                    | if marks & IN_HEADING != 0 { IN_HEADING_FOUND } else { 0 };
                id as u32
            };
            Some(table.surf_entries.iter().enumerate().map::<u32, _>(place).collect())
        };
        let of_parts = parts.iter().zip(tables).map(&mut of_part).collect();
        let found = wanted.iter().map(|_| AtomicU8::new(0)).collect();
        let left = AtomicUsize::new(wanted.len());
        let with_accents = Mutex::default();
        Self { words, of_parts, found, wanted, left, looks_for_accents, with_accents }
    }

    /// Notes the spellings that are in the title, code, body and heading of a document that stays.
    fn find_in(&self, fields: [&str; 4]) {
        for (field, bits) in fields.into_iter().zip([
            IS_THERE | IN_TITLE,
            IS_THERE | IN_TITLE,
            IS_THERE,
            IS_THERE | IN_HEADING_FOUND,
        ]) {
            if field.is_empty() {
                continue;
            }
            Analyzer::tokenize_raw_lower(field, |word, _, _| {
                let Some(id) = self.words.get_idx(word) else {
                    return;
                };
                let new = bits & self.wanted[id];
                if self.found[id].load(Ordering::Relaxed) & new == new {
                    return;
                }
                let before = self.found[id].fetch_or(new, Ordering::Relaxed);
                if before != self.wanted[id] && before | new == self.wanted[id] {
                    self.left.fetch_sub(1, Ordering::Relaxed);
                }
            });
        }
    }
}

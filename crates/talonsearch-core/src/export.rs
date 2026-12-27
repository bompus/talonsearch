//! Gets the documents out of an index, also of one whose words this version cannot search.

use crate::analyzer::WORD_RULES;
use crate::memtable::{read_logged, read_wal, Logged};
use crate::segment::{is_of_later_version, StoredSegment};
use crate::shm::ShmReader;
use crate::{load_tombstone_file, Access, DocInput, DocMapper, EngineCore, IndexSchema};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::io::{self, ErrorKind, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::Arc;

/// How many packed bytes, blocks or documents one thread takes at once.
const PIECE_BYTES: usize = 256 * 1024;
const PIECE_BLOCKS: usize = 256;
const PIECE_DOCS: usize = 1024;

/// The documents of an index at one moment, of this format or an older one. It writes nothing, and a
/// program can go on writing to the index.
///
/// ```no_run
/// use std::path::Path;
/// use talonsearch_core::{StoredDocs, TalonEngine};
///
/// let old = StoredDocs::open(Path::new("./old"))?;
/// assert!(old.problems().is_empty());
/// let new = TalonEngine::create_empty(Path::new("./new"), old.schema().clone())?;
/// let mut batch = Vec::new();
/// old.each(|doc| {
///     batch.push(doc?);
///     if batch.len() == 10_000 {
///         new.upsert_batch_live(std::mem::take(&mut batch))?;
///     }
///     Ok(())
/// })?;
/// new.upsert_batch_live(batch)?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct StoredDocs {
    schema: IndexSchema,
    mapper: Arc<DocMapper>,
    /// With the documents that were deleted or written again.
    segments: Vec<(StoredSegment, RoaringBitmap)>,
    /// Those that are only in the log.
    logged: Vec<DocInput>,
    problems: Vec<String>,
}

impl std::fmt::Debug for StoredDocs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredDocs").field("len", &self.len()).finish_non_exhaustive()
    }
}

/// Some blocks of a segment, or some documents of the log.
enum Piece<'a> {
    Blocks(&'a StoredSegment, &'a RoaringBitmap, std::ops::Range<usize>),
    Logged(&'a [DocInput]),
}

impl StoredDocs {
    /// Fails when there is no index in `root_dir`, or one of a later version. A damaged part of it is
    /// one of the `problems`.
    pub fn open(root_dir: &Path) -> io::Result<Self> {
        if !root_dir.join("manifest.json").exists() {
            let why = format!("there is no index in '{}'", root_dir.display());
            return Err(io::Error::new(ErrorKind::NotFound, why));
        }
        let schema = EngineCore::read_schema(root_dir)?;
        // A copy of an index can lack it. Then no program has the index open for writing.
        let shm = ShmReader::open(&root_dir.join("state.shm")).ok();
        let (segments, logged, problems) = EngineCore::until_one_moment(|| {
            let Some(shm) = &shm else {
                let (generation, loaded) = Self::load(root_dir, Access::Write)?;
                let now = EngineCore::read_manifest(root_dir)?.generation;
                return Ok((now == generation).then_some(loaded));
            };
            let loaded = EngineCore::load_at_one_moment(root_dir, shm, |access| {
                Self::load(root_dir, access)
            })?;
            Ok(loaded.map(|(_, loaded)| loaded))
        })?;
        let mapper = Arc::new(DocMapper::new(&schema));
        Ok(Self { schema, mapper, segments, logged, problems })
    }

    #[expect(clippy::type_complexity, reason = "the fields of `Self`, for one caller")]
    fn load(
        root_dir: &Path,
        access: Access,
    ) -> io::Result<(u64, (Vec<(StoredSegment, RoaringBitmap)>, Vec<DocInput>, Vec<String>))> {
        let manifest = EngineCore::read_manifest(root_dir)?;
        let (mut segments, mut problems) = (Vec::new(), Vec::new());
        for entry in &manifest.segments {
            let name = &entry.name;
            let segment = match StoredSegment::open(&root_dir.join(name)) {
                Ok(segment) => segment,
                Err(e) if is_of_later_version(&root_dir.join(name)) => return Err(e),
                Err(e) => {
                    problems.push(format!("no document of {name} can be read: {e}"));
                    continue;
                }
            };
            let dead = load_tombstone_file(root_dir, entry.tombstone_file.as_deref());
            segments.push((segment, dead.unwrap_or_else(|e| {
                problems.push(format!(
                    "the list of deleted documents of {name} cannot be read: {e}; so documents are here that were deleted, or before their newer version"
                ));
                RoaringBitmap::new()
            })));
        }
        let end = EngineCore::wal_end(root_dir, manifest.generation, access);
        let raw = read_wal(&root_dir.join("l0.wal"), 0, end)?;
        let sure = match access {
            Access::Read(generation, offset) if generation == manifest.generation => offset,
            _ => 0,
        };
        let Logged { docs, problems: more } = read_logged(&raw, sure);
        problems.extend(more);
        for (segment, dead) in &mut segments {
            dead.extend(docs.keys().filter_map(|&id| segment.find_internal_id_by_ext_id(id)));
        }
        let mut logged: Vec<DocInput> = docs.into_values().flatten().collect();
        logged.sort_unstable_by_key(|doc| doc.id);
        Ok((manifest.generation, (segments, logged, problems)))
    }

    /// The settings that the index was made with.
    pub const fn schema(&self) -> &IndexSchema {
        &self.schema
    }

    /// Whether the index has an earlier format, so that this version can search it only once it is built
    /// again.
    pub fn is_outdated(&self) -> bool {
        self.segments.iter().any(|(segment, _)| segment.meta.word_rules < WORD_RULES)
    }

    /// How many documents there are, with those that turn out to be damaged.
    pub fn len(&self) -> usize {
        let live = |(segment, dead): &(StoredSegment, RoaringBitmap)| {
            segment.meta.doc_count as usize - dead.len() as usize
        };
        self.segments.iter().map(live).sum::<usize>() + self.logged.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What is missing, or can be wrong, beside the documents for which `each` gives an error.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// Hands over every document, or an error that names one which cannot be read. Ends with the first
    /// error of `take`. The files have no checksums, so a single wrong byte can also change a letter
    /// without an error. A backup has them.
    pub fn each(
        &self,
        mut take: impl FnMut(io::Result<DocInput>) -> io::Result<()>,
    ) -> io::Result<()> {
        self.each_piece(|docs| docs, |docs| docs.into_iter().try_for_each(&mut take))
    }

    /// Writes every document as a line of JSON, with the caller's field names, from which an index with
    /// the same settings gets the same documents. `problem` gets the errors of `each`, and one for each
    /// document that is written but contradicts the settings, so that another one is read from its line.
    /// Only a program that makes a `DocInput` by itself can have written such a document. Returns how many
    /// lines it wrote.
    pub fn write_jsonl(
        &self,
        out: &mut dyn Write,
        mut problem: impl FnMut(io::Error),
    ) -> io::Result<u64> {
        let mut written = 0;
        let to_lines = |docs: Vec<io::Result<DocInput>>| {
            let (mut lines, mut count, mut errors) = (Vec::new(), 0, Vec::new());
            for doc in docs {
                match doc.and_then(|doc| self.write_line(&doc, &mut lines)) {
                    Ok(as_it_is) => {
                        count += 1;
                        errors.extend(as_it_is.err());
                    }
                    Err(e) => errors.push(e),
                }
            }
            (lines, count, errors)
        };
        self.each_piece(to_lines, |(lines, count, errors)| {
            errors.into_iter().for_each(&mut problem);
            written += count;
            out.write_all(&lines)
        })?;
        Ok(written)
    }

    /// Adds the line, and gives an error inside when it does not make the same document.
    fn write_line(&self, doc: &DocInput, out: &mut Vec<u8>) -> io::Result<io::Result<()>> {
        let invalid = |why: String| io::Error::new(ErrorKind::InvalidData, why);
        let id = || if doc.key.is_empty() { doc.id.to_string() } else { format!("{:?}", doc.key) };
        let mut as_it_is = Ok(());
        if self.mapper.is_plain() {
            serde_json::to_writer(&mut *out, doc)?;
        } else {
            let (fields, is_same) = self.mapper.export_doc(doc).map_err(|e| {
                invalid(format!("the stored fields of document {} cannot be read: {e}", id()))
            })?;
            serde_json::to_writer(&mut *out, &fields)?;
            if !is_same {
                as_it_is = Err(invalid(format!(
                    "document {} is written, but its texts contradict the settings of the index, so the same one cannot be made from it",
                    id()
                )));
            }
        }
        out.push(b'\n');
        Ok(as_it_is)
    }

    /// Reads the documents on all threads, a few pieces for each at once, and hands over what `map` makes
    /// of each piece in the order of the index. Later versions of a document come last.
    fn each_piece<T: Send>(
        &self,
        map: impl Fn(Vec<io::Result<DocInput>>) -> T + Sync,
        mut take: impl FnMut(T) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut pieces = self.pieces().peekable();
        while pieces.peek().is_some() {
            let wave: Vec<Piece<'_>> =
                pieces.by_ref().take(2 * rayon::current_num_threads()).collect();
            let done: Vec<T> = wave.par_iter().map(|piece| map(self.read(piece))).collect();
            done.into_iter().try_for_each(&mut take)?;
        }
        Ok(())
    }

    fn pieces(&self) -> impl Iterator<Item = Piece<'_>> {
        let stored = self.segments.iter().flat_map(|(segment, dead)| {
            let docs = segment.meta.doc_count as usize;
            let blocks = docs.div_ceil(segment.docstore_block_size());
            let mut from = 0;
            std::iter::from_fn(move || {
                let start = from;
                let mut bytes = 0;
                while from < blocks && from - start < PIECE_BLOCKS && bytes < PIECE_BYTES {
                    bytes += segment.packed_block(from).map_or(0, <[u8]>::len);
                    from += 1;
                }
                (start < from).then_some(Piece::Blocks(segment, dead, start..from))
            })
        });
        stored.chain(self.logged.chunks(PIECE_DOCS).map(Piece::Logged))
    }

    fn read(&self, piece: &Piece<'_>) -> Vec<io::Result<DocInput>> {
        let (segment, dead, blocks) = match piece {
            Piece::Blocks(segment, dead, blocks) => (segment, dead, blocks.clone()),
            Piece::Logged(docs) => return docs.iter().cloned().map(Ok).collect(),
        };
        let size = segment.docstore_block_size();
        let mut out = Vec::new();
        for block in blocks {
            let first = (block * size) as u32;
            let docs = first..(first + size as u32).min(segment.meta.doc_count);
            let live: Vec<u32> = docs.filter(|&doc| !dead.contains(doc)).collect();
            if live.is_empty() {
                continue;
            }
            // Damage can end in a panic, as zstd does not notice all of it.
            let read = catch_unwind(AssertUnwindSafe(|| {
                segment.decode_stored_block(block, |slot| !dead.contains(first + slot as u32))
            }));
            if let Ok(Ok(docs)) = read {
                if docs.len() == live.len() && docs.iter().all(|doc| self.is_whole(doc)) {
                    out.extend(docs.into_iter().map(Ok));
                    continue;
                }
            }
            out.extend(live.into_iter().map(|doc| self.read_one(segment, doc)));
        }
        out
    }

    /// The document, or an error that names it.
    fn read_one(&self, segment: &StoredSegment, doc: u32) -> io::Result<DocInput> {
        let read = catch_unwind(AssertUnwindSafe(|| segment.get_doc_by_internal_id(doc)));
        if let Ok(Ok(found)) = read {
            if self.is_whole(&found) {
                return Ok(found);
            }
        }
        let id = segment.external_id(doc);
        let what = if self.mapper.has_string_ids() {
            // The text of the ID is in the same place. What is left is its hash.
            format!("a document whose ID is lost too, with the XXH64 {id:016x},")
        } else {
            format!("document {id}")
        };
        let (name, block) = (segment.name(), doc as usize / segment.docstore_block_size());
        Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("{what} cannot be read: block {block} of {name}/docstore.bin is damaged"),
        ))
    }

    /// Whether the ID in the text is the one that the segment has for it, and the fields are JSON.
    fn is_whole(&self, doc: &DocInput) -> bool {
        (!self.mapper.has_string_ids() || crate::mapping::xxh64(doc.key.as_bytes()) == doc.id)
            && (doc.extra.is_empty()
                || serde_json::from_str::<serde::de::IgnoredAny>(&doc.extra).is_ok())
    }
}

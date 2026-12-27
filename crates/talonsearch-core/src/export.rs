//! Gets the documents out of an index, also of one whose words this version cannot search.

use crate::analyzer::WORD_RULES;
use crate::memtable::{read_logged, read_wal, Logged};
use crate::segment::{is_of_later_version, StoredSegment};
use crate::shm::ShmReader;
use crate::{load_tombstone_file, Access, DocInput, DocMapper, EngineCore, IndexSchema};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::io::{self, ErrorKind, Write};
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::Arc;

/// How many bytes of documents one thread takes at once, and all together. They need a few times that, as
/// text and as lines. More only for a document that is larger by itself.
const PIECE_BYTES: usize = 1 << 20;
const WAVE_BYTES: usize = 32 << 20;
/// Of documents without texts, so many.
const PIECE_DOCS: usize = 8192;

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

/// Documents that one thread reads.
enum Piece<'a> {
    /// By their numbers in the segment. Each block is in one piece, unless its documents are packed one by
    /// one.
    Stored(&'a StoredSegment, &'a RoaringBitmap, Range<u32>),
    Logged(&'a [DocInput]),
}

/// Joins documents that follow each other, which come with their sizes, into ranges for one piece each.
fn in_pieces(
    docs: impl Iterator<Item = (Range<u32>, usize)>,
) -> impl Iterator<Item = (Range<u32>, usize)> {
    let mut docs = docs.peekable();
    std::iter::from_fn(move || {
        let (mut piece, mut bytes) = docs.next()?;
        while let Some((next, more)) = docs.next_if(|(next, more)| {
            bytes + more <= PIECE_BYTES && (next.end - piece.start) as usize <= PIECE_DOCS
        }) {
            piece.end = next.end;
            bytes += more;
        }
        Some((piece, bytes))
    })
}

impl StoredDocs {
    /// Fails when there is no index in `root_dir`, or one of a later version. A damaged part of it is
    /// one of the `problems`. A copy without `state.shm` does not say how long its log was, so one that was
    /// cut off just between two writes looks whole.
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
            Access::Read(generation, offset) if generation == manifest.generation => Some(offset),
            _ => None,
        };
        let Logged { docs, problems: more } = read_logged(&raw, sure);
        problems.extend(more);
        // With that number, `read_logged` knows.
        if sure.is_none() && !root_dir.join("l0.wal").exists() {
            problems.push("there is no l0.wal, which every index has; if it had documents, they are missing here, or are the version before".to_owned());
        }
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
            let (mut wave, mut bytes) = (Vec::new(), 0);
            while let Some((piece, more)) =
                pieces.next_if(|(_, more)| wave.is_empty() || bytes + more <= WAVE_BYTES)
            {
                wave.push(piece);
                bytes += more;
            }
            let done: Vec<T> = wave.par_iter().map(|piece| map(self.read(piece))).collect();
            done.into_iter().try_for_each(&mut take)?;
        }
        Ok(())
    }

    /// With the bytes of each.
    fn pieces(&self) -> impl Iterator<Item = (Piece<'_>, usize)> {
        let stored = self.segments.iter().flat_map(|(segment, dead)| {
            let size = segment.docstore_block_size();
            let blocks = 0..(segment.meta.doc_count as usize).div_ceil(size);
            let docs = blocks.flat_map(move |block| {
                let at = move |slot: usize| (block * size + slot) as u32;
                let sizes = segment.unpacked_sizes(block).into_iter();
                sizes.map(move |(slots, bytes)| (at(slots.start)..at(slots.end), bytes))
            });
            in_pieces(docs).map(move |(docs, bytes)| (Piece::Stored(segment, dead, docs), bytes))
        });
        let bytes =
            |doc: &DocInput| doc.title.len() + doc.code.len() + doc.body.len() + doc.extra.len();
        let logged = self.logged.iter().zip(0..).map(move |(doc, at)| (at..at + 1, bytes(doc)));
        stored.chain(in_pieces(logged).map(|(docs, bytes)| {
            (Piece::Logged(&self.logged[docs.start as usize..docs.end as usize]), bytes)
        }))
    }

    fn read(&self, piece: &Piece<'_>) -> Vec<io::Result<DocInput>> {
        let (segment, dead, docs) = match piece {
            Piece::Stored(segment, dead, docs) => (segment, dead, docs.clone()),
            Piece::Logged(docs) => return docs.iter().cloned().map(Ok).collect(),
        };
        let size = segment.docstore_block_size() as u32;
        let mut out = Vec::new();
        for block in docs.start / size..docs.end.div_ceil(size) {
            let first = block * size;
            let is_live = |doc: u32| docs.contains(&doc) && !dead.contains(doc);
            let live: Vec<u32> = (first..first + size).filter(|&doc| is_live(doc)).collect();
            if live.is_empty() {
                continue;
            }
            // Damage can end in a panic, as zstd does not notice all of it.
            let read = catch_unwind(AssertUnwindSafe(|| {
                segment.decode_stored_block(block as usize, |slot| is_live(first + slot as u32))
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

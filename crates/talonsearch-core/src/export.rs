//! Gets the documents out of an index, also of one whose words this version cannot search.

use crate::checked::{whole, Checked};
use crate::memtable::{read_logged, read_wal, Logged};
use crate::segment::{is_of_later_version, StoredSegment};
use crate::shm::ShmReader;
use crate::{load_tombstone_file, Access, DocInput, DocMapper, EngineCore, IndexSchema, Mapped};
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
///     let mut doc = doc?;
///     if new.mapper().has_string_ids() {
///         doc.id = new
///             .mapper()
///             .parse_id(&doc.key.as_str().into())
///             .map_err(std::io::Error::other)?
///             .0;
///     }
///     batch.push(doc);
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
    damaged_lists: Vec<String>,
}

impl std::fmt::Debug for StoredDocs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredDocs").field("len", &self.len()).finish_non_exhaustive()
    }
}

/// What an index has at one moment.
struct Loaded {
    segments: Vec<(StoredSegment, RoaringBitmap)>,
    logged: Vec<DocInput>,
    problems: Vec<String>,
    /// The other files of each segment (`Err(name)` when an expected file could not be opened).
    others: Vec<(String, Vec<Result<Checked, &'static str>>)>,
}

/// The ID of a document, or an error when that part of `docids.bin` is damaged.
fn id_of(segment: &StoredSegment, doc: u32) -> io::Result<u64> {
    whole(|| Ok(segment.external_id(doc)))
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
        if std::fs::symlink_metadata(root_dir.join("manifest.json")).is_err() {
            let why = format!("there is no index in '{}'", root_dir.display());
            return Err(io::Error::new(ErrorKind::NotFound, why));
        }
        let schema = EngineCore::read_schema(root_dir)?;
        let mapper = EngineCore::read_mapper(root_dir, &schema)?;
        // A copy of an index can lack it. Then no program has the index open for writing.
        let shm_path = root_dir.join("state.shm");
        crate::own_file::check_regular_if_present(&shm_path)?;
        let shm = ShmReader::open(&shm_path).ok();
        let loaded = if let Some(shm) = &shm {
            let saved = EngineCore::saved_writes(root_dir, shm)?;
            EngineCore::until_one_moment(|| {
                let loaded = EngineCore::load_at_one_moment(root_dir, shm, saved, |access| {
                    Self::load(root_dir, access, false)
                })?;
                Ok(loaded.map(|(_, loaded)| loaded))
            })?
        } else {
            EngineCore::until_one_moment(|| {
                let (generation, loaded) = Self::load(root_dir, Access::Write, false)?;
                let now = EngineCore::read_manifest(root_dir)?.generation;
                Ok((now == generation).then_some(loaded))
            })?
        };
        Ok(Self::checked(schema, mapper, loaded))
    }

    /// `open` for the one that holds the lock of the writer. Reads all of the log, also behind what was
    /// there for others.
    pub(crate) fn open_locked(root_dir: &Path) -> io::Result<Self> {
        let schema = EngineCore::read_schema(root_dir)?;
        let mapper = EngineCore::read_mapper(root_dir, &schema)?;
        let shm_path = root_dir.join("state.shm");
        crate::own_file::check_regular_if_present(&shm_path)?;
        let shm = ShmReader::open(&shm_path).ok();
        let access = shm.map_or(Access::Write, |shm| {
            let (generation, offset) = shm.snapshot_versions();
            Access::Read(generation, offset, None)
        });
        Ok(Self::checked(schema, mapper, Self::load(root_dir, access, true)?.1))
    }

    /// Looks for damage in the files beside the documents, too.
    fn checked(schema: IndexSchema, mapper: DocMapper, loaded: Loaded) -> Self {
        let Loaded { segments, logged, problems, others } = loaded;
        let mut damaged_lists = Vec::new();
        for (name, files) in others {
            let wrong: Vec<&'static str> = files
                .par_iter()
                .filter_map(|file| match file {
                    Ok(checked) => checked.all().is_err().then_some(checked.name()),
                    Err(file_name) => Some(*file_name),
                })
                .collect();
            if !wrong.is_empty() {
                damaged_lists.push(format!(
                    "damaged in {name}: {}; no document is missing by that, but searches need it",
                    wrong.join(", ")
                ));
            }
        }
        let mapper = Arc::new(mapper);
        Self { schema, mapper, segments, logged, problems, damaged_lists }
    }

    /// With the generation that it read.
    fn load(root_dir: &Path, access: Access, is_locked: bool) -> io::Result<(u64, Loaded)> {
        let manifest = EngineCore::read_manifest(root_dir)?;
        let (mut segments, mut problems, mut others) = (Vec::new(), Vec::new(), Vec::new());
        for entry in &manifest.segments {
            let name = &entry.name;
            let dir = root_dir.join(name);
            let segment = match StoredSegment::open_what_is_left(&dir) {
                Ok((segment, sums, None)) => {
                    others.push((name.clone(), sums.files_beside_documents(&dir)));
                    segment
                }
                Ok((segment, _, Some(e))) => {
                    problems.push(format!(
                        "{e}. Without it, a wrong letter in a document of {name} is not noticed"
                    ));
                    segment
                }
                Err(e) if is_of_later_version(&dir) => return Err(e),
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
        let end = if is_locked {
            u64::MAX
        } else {
            EngineCore::wal_end(root_dir, manifest.generation, access)?
        };
        let raw = read_wal(&root_dir.join("l0.wal"), 0, end)?;
        let sure = access.published(manifest.generation);
        let Logged { docs, problems: more } = read_logged(&raw, sure);
        problems.extend(more);
        // With that number, `read_logged` knows.
        if sure.is_none() && !root_dir.join("l0.wal").exists() {
            problems.push("there is no l0.wal, which every index has; if it had documents, they are missing here, or are the version before".to_owned());
        }
        for (segment, dead) in &mut segments {
            if segment.check_ids().is_ok() {
                dead.extend(docs.keys().filter_map(|&id| segment.find_internal_id_by_ext_id(id)));
            } else {
                // They cannot be looked up, but those in the right parts can be read.
                let is_logged =
                    |&doc: &u32| id_of(segment, doc).is_ok_and(|id| docs.contains_key(&id));
                dead.extend((0..segment.meta.doc_count).filter(is_logged));
            }
        }
        let mut logged: Vec<DocInput> = docs.into_values().flatten().collect();
        logged.sort_unstable_by_key(|doc| doc.id);
        Ok((manifest.generation, Loaded { segments, logged, problems, others }))
    }

    /// The settings that the index was made with.
    pub const fn schema(&self) -> &IndexSchema {
        &self.schema
    }

    /// The segments with their deleted documents, among which are those that are in the log.
    pub(crate) fn segments(&self) -> &[(StoredSegment, RoaringBitmap)] {
        &self.segments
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

    /// Names damaged files that only searches need. No document is missing by them, and `upgrade` and
    /// `compact` make them again.
    pub fn damaged_lists(&self) -> &[String] {
        &self.damaged_lists
    }

    /// Hands over every document, or an error that names one which cannot be read. Ends with the first
    /// error of `take`. The files of an earlier version have no checksums, so a single wrong byte there can
    /// also change a letter without an error. A backup has them.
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
                match doc.and_then(|doc| self.write_line(doc, &mut lines)) {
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
    fn write_line(&self, mut doc: DocInput, out: &mut Vec<u8>) -> io::Result<io::Result<()>> {
        let invalid = |why: String| io::Error::new(ErrorKind::InvalidData, why);
        let mapped = Mapped { mapper: Arc::clone(&self.mapper), inner: &doc };
        let from = out.len();
        serde_json::to_writer(&mut *out, &mapped)?;
        // What is kept of the texts is compared by what is read from it.
        let is_same = self.mapper.parse_docs(&out[from..]).is_ok_and(|mut read| {
            read.first_mut().is_some_and(|read| {
                // The stored JSON can have a different spelling after the round trip.
                doc.extra.clear();
                read.extra.clear();
                *read == doc
            })
        });
        let as_it_is = if is_same {
            Ok(())
        } else {
            let id = if doc.key.is_empty() { doc.id.to_string() } else { format!("{:?}", doc.key) };
            Err(invalid(format!(
                "document {id} is written, but its texts contradict the settings of the index, so the same one cannot be made from it"
            )))
        };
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
        let bytes = |doc: &DocInput| {
            doc.title.len() + doc.heading.len() + doc.code.len() + doc.body.len() + doc.extra.len()
        };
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
                if docs.len() == live.len() && docs.iter().all(|doc| self.is_whole(segment, doc)) {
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
        let mut other = None;
        match read {
            Ok(Ok(found)) if self.is_whole(segment, &found) => return Ok(found),
            // One of the files that all blocks need.
            Ok(Err(e)) if !e.to_string().contains("docstore.bin") => other = Some(e),
            _ => {}
        }
        let id = id_of(segment, doc).map_err(|e| {
            let why = format!("document number {doc} of {} cannot be read: {e}", segment.name());
            io::Error::new(ErrorKind::InvalidData, why)
        })?;
        let what = if self.mapper.has_string_ids() {
            // The text of the ID is in the same place. What is left is its hash.
            format!("a document whose ID is lost too, with the number {id:016x} in the index,")
        } else {
            format!("document {id}")
        };
        let (name, block) = (segment.name(), doc as usize / segment.docstore_block_size());
        let why = other.map_or_else(
            || format!("block {block} of {name}/docstore.bin is damaged"),
            |e| e.to_string(),
        );
        Err(io::Error::new(ErrorKind::InvalidData, format!("{what} cannot be read: {why}")))
    }

    /// For a segment without checksums: whether the ID in the text is the one that the segment has for it,
    /// and the fields are JSON.
    fn is_whole(&self, segment: &StoredSegment, doc: &DocInput) -> bool {
        segment.has_sums()
            || self.mapper.id_key().is_none_or(|key| key.number_of(&doc.key) == doc.id)
                && (doc.extra.is_empty()
                    || serde_json::from_str::<serde::de::IgnoredAny>(&doc.extra).is_ok())
    }
}

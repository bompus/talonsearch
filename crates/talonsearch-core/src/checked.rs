//! The files of a segment, with checksums that are compared when a part is first read.
//!
//! One wrong byte in a list or in an ID gives a wrong answer that looks right. So `sums.bin` has a
//! checksum for every few KiB of each other file. Opening a segment reads almost nothing of
//! them: each piece is checked once, by the first request that needs it.
//!
//! It also has a sum of each whole file, for copies on other servers. It is that of the file as it was
//! written, so a copy never takes a file that was damaged later for the right one.
//!
//! The form of `sums.bin`, with all numbers low byte first: `TSM1`; the CRC-32 of all that follows; then,
//! for each name in `SEGMENT_FILES` but its own, the length of the file in 8 bytes (all ones without
//! the file), its [`whole_sum`] in 8, how many pieces it has in 4, and the CRC-32 of each piece in 4.
//! `fields.bin` comes last and is there only in a segment that has the file, as earlier versions do not
//! know it.

use crate::mapping::xxh64;
use crate::own::file::FILE as OWN_FIELDS;
use crate::segment::SEGMENT_FILES;
#[cfg(all(unix, not(target_family = "wasm")))]
use memmap2::Advice;
#[cfg(not(target_family = "wasm"))]
use memmap2::Mmap;
use rayon::prelude::*;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::ops::Range;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Bytes that one checksum is for: four pages of memory. `docstore.bin` has one for each block, so that a
/// wrong one does not take the documents beside it along.
pub(crate) const PIECE: usize = 16 * 1024;
const SUMS: &str = "sums.bin";
const MAGIC: [u8; 4] = *b"TSM1";
const DOCUMENTS: &str = "docstore.bin";
/// Bytes of a file that are summed at once for the sum of all of it.
const BLOCK: usize = 1 << 20;
/// The length of a file that the segment does not have.
const NO_FILE: u64 = u64::MAX;

/// Says that a file of the index is damaged, inside an [`io::Error`].
#[derive(Debug, Clone)]
pub(crate) struct Damaged(String);

impl fmt::Display for Damaged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Damaged {}

impl From<Damaged> for io::Error {
    fn from(why: Damaged) -> Self {
        Self::new(io::ErrorKind::InvalidData, why)
    }
}

impl Damaged {
    pub(crate) const fn new(why: String) -> Self {
        Self(why)
    }

    /// Ends the request, up to [`whole`]. Reading goes on inside loops over millions of documents and
    /// on several threads, where a check of every result would take time that right files do not need.
    pub(crate) fn stop(self) -> ! {
        stop(self.into())
    }
}

/// An error on its way to [`whole`].
struct Stop(io::Error);

/// Ends a request with an error, from inside any loop and on any thread of it.
pub(crate) fn stop(why: io::Error) -> ! {
    resume_unwind(Box::new(Stop(why)))
}

/// Runs a part of a request, and tells `found` when it ends because a file is damaged.
pub(crate) fn noting<T>(found: impl FnOnce(Damaged), run: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| {
        if let Some(why) = panic.downcast_ref::<Stop>().and_then(|stop| known(&stop.0)) {
            found(why);
        }
        resume_unwind(panic)
    })
}

/// Whether a request failed because a file of the index is damaged.
pub fn is_damaged(e: &io::Error) -> bool {
    known(e).is_some()
}

/// Runs a request that only reads. It has an answer, or the error of a damaged part that it needed,
/// or of a search that was ended.
pub(crate) fn whole<T>(run: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    // What a request keeps for later ones is written only when it is complete.
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| match panic.downcast::<Stop>() {
        Ok(stop) => Err(stop.0),
        Err(other) => resume_unwind(other),
    })
}

/// The checksums of one file.
struct Sums {
    /// `sums.bin`, and where in it those of the file are.
    #[cfg(not(target_family = "wasm"))]
    recorded: Arc<Mmap>,
    #[cfg(target_family = "wasm")]
    recorded: Arc<[u8]>,
    pieces: Range<usize>,
    /// Whole-file length and XXH64 checksum recorded in `sums.bin`.
    #[cfg(not(target_family = "wasm"))]
    whole_len: u64,
    #[cfg(not(target_family = "wasm"))]
    whole_sum: u64,
    /// A bit for each piece that is right.
    right: Vec<AtomicU64>,
}

/// What `sums.bin` says of a file.
struct Recorded {
    /// `NO_FILE` without the file.
    len: u64,
    whole: u64,
    /// The bytes of `sums.bin` with the checksums of the pieces.
    pieces: Range<usize>,
}

impl Sums {
    fn of_piece(&self, nth: usize) -> Option<u32> {
        let sum = self.recorded[self.pieces.clone()].as_chunks().0.get(nth)?;
        Some(u32::from_le_bytes(*sum))
    }
}

/// The checksums of all files of a segment, as `sums.bin` has them.
pub(crate) struct SegmentSums {
    /// `None` in a segment of an earlier version, which has no checksums.
    files: Option<Vec<Recorded>>,
    /// `sums.bin`, when there is one.
    #[cfg(not(target_family = "wasm"))]
    recorded: Option<Arc<Mmap>>,
    #[cfg(target_family = "wasm")]
    recorded: Option<Arc<[u8]>>,
    segment: String,
    damaged: Arc<OnceLock<Damaged>>,
}

/// Whether a merge can make the file again when it is damaged.
fn comes_from_documents(file: &str) -> bool {
    let documents =
        ["docstore.bin", "docstore.idx", "docstore.dict", "docids.bin", "meta.json", SUMS];
    !documents.contains(&file)
}

/// How a damaged file gets right again.
fn remedy(file: &str) -> &'static str {
    if file == DOCUMENTS {
        "write the documents in it again, or restore the index from a backup"
    } else if comes_from_documents(file) {
        "compact the index, which makes the file again from the documents, or restore a backup"
    } else {
        "restore the index from a backup, or build it again"
    }
}

pub(crate) fn known(e: &io::Error) -> Option<Damaged> {
    e.get_ref()?.downcast_ref::<Damaged>().cloned()
}

fn said(
    segment: &str,
    file: &str,
    damaged: &OnceLock<Damaged>,
    what: impl fmt::Display,
) -> Damaged {
    let why = format!("{segment}/{file} is damaged ({what}); {}", remedy(file));
    let why = Damaged(why);
    // Once, as every request that needs it gets the error.
    if damaged.set(why.clone()).is_ok() {
        crate::log!("talonsearch: {why}");
    }
    why
}

#[cfg(not(target_family = "wasm"))]
enum BackingOwner {
    Mmap(Mmap),
    Empty,
    Bytes(
        #[cfg_attr(
            not(test),
            expect(dead_code, reason = "keeps the Vec backing alive for ptr/len")
        )]
        Arc<Vec<u8>>,
    ),
}

#[cfg(not(target_family = "wasm"))]
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BackingOwner>();
};

/// Zero-overhead segment backing: caches the immutable `(ptr, len)` directly on native so hot
/// reads (`Checked::slice`, `Checked::raw`, `Checked::number`) are completely branchless.
#[cfg(not(target_family = "wasm"))]
struct Backing {
    ptr: *const u8,
    len: usize,
    owner: BackingOwner,
}

#[cfg(not(target_family = "wasm"))]
#[expect(
    unsafe_code,
    reason = "Backing is immutable after construction and owns a Send + Sync Mmap or Arc<Vec<u8>>"
)]
unsafe impl Send for Backing {}

#[cfg(not(target_family = "wasm"))]
#[expect(
    unsafe_code,
    reason = "Backing is immutable after construction and owns a Send + Sync Mmap or Arc<Vec<u8>>"
)]
unsafe impl Sync for Backing {}

#[cfg(target_family = "wasm")]
struct Backing {
    data: Arc<Vec<u8>>,
    range: Range<usize>,
}

impl Backing {
    #[cfg(not(target_family = "wasm"))]
    fn map(file: &File) -> io::Result<Self> {
        if file.metadata()?.len() == 0 {
            return Ok(Self::empty());
        }
        #[expect(unsafe_code, reason = "read-only mmap of an immutable segment file")]
        let mmap = unsafe { Mmap::map(file)? };
        let ptr = mmap.as_ptr();
        let len = mmap.len();
        Ok(Self { ptr, len, owner: BackingOwner::Mmap(mmap) })
    }

    #[cfg(not(target_family = "wasm"))]
    const fn empty() -> Self {
        Self { ptr: (&[] as &[u8]).as_ptr(), len: 0, owner: BackingOwner::Empty }
    }

    #[cfg(not(target_family = "wasm"))]
    fn bytes(data: Arc<Vec<u8>>, range: Range<usize>) -> Self {
        let slice = &data[range];
        let ptr = slice.as_ptr();
        let len = slice.len();
        Self { ptr, len, owner: BackingOwner::Bytes(data) }
    }

    #[cfg(target_family = "wasm")]
    fn bytes(data: Arc<Vec<u8>>, range: Range<usize>) -> Self {
        let _ = &data[range.clone()];
        Self { data, range }
    }

    #[cfg(test)]
    fn backing_as_ptr(&self) -> Option<*const u8> {
        #[cfg(not(target_family = "wasm"))]
        {
            if let BackingOwner::Bytes(data) = &self.owner {
                Some(data.as_ptr())
            } else {
                None
            }
        }
        #[cfg(target_family = "wasm")]
        {
            Some(self.data.as_ptr())
        }
    }

    #[cfg(not(target_family = "wasm"))]
    const fn is_immutable_bytes(&self) -> bool {
        matches!(self.owner, BackingOwner::Bytes(_))
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        #[cfg(not(target_family = "wasm"))]
        {
            #[expect(
                unsafe_code,
                reason = "ptr/len point into the immutable Mmap or Arc<Vec<u8>> held by self.owner"
            )]
            unsafe {
                std::slice::from_raw_parts(self.ptr, self.len)
            }
        }
        #[cfg(target_family = "wasm")]
        {
            &self.data[self.range.clone()]
        }
    }

    #[cfg(all(unix, not(target_family = "wasm")))]
    fn advise_random(&self) {
        if let BackingOwner::Mmap(mmap) = &self.owner {
            let _ = mmap.advise(Advice::Random);
        }
    }

    #[cfg(all(unix, not(target_family = "wasm")))]
    fn advise_will_need(&self, from: usize, len: usize) {
        if let BackingOwner::Mmap(mmap) = &self.owner {
            let _ = mmap.advise_range(Advice::WillNeed, from, len);
        }
    }
}

/// Maps `file` when non-empty; Windows rejects mapping a zero-length file with `InvalidInput`.
#[cfg(not(target_family = "wasm"))]
fn map_non_empty(file: &File) -> io::Result<Option<Mmap>> {
    if file.metadata()?.len() == 0 {
        return Ok(None);
    }
    #[expect(unsafe_code, reason = "read-only mmap of an immutable segment file")]
    Ok(Some(unsafe { Mmap::map(file)? }))
}

impl SegmentSums {
    /// For files that are not checked.
    pub(crate) fn none() -> Self {
        Self { files: None, recorded: None, segment: String::new(), damaged: Arc::default() }
    }

    /// For a segment whose `sums.bin` cannot be read.
    pub(crate) fn unknown(dir: &Path) -> Self {
        let segment = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        Self { files: None, recorded: None, segment, damaged: Arc::default() }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        let mut sums = Self::unknown(dir);
        match crate::own_file::open_read_regular(&dir.join(SUMS)) {
            Ok(file) => {
                let wrong =
                    || Damaged(format!("{}/{SUMS} is damaged; {}", sums.segment, remedy(SUMS)));
                let bytes = map_non_empty(&file)?.ok_or_else(wrong)?;
                sums.files = Some(parse(&bytes).ok_or_else(wrong)?);
                sums.recorded = Some(Arc::new(bytes));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(sums)
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn open(_dir: &Path) -> io::Result<Self> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "disk segments are unavailable in wasm"))
    }

    /// The error of a file that cannot be read, with its name and what to do.
    pub(crate) fn told(&self, name: &str, e: &io::Error) -> Damaged {
        known(e).unwrap_or_else(|| said(&self.segment, name, &self.damaged, e))
    }

    /// The error of a segment that was written with checksums and has none.
    pub(crate) fn missing(&self) -> Damaged {
        said(&self.segment, SUMS, &self.damaged, "it is missing")
    }

    /// The first error of a file of the segment, once there is one.
    pub(crate) fn damaged(&self) -> Arc<OnceLock<Damaged>> {
        Arc::clone(&self.damaged)
    }

    /// Opens a file of the segment. One that is missing or has a wrong length opens too if a merge makes it again without
    /// reading it, and then every read of it fails. So does `docstore.bin`, whose blocks fail one by one.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn file(&self, dir: &Path, name: &'static str) -> io::Result<Checked> {
        let at = SEGMENT_FILES.iter().position(|&n| n == name);
        let known = self.files.as_ref().and_then(|files| files.get(at?));
        let path = dir.join(name);
        // Segments of earlier versions do not say whether they had a dictionary for the documents.
        let was_there = known.map_or(name != "docstore.dict", |known| known.len != NO_FILE);
        let mut missing = None;
        let mmap = match crate::own_file::open_read_regular(&path) {
            Ok(file) => Backing::map(&file)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound && was_there => {
                let why = said(&self.segment, name, &self.damaged, "it is missing");
                if name != DOCUMENTS && !comes_from_documents(name) {
                    return Err(why.into());
                }
                missing = Some(why);
                Backing::empty()
            }
            Err(e) => {
                let kind = crate::own_file::kind_of(&e);
                return Err(io::Error::new(kind, format!("{}: {e}", path.display())));
            }
        };
        let mut file = Checked {
            sums: known.zip(self.recorded.as_ref()).map(|(known, recorded)| {
                let count = known.pieces.len() / 4;
                Sums {
                    recorded: Arc::clone(recorded),
                    pieces: known.pieces.clone(),
                    whole_len: known.len,
                    whole_sum: known.whole,
                    right: (0..count.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
                }
            }),
            mmap,
            segment: self.segment.clone(),
            name,
            damaged: Arc::clone(&self.damaged),
            broken: missing,
            there: There::here()?,
        };
        if file.broken.is_none() && known.is_some_and(|known| known.len != file.len() as u64) {
            let why = file.why("it has another length than was written");
            // Each block of documents is found and checked by itself.
            if name != DOCUMENTS {
                if !comes_from_documents(name) {
                    return Err(why.into());
                }
                file.broken = Some(why);
            }
        }
        Ok(file)
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn file(&self, _dir: &Path, _name: &'static str) -> io::Result<Checked> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "disk segments are unavailable in wasm"))
    }

    /// The files of the segment that no document is read from, to look for damage in them. None without
    /// checksums, as nothing would find it.
    pub(crate) fn files_beside_documents(&self, dir: &Path) -> Vec<Result<Checked, &'static str>> {
        let names =
            SEGMENT_FILES.iter().filter(|name| self.are_there() && comes_from_documents(name));
        names
            .filter_map(|&name| match self.file(dir, name) {
                Ok(file) => Some(Ok(file)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(_) => Some(Err(name)),
            })
            .collect()
    }

    /// Whether there are checksums. Segments of earlier versions have none.
    pub(crate) const fn are_there(&self) -> bool {
        self.files.is_some()
    }
}

/// The XXH64 of the XXH64s of the blocks of a file, each low byte first. Copies know a file by it and its
/// length.
fn whole_sum(blocks: impl Iterator<Item = u64>) -> u64 {
    xxh64(&blocks.flat_map(u64::to_le_bytes).collect::<Vec<_>>())
}

/// A file of a segment as it was written: its name, length and [`whole_sum`].
type WholeFile = (&'static str, u64, u64);

/// Every file of a segment, `sums.bin` too. Reads only that. `None` for a segment of an earlier version, which has none.
#[cfg_attr(not(test), expect(dead_code, reason = "for copies of an index on other servers"))]
pub(crate) fn whole_files(dir: &Path) -> io::Result<Option<Vec<WholeFile>>> {
    let Some(files) = SegmentSums::open(dir)?.files else {
        return Ok(None);
    };
    let names = SEGMENT_FILES.iter().filter(|&&name| name != SUMS);
    let files = names.zip(files).filter(|(_, file)| file.len != NO_FILE);
    let mut all: Vec<_> = files.map(|(&name, file)| (name, file.len, file.whole)).collect();
    let own = crate::own_file::read_regular(&dir.join(SUMS))?;
    all.push((SUMS, own.len() as u64, whole_sum(own.chunks(BLOCK).map(xxh64))));
    Ok(Some(all))
}

/// An error if the file `name` of the segment in `dir` is not as it was written. Reads all of it, but
/// nothing for a segment of an earlier version, which does not say how its files were.
pub(crate) fn check_whole(dir: &Path, name: &str) -> io::Result<()> {
    let sums = SegmentSums::open(dir)?;
    let of_file = SEGMENT_FILES.iter().zip(sums.files.iter().flatten());
    let Some((_, recorded)) = of_file.into_iter().find(|(known, _)| **known == name) else {
        return Ok(());
    };
    let mut file = crate::own_file::open_read_regular(&dir.join(name))?;
    let (mut len, mut blocks, mut block) = (0, Vec::new(), Vec::with_capacity(BLOCK));
    while file.by_ref().take(BLOCK as u64).read_to_end(&mut block)? > 0 {
        len += block.len() as u64;
        blocks.push(xxh64(&block));
        block.clear();
    }
    if (len, whole_sum(blocks.into_iter())) == (recorded.len, recorded.whole) {
        return Ok(());
    }
    Err(said(&sums.segment, name, &sums.damaged, "it is not as it was written").into())
}

/// What is recorded of each file, in the order of `SEGMENT_FILES`.
fn parse(bytes: &[u8]) -> Option<Vec<Recorded>> {
    let rest = bytes.strip_prefix(&MAGIC)?;
    let (sum, rest) = rest.split_first_chunk::<4>()?;
    if u32::from_le_bytes(*sum) != crc32fast::hash(rest) {
        return None;
    }
    let mut files = Vec::new();
    let mut rest = rest;
    for name in SEGMENT_FILES.iter().filter(|&&name| name != SUMS) {
        if *name == OWN_FIELDS && rest.is_empty() {
            files.push(Recorded { len: NO_FILE, whole: 0, pieces: 0..0 });
            continue;
        }
        let (len, more) = rest.split_first_chunk::<8>()?;
        let len = u64::from_le_bytes(*len);
        let (whole, more) = more.split_first_chunk::<8>()?;
        let (count, more) = more.split_first_chunk::<4>()?;
        let count = u32::from_le_bytes(*count) as usize;
        let size = if len == NO_FILE { 0 } else { len };
        if *name != DOCUMENTS && count as u64 != size.div_ceil(PIECE as u64) {
            return None;
        }
        let from = bytes.len() - more.len();
        let (_, more) = more.split_at_checked(4 * count)?;
        let pieces = from..from + 4 * count;
        files.push(Recorded { len, whole: u64::from_le_bytes(*whole), pieces });
        rest = more;
    }
    rest.is_empty().then_some(files)
}

/// Writes `sums.bin` for the other files of a segment, which are complete. `blocks` are the checksums of
/// those in `docstore.bin`.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn write_sums(dir: &Path, blocks: &[u32]) -> io::Result<()> {
    let of_file = |name: &&str| -> io::Result<Option<Vec<u8>>> {
        if **name == *SUMS {
            return Ok(None);
        }
        let file = match File::open(dir.join(name)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound && **name == *OWN_FIELDS => {
                return Ok(None)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Some([&NO_FILE.to_le_bytes()[..], &[0; 12]].concat()));
            }
            Err(e) => return Err(e),
        };
        let mapped = map_non_empty(&file)?;
        let bytes: &[u8] = mapped.as_deref().unwrap_or(&[]);
        // Both in one pass, while a block is in the cache of the processor.
        let of_block = |block: &[u8]| {
            let pieces = if *name == DOCUMENTS { &[][..] } else { block };
            (xxh64(block), pieces.chunks(PIECE).map(crc32fast::hash).collect::<Vec<_>>())
        };
        let of_blocks: Vec<_> = bytes.par_chunks(BLOCK).map(of_block).collect();
        let whole = whole_sum(of_blocks.iter().map(|(sum, _)| *sum));
        let mut sums = of_blocks.into_iter().flat_map(|(_, sums)| sums).collect::<Vec<_>>();
        if *name == DOCUMENTS {
            sums = blocks.to_vec();
        }
        let mut out = (bytes.len() as u64).to_le_bytes().to_vec();
        out.extend(whole.to_le_bytes());
        out.extend((sums.len() as u32).to_le_bytes());
        out.extend(sums.iter().flat_map(|s| s.to_le_bytes()));
        Ok(Some(out))
    };
    let files: Vec<_> = SEGMENT_FILES.par_iter().map(of_file).collect::<io::Result<_>>()?;
    let rest = files.into_iter().flatten().collect::<Vec<_>>().concat();
    let mut out = MAGIC.to_vec();
    out.extend(crc32fast::hash(&rest).to_le_bytes());
    out.extend(rest);
    fs::write(dir.join(SUMS), out)
}

#[cfg(target_family = "wasm")]
pub(crate) fn write_sums(_dir: &Path, _blocks: &[u32]) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "disk segments are unavailable in wasm"))
}

/// Proof that an index can have segments. Where it cannot, no program can have one, so the compiler leaves out
/// all that needs it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct There {
    #[cfg(all(target_family = "wasm", not(feature = "web-bundles")))]
    never: std::convert::Infallible,
}

impl There {
    #[cfg_attr(
        not(target_family = "wasm"),
        expect(clippy::unnecessary_wraps, reason = "it fails in a browser engine without bundles")
    )]
    pub(crate) fn here() -> io::Result<Self> {
        #[cfg(all(target_family = "wasm", not(feature = "web-bundles")))]
        return Err(io::ErrorKind::Unsupported.into());
        #[cfg(not(all(target_family = "wasm", not(feature = "web-bundles"))))]
        Ok(Self {})
    }
}

/// Tells the compiler that only a program with the proof gets here.
#[inline]
pub(crate) const fn prove(there: There) {
    #[cfg(all(target_family = "wasm", not(feature = "web-bundles")))]
    match there.never {}
    let There { .. } = there;
}

/// A file of a segment in memory. Every read checks the pieces that no read before it has checked.
pub(crate) struct Checked {
    mmap: Backing,
    sums: Option<Sums>,
    segment: String,
    name: &'static str,
    damaged: Arc<OnceLock<Damaged>>,
    /// Why nothing of it can be read.
    broken: Option<Damaged>,
    there: There,
}

impl fmt::Debug for Checked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{} ({} bytes)", self.segment, self.name, self.len())
    }
}

impl Checked {
    /// A file backed directly by a verified slice of an immutable in-memory buffer (e.g. a bundle).
    pub(crate) fn from_bytes(
        data: Arc<Vec<u8>>,
        range: Range<usize>,
        segment: String,
        name: &'static str,
        damaged: Arc<OnceLock<Damaged>>,
    ) -> Self {
        Self {
            mmap: Backing::bytes(data, range),
            sums: None,
            segment,
            name,
            damaged,
            broken: None,
            there: There::here().unwrap_or_else(|_| unreachable!()),
        }
    }

    #[cfg(test)]
    pub(crate) fn backing_as_ptr(&self) -> Option<*const u8> {
        self.mmap.backing_as_ptr()
    }

    /// A file without checksums.
    #[cfg(test)]
    pub(crate) fn unchecked(path: &Path) -> io::Result<Self> {
        let mmap = Backing::map(&File::open(path)?)?;
        let (segment, damaged) = ("a test".to_owned(), Arc::default());
        Ok(Self {
            mmap,
            sums: None,
            segment,
            name: "its file",
            damaged,
            broken: None,
            there: There::here()?,
        })
    }

    #[inline]
    fn bytes(&self) -> &[u8] {
        prove(self.there);
        self.mmap.as_slice()
    }

    pub(crate) const fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn len(&self) -> usize {
        self.bytes().len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bytes().is_empty()
    }

    #[cfg(all(unix, not(target_family = "wasm")))]
    pub(crate) fn advise_random(&self) {
        self.mmap.advise_random();
    }

    /// Why nothing can be read from this file, or from a part of it.
    pub(crate) fn why(&self, what: impl fmt::Display) -> Damaged {
        said(&self.segment, self.name, &self.damaged, what)
    }

    /// Ends the request with an error that came up while something of this file was unpacked.
    #[cold]
    pub(crate) fn stop(&self, e: &io::Error) -> ! {
        self.told(e).stop()
    }

    /// The error, with the name of the file and what to do if it has none.
    pub(crate) fn told(&self, e: &io::Error) -> Damaged {
        known(e).unwrap_or_else(|| self.why(e))
    }

    /// Bytes `from..from + len`, which are as they were written. Ends the request when they are not.
    #[inline]
    pub(crate) fn slice(&self, from: usize, len: usize) -> &[u8] {
        self.try_slice(from, len).unwrap_or_else(|why| why.stop())
    }

    #[inline]
    pub(crate) fn try_slice(&self, from: usize, len: usize) -> Result<&[u8], Damaged> {
        let bytes = from.checked_add(len).and_then(|to| self.bytes().get(from..to));
        match bytes {
            Some(bytes) if self.was_right(from, len) => Ok(bytes),
            _ => self.check_slice(from, len),
        }
    }

    /// Whether bytes that lie in one piece were checked before.
    #[inline]
    pub(crate) fn was_right(&self, from: usize, len: usize) -> bool {
        let Some(sums) = &self.sums else { return true };
        let piece = from / PIECE;
        let word = sums.right.get(piece / 64).map_or(0, |word| word.load(Ordering::Relaxed));
        // Whoever sees the bit reads bytes that were there before it, so no order is needed.
        word >> (piece % 64) & 1 == 1 && (from + len).div_ceil(PIECE) <= piece + 1
    }

    #[inline(never)]
    fn check_slice(&self, from: usize, len: usize) -> Result<&[u8], Damaged> {
        let bytes = from.checked_add(len).and_then(|to| self.bytes().get(from..to));
        let Some(bytes) = bytes else {
            return Err(match &self.broken {
                Some(why) => why.clone(),
                None => self.why("another file names a place after its end"),
            });
        };
        if len > 0 {
            if let Some(why) = &self.broken {
                return Err(why.clone());
            }
            if let Some(sums) = &self.sums {
                self.check(sums, from / PIECE..(from + len - 1) / PIECE + 1)?;
            }
        }
        Ok(bytes)
    }

    /// The `N` bytes from `from` on, like `slice`.
    #[inline]
    pub(crate) fn number<const N: usize>(&self, from: usize) -> [u8; N] {
        *self.slice(from, N).first_chunk().unwrap()
    }

    /// The whole file.
    pub(crate) fn all(&self) -> Result<&[u8], Damaged> {
        if let Some(why) = &self.broken {
            return Err(why.clone());
        }
        self.try_slice(0, self.len())
    }

    /// All bytes, of which only those are checked that a `slice` had before.
    #[inline]
    pub(crate) fn raw(&self) -> &[u8] {
        self.bytes()
    }

    /// Verifies the file's current bytes against the whole-file length and XXH64 checksum recorded
    /// in `sums.bin`, ignoring cached piece bits and covering full `docstore.bin` payloads
    /// (including `OneByOne` blocks), and returns `(byte_len, crc32)` without copying the file.
    ///
    /// Immutable in-memory bundle slices (`Checked::from_bytes`) already passed per-entry CRC-32
    /// verification on load and cannot be mutated externally.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn verify_and_crc32(&self) -> Result<(u64, u32), Damaged> {
        if let Some(why) = &self.broken {
            return Err(why.clone());
        }
        let bytes = self.bytes();
        if self.mmap.is_immutable_bytes() {
            return Ok((bytes.len() as u64, crc32fast::hash(bytes)));
        }
        let Some(sums) = &self.sums else {
            return Err(self.why("it has no recorded checksum"));
        };
        if bytes.len() as u64 != sums.whole_len {
            return Err(self.why("it is not as it was written"));
        }
        let mut crc = crc32fast::Hasher::new();
        let mut blocks = Vec::with_capacity(bytes.len().div_ceil(BLOCK));
        for chunk in bytes.chunks(BLOCK) {
            crc.update(chunk);
            blocks.push(xxh64(chunk));
        }
        if whole_sum(blocks.into_iter()) != sums.whole_sum {
            return Err(self.why("it is not as it was written"));
        }
        Ok((bytes.len() as u64, crc.finalize()))
    }

    /// Streams the file's bytes into `out` in bounded `BLOCK`-sized chunks, freezing each chunk
    /// into `block_buf` before hashing and writing so concurrent mutations to an underlying mmap
    /// fail verification cleanly rather than corrupting the output bundle.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn stream_verified(
        &self,
        expected_len: u64,
        expected_crc: u32,
        block_buf: &mut Vec<u8>,
        out: &mut impl io::Write,
    ) -> io::Result<()> {
        if let Some(why) = &self.broken {
            return Err(why.clone().into());
        }
        let bytes = self.bytes();
        if self.mmap.is_immutable_bytes() {
            if bytes.len() as u64 != expected_len || crc32fast::hash(bytes) != expected_crc {
                return Err(self.why("it is not as it was written").into());
            }
            return out.write_all(bytes);
        }
        let Some(sums) = &self.sums else {
            return Err(self.why("it has no recorded checksum").into());
        };
        let mut crc = crc32fast::Hasher::new();
        let mut blocks = Vec::with_capacity(bytes.len().div_ceil(BLOCK));
        let mut written = 0u64;
        for chunk in bytes.chunks(BLOCK) {
            block_buf.clear();
            block_buf.extend_from_slice(chunk);
            crc.update(block_buf);
            blocks.push(xxh64(block_buf));
            out.write_all(block_buf)?;
            written = written
                .checked_add(block_buf.len() as u64)
                .ok_or_else(|| io::Error::other("bundle payload size overflow"))?;
        }
        if written != expected_len
            || crc.finalize() != expected_crc
            || (written, whole_sum(blocks.into_iter())) != (sums.whole_len, sums.whole_sum)
        {
            return Err(self.why("it is not as it was written").into());
        }
        Ok(())
    }

    /// Whether the `nth` block of `docstore.bin` is as it was written. `bytes` are what its checksum is of.
    pub(crate) fn is_right_block(&self, nth: usize, bytes: &[u8]) -> bool {
        let Some(sums) = &self.sums else { return true };
        let Some((sum, word)) = sums.of_piece(nth).zip(sums.right.get(nth / 64)) else {
            return false;
        };
        if word.load(Ordering::Relaxed) >> (nth % 64) & 1 == 1 {
            return true;
        }
        let is_right = crc32fast::hash(bytes) == sum;
        if is_right {
            word.fetch_or(1 << (nth % 64), Ordering::Relaxed);
        }
        is_right
    }

    fn check(&self, sums: &Sums, pieces: Range<usize>) -> Result<(), Damaged> {
        let is_right =
            |piece: usize| sums.right[piece / 64].load(Ordering::Relaxed) >> (piece % 64) & 1 == 1;
        let Some(first) = pieces.clone().find(|&piece| !is_right(piece)) else {
            return Ok(());
        };
        #[cfg(all(unix, not(target_family = "wasm")))]
        {
            // The file is opened for reads in random places, which would wait for each page.
            let from = first * PIECE;
            let to = self.len().min(pieces.end * PIECE);
            self.mmap.advise_will_need(from, to - from);
        }
        let all = self.bytes();
        for piece in (first..pieces.end).filter(|&piece| !is_right(piece)) {
            let from = piece * PIECE;
            let bytes = &all[from..all.len().min(from + PIECE)];
            if Some(crc32fast::hash(bytes)) != sums.of_piece(piece) {
                return Err(self.why(format_args!("bytes {from} to {}", from + bytes.len())));
            }
            sums.right[piece / 64].fetch_or(1 << (piece % 64), Ordering::Relaxed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::build_segment_from_docs;
    use crate::{DocInput, IndexSchema};

    /// The sum of a file as a copy works it out from what it has fetched.
    fn sum_of(path: &Path) -> (u64, u64) {
        let bytes = fs::read(path).unwrap();
        let sums: Vec<u8> = bytes.chunks(1 << 20).flat_map(|b| xxh64(b).to_le_bytes()).collect();
        (bytes.len() as u64, xxh64(&sums))
    }

    /// A segment without own fields is as earlier versions wrote it, with twelve files in this order.
    #[test]
    fn a_segment_without_own_fields_has_no_record_of_their_file() {
        let dir = std::env::temp_dir().join(format!("talon_sums_form_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let docs = [DocInput { id: 1, title: "mug".into(), ..DocInput::default() }];
        build_segment_from_docs(&docs, &dir, &IndexSchema::default(), 1).unwrap();
        let bytes = fs::read(dir.join(SUMS)).unwrap();
        let mut rest = &bytes[8..];
        let mut lengths = Vec::new();
        while !rest.is_empty() {
            lengths.push(u64::from_le_bytes(rest[..8].try_into().unwrap()));
            let pieces = u32::from_le_bytes(rest[16..20].try_into().unwrap()) as usize;
            rest = &rest[20 + 4 * pieces..];
        }
        let names = [
            "postings.bin",
            "positions.bin",
            "title_postings.bin",
            "title_positions.bin",
            "docstore.bin",
            "docstore.idx",
            "docstore.dict",
            "docids.bin",
            "roaring.bin",
            "dict.zst",
            "infix.zst",
            "meta.json",
        ];
        let length = |name| fs::metadata(dir.join(name)).map_or(NO_FILE, |file| file.len());
        assert_eq!(lengths, names.map(length));
        assert_eq!(parse(&bytes).unwrap().len(), SEGMENT_FILES.len() - 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_sums_of_whole_files_are_those_of_the_files_as_they_were_written() {
        let dir = std::env::temp_dir().join(format!("talon_whole_sums_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // Texts that do not pack well, for files of more than one block.
        let mut seed = 1u64;
        let mut word = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            format!("{:x} ", seed >> 20)
        };
        let doc =
            |id| DocInput { id, body: (0..1500).map(|_| word()).collect(), ..DocInput::default() };
        let docs: Vec<_> = (1..=200).map(doc).collect();
        build_segment_from_docs(&docs, &dir, &IndexSchema::default(), 2).unwrap();
        let written = whole_files(&dir).unwrap().unwrap();
        let there = fs::read_dir(&dir).unwrap().count();
        assert_eq!(written.len(), there);
        assert!(written.iter().any(|&(_, len, _)| len > 2 << 20), "{written:?}");
        for &(name, len, sum) in &written {
            assert_eq!(sum_of(&dir.join(name)), (len, sum), "{name}");
        }
        // Damage changes the file and not what is recorded of it.
        let path = dir.join("dict.zst");
        let mut bytes = fs::read(&path).unwrap();
        bytes[77] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert_eq!(whole_files(&dir).unwrap().unwrap(), written);
        let before = written.iter().find(|file| file.0 == "dict.zst").unwrap();
        assert_ne!(sum_of(&path).1, before.2);
        fs::remove_file(dir.join(SUMS)).unwrap();
        assert_eq!(whole_files(&dir).unwrap(), None);
        fs::write(dir.join(SUMS), []).unwrap();
        let err = SegmentSums::open(&dir).err().expect("empty sums.bin must fail");
        assert!(err.to_string().contains("sums.bin is damaged"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
